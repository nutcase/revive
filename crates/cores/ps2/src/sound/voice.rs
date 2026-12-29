//! SPU2 sample playback. Each core has 24 voices sharing the same sound RAM.
//! Addresses are 20-bit halfword indices. Pitch uses 12 fractional bits.
use super::Spu;

const BLOCK: u32 = 28 << 12;
const ADDRESS: u32 = 0xffff8;
const MAX: i32 = 0x7fff;

#[derive(Default, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
enum Phase {
    #[default]
    Off,
    Attack,
    Decay,
    Sustain,
    Release,
}

#[derive(Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Voice {
    phase: Phase,
    counter: u32,
    address: u32,
    position: u32,
    flags: u8,
    decoded: bool,
    // Last output of the preceding block, then 28 decoded samples.
    samples: [i16; 29],
}

impl Voice {
    fn envelope(&mut self, level: u16, low: u16, high: u16) -> u16 {
        let level = i32::from(level & 0x7fff);
        let (shift, step, down, exp) = match self.phase {
            Phase::Off => return 0,
            Phase::Attack => (low >> 10 & 31, low >> 8 & 3, false, low & 0x8000 != 0),
            Phase::Decay => (low >> 4 & 15, 0, true, true),
            Phase::Sustain => (
                high >> 8 & 31,
                high >> 6 & 3,
                high & 0x4000 != 0,
                high & 0x8000 != 0,
            ),
            Phase::Release => (high & 31, 0, true, high & 32 != 0),
        };
        if shift == 31 && (step == 3 || self.phase == Phase::Release) {
            return level as u16;
        }
        let mut rate = 0x8000u32 >> shift.saturating_sub(11);
        let mut delta = (if down {
            i32::from(step) - 8
        } else {
            7 - i32::from(step)
        }) << 11u16.saturating_sub(shift);
        if exp && down {
            delta = (delta * level) >> 15;
        } else if exp && level > 0x6000 {
            let slowdown = (shift.saturating_sub(9)).min(2);
            rate >>= slowdown;
            delta >>= 2 - slowdown;
        }
        self.counter += rate.max(1);
        if self.counter < 0x8000 {
            return level as u16;
        }
        self.counter = 0;
        let level = (level + delta).clamp(0, MAX);
        self.phase = match self.phase {
            Phase::Attack if level == MAX => Phase::Decay,
            Phase::Decay if level <= (i32::from(low & 15) + 1) * 0x800 => Phase::Sustain,
            Phase::Release if level == 0 => Phase::Off,
            phase => phase,
        };
        level as u16
    }

    fn decode(&mut self, block: &[u8]) {
        const FILTERS: [(i32, i32); 5] = [(0, 0), (60, 0), (115, -52), (98, -55), (122, -60)];
        let (a, b) = FILTERS
            .get((block[0] >> 4) as usize)
            .copied()
            .unwrap_or_default();
        let shift = match block[0] & 15 {
            n @ 0..=12 => n,
            _ => 9,
        };
        self.flags = block[1] & 7;
        let mut prev = i32::from(self.samples[28]);
        let mut older = i32::from(self.samples[27]);
        self.samples[0] = prev as i16;
        for (i, out) in self.samples[1..].iter_mut().enumerate() {
            let nibble = block[2 + i / 2] >> ((i & 1) * 4);
            let delta = i32::from(((nibble as i16) << 12) >> shift);
            let value = delta + ((prev * a + older * b + 32) >> 6);
            older = prev;
            prev = value.clamp(-32768, 32767);
            *out = prev as i16;
        }
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Voices {
    units: [[Voice; 24]; 2],
    active: [u32; 2],
}

fn address(spu: &Spu, reg: usize) -> u32 {
    (u32::from(spu.get(reg)) << 16 | u32::from(spu.get(reg + 2))) & ADDRESS
}
fn store_address(spu: &mut Spu, reg: usize, at: u32) {
    spu.set(reg, (at >> 16) as u16);
    spu.set(reg + 2, at as u16);
}

// Direct-mode volume is a signed 15-bit value. Sweeps are not modeled.
fn volume(v: u16) -> i32 {
    i32::from((v << 1) as i16)
}

impl Voices {
    pub(super) fn valid(&self) -> bool {
        self.active.iter().zip(&self.units).all(|(&mask, voices)| {
            mask >> 24 == 0
                && voices.iter().enumerate().all(|(i, v)| {
                    (mask & (1 << i) != 0) == (v.phase != Phase::Off)
                        && v.position < BLOCK + 0x4000
                        && v.address & !ADDRESS == 0
                        && v.counter < 0x8000
                })
        })
    }

    pub(super) fn key(&mut self, spu: &mut Spu, reg: usize, bits: u16) {
        let core = reg >> 10;
        let base = core * 0x400;
        let first = (reg & 2) * 8;
        for i in 0..(24 - first).min(16) {
            if bits & (1 << i) == 0 {
                continue;
            }
            let n = first + i;
            let voice = &mut self.units[core][n];
            if reg & 4 != 0 {
                if voice.phase != Phase::Off {
                    voice.phase = Phase::Release;
                    voice.counter = 0;
                }
                continue;
            }
            let addr = base + 0x1c0 + 12 * n;
            let start = address(spu, addr);
            *voice = Voice {
                phase: Phase::Attack,
                address: start,
                ..Default::default()
            };
            self.active[core] |= 1 << n;
            let endx = base + 0x340 + (reg & 2);
            spu.set(endx, spu.get(endx) & !(1 << i));
            spu.set(base + n * 16 + 10, 0);
            store_address(spu, addr + 8, start);
        }
    }

    pub(super) fn mix(&mut self, spu: &mut Spu, volumes: &[u16; 8]) -> [i32; 2] {
        if self.active == [0; 2] {
            return [0; 2];
        }
        let mut sum = [0i32; 2];
        for core in 0..2 {
            let base = core * 0x400;
            let mix = spu.get(base + 0x198);
            let mut pending = self.active[core];
            let mut dry = [0i32; 2];
            while pending != 0 {
                let n = pending.trailing_zeros() as usize;
                pending &= pending - 1;
                let v = &mut self.units[core][n];
                let reg = base + n * 16;
                let addr = base + 0x1c0 + n * 12;
                let bank = base + 2 * (n / 16);
                let bit = 1 << (n % 16);
                // Decode once per block, retaining the filter history across loops.
                if v.position >= BLOCK {
                    v.position -= BLOCK;
                    if v.flags & 1 != 0 {
                        spu.set(bank + 0x340, spu.get(bank + 0x340) | bit);
                        if v.flags & 2 == 0 {
                            v.phase = Phase::Off;
                        }
                        v.address = address(spu, addr + 4);
                    } else {
                        v.address = (v.address + 8) & ADDRESS;
                    }
                }
                if v.phase != Phase::Off && !v.decoded {
                    let at = v.address as usize * 2;
                    v.decode(spu.ram.get(at..at + 16).unwrap_or(&[0; 16]));
                    if v.flags & 4 != 0 {
                        store_address(spu, addr + 4, v.address);
                    }
                    v.decoded = true;
                    store_address(spu, addr + 8, v.address + 1);
                }
                let level = v.envelope(spu.get(reg + 10), spu.get(reg + 6), spu.get(reg + 8));
                spu.set(reg + 10, level);
                if v.phase == Phase::Off {
                    self.active[core] &= !(1 << n);
                    continue;
                }
                let pos = (v.position >> 12) as usize;
                let prev = i32::from(v.samples[pos]);
                let sample = prev
                    + (((i32::from(v.samples[pos + 1]) - prev) * (v.position & 4095) as i32) >> 12);
                let sample = (sample * i32::from(level)) >> 15;
                v.position += u32::from(spu.get(reg + 4).min(0x4000));
                if v.position >= BLOCK {
                    v.decoded = false;
                }
                for (ch, dst) in dry.iter_mut().enumerate() {
                    if spu.get(bank + 0x188 + ch * 8) & bit != 0 && mix & (0x800 >> ch) != 0 {
                        *dst += (sample * volume(spu.get(reg + ch * 2))) >> 15;
                    }
                }
            }
            for ch in 0..2 {
                // Core 0 is the external input to core 1.
                if core == 1 && mix & (8 >> ch) != 0 {
                    dry[ch] += (sum[ch] * i32::from(volumes[ch + 4] as i16)) >> 15;
                }
                let master = if core == 0 {
                    spu.get(0x760 + ch * 2)
                } else {
                    volumes[ch]
                };
                sum[ch] = (dry[ch].clamp(-32768, 32767) * volume(master)) >> 15;
            }
        }
        sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_nibbles_predictor_history_and_saturation() {
        let mut voice = Voice::default();
        let mut b = [0; 16];
        b[2] = 0x87;
        b[15] = 0x21;
        voice.decode(&b);
        assert_eq!(&voice.samples[1..3], &[28672, -32768]);
        b = [0; 16];
        b[0] = 0x10;
        voice.decode(&b);
        assert_eq!(&voice.samples[..3], &[8192, 7680, 7200]);
        b.fill(0x77);
        b[0] = 0x10;
        voice.decode(&b);
        assert_eq!(voice.samples[28], 32767);
    }

    #[test]
    fn voice_23_loops_at_half_pitch_and_releases_on_high_bank_key_off() {
        let mut voices = Voices::default();
        let mut spu = Spu::default();
        let mut block = [0x22; 16];
        block[0] = 0;
        block[1] = 7;
        spu.set(0x5aa, 0x4000);
        spu.transfer(1, &mut block, true);
        spu.set(0x570, 0x3fff);
        spu.set(0x574, 0x800);
        spu.set(0x576, 0x00ff);
        spu.set(0x58a, 0x80);
        spu.set(0x598, 0xc00);
        spu.set(0x6d6, 0x4000);
        voices.key(&mut spu, 0x5a2, 0x80);
        for i in 0..56 {
            let [l, r] = voices.mix(&mut spu, &[0x3fff; 8]);
            if i > 4 {
                assert!(l > 7800);
            }
            assert_eq!(r, 0);
        }
        assert_eq!(spu.get(0x742), 0);
        assert_eq!(spu.get(0x6da), 0x4000);
        assert!(voices.mix(&mut spu, &[0x3fff; 8])[0] > 7800);
        assert_eq!(spu.get(0x742), 0x80);
        voices.key(&mut spu, 0x5a6, 0x80);
        for _ in 0..3 {
            voices.mix(&mut spu, &[0x3fff; 8]);
        }
        assert_eq!(voices.active, [0; 2]);
        assert_eq!(spu.get(0x57a), 0);
        voices.key(&mut spu, 0x5a2, 0x80);
        assert_eq!(spu.get(0x742), 0);
    }
}
