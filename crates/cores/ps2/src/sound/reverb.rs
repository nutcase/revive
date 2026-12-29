//! Half-rate SPU2 effects. Delay lines live in shared sound RAM, so DMA and
//! the mixer see the same samples. Offsets and the cursor count halfwords.
use super::Spu;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Reverb {
    cursor: u32,
    odd: bool,
    input: [[i16; 2]; 2],
    output: [i16; 2],
}

fn saturate(x: i32) -> i16 {
    x.clamp(-32768, 32767) as i16
}

fn scale(x: i32, gain: i32) -> i32 {
    ((i64::from(x) * i64::from(gain)) >> 15) as i32
}

// All taps wrap in the inclusive ESA..EEA region. The SDK supplies the
// offsets in pairs of registers, most significant half first.
struct Delay<'a> {
    spu: &'a mut Spu,
    base: usize,
    start: i32,
    length: i32,
    pos: i32,
}

fn address(spu: &Spu, reg: usize) -> i32 {
    (i32::from(spu.get(reg) & 15) << 16) | i32::from(spu.get(reg + 2))
}

impl Delay<'_> {
    fn tap(&self, offset: usize) -> i32 {
        address(self.spu, self.base + offset)
    }

    fn index(&self, tap: i32) -> usize {
        (self.start + (self.pos + tap).rem_euclid(self.length)) as usize * 2
    }

    fn read(&self, tap: i32) -> i32 {
        let at = self.index(tap);
        i32::from(i16::from_le_bytes([self.spu.ram[at], self.spu.ram[at + 1]]))
    }

    fn write(&mut self, tap: i32, sample: i32) {
        let at = self.index(tap);
        self.spu.ram[at..at + 2].copy_from_slice(&saturate(sample).to_le_bytes());
    }

    fn process(&mut self, input: [i32; 2], gains: [i32; 10]) -> [i16; 2] {
        let mut out = [0; 2];
        for ch in 0..2 {
            let side = ch * 4;
            let direct = scale(input[ch], gains[8 + ch]);
            // SAME feeds back its own side. DIFF reads the opposite delay.
            for (dest, source) in [(0x0c, 0x24 + side), (0x2c, 0x44 + (side ^ 4))] {
                let at = self.tap(dest + side);
                let previous = self.read(at - 1);
                let reflection = scale(self.read(self.tap(source)), gains[5]);
                self.write(
                    at,
                    previous + scale(direct + reflection - previous, gains[0]),
                );
            }

            let mut sample = 0;
            for (offset, gain) in [0x14, 0x1c, 0x34, 0x3c].into_iter().zip(&gains[1..5]) {
                sample += scale(self.read(self.tap(offset + side)), *gain);
            }
            for (dest, delay, gain) in [(0x4c, 4, gains[6]), (0x54, 8, gains[7])] {
                let at = self.tap(dest + side);
                let delayed = self.read(at - self.tap(delay));
                let feedback = saturate(sample - scale(delayed, gain));
                self.write(at, i32::from(feedback));
                sample = delayed + scale(i32::from(feedback), gain);
            }
            out[ch] = saturate(sample);
        }
        out
    }
}

impl Reverb {
    pub(super) fn mix(&mut self, spu: &mut Spu, core: usize, wet: [i32; 2]) -> [i32; 2] {
        if spu.get(core * 0x400 + 0x19a) & 0x80 == 0 || spu.ram.is_empty() {
            return [0; 2];
        }
        let base = core * 0x400 + 0x2e0;
        let start = address(spu, base);
        let end = address(spu, base + 0x5c) | 0xffff;
        if start > end {
            return [0; 2];
        }
        let length = end - start + 1;
        let input = wet.map(saturate);
        self.odd = !self.odd;
        // Approximate the half-band filters with a 1:2:1 low-pass on
        // input and linear interpolation on output.
        let mut result = self.output.map(i32::from);
        if !self.odd {
            let filtered = std::array::from_fn(|ch| {
                (i32::from(self.input[0][ch])
                    + 2 * i32::from(self.input[1][ch])
                    + i32::from(input[ch]))
                    >> 2
            });
            let gains =
                std::array::from_fn(|i| i32::from(spu.get(0x774 + core * 40 + i * 2) as i16));
            let pos = (self.cursor % length as u32) as i32;
            let mut delay = Delay {
                spu,
                base,
                start,
                length,
                pos,
            };
            self.output = delay.process(filtered, gains);
            self.cursor = ((pos + 1) % length) as u32;
            for (value, next) in result.iter_mut().zip(self.output) {
                *value = (*value + i32::from(next)) >> 1;
            }
        }
        self.input = [self.input[1], input];
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_diff_reflections_cross_channels() {
        let mut spu = Spu::default();
        spu.ram.resize(128, 0);
        let base = 0x2e0;
        // SAME and DIFF read the same pair of taps into separate destinations.
        for (offset, tap) in [
            (0x0c, 8),
            (0x10, 12),
            (0x2c, 16),
            (0x30, 20),
            (0x24, 24),
            (0x28, 28),
            (0x44, 24),
            (0x48, 28),
        ] {
            spu.set(base + offset + 2, tap);
        }
        let mut delay = Delay {
            spu: &mut spu,
            base,
            start: 0,
            length: 64,
            pos: 0,
        };
        delay.write(24, 8192);
        delay.write(28, -4096);
        let mut gains = [0; 10];
        gains[0] = 0x4000; // IIR
        gains[5] = 0x4000; // WALL
        delay.process([0; 2], gains);
        assert_eq!([delay.read(8), delay.read(12)], [2048, -1024]);
        assert_eq!([delay.read(16), delay.read(20)], [-1024, 2048]);
    }
}
