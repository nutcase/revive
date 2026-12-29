//! SPU2 sample playback. Each core has 24 voices sharing the same sound RAM.
//! Addresses are 20-bit halfword indices. Pitch uses 12 fractional bits.
use super::{Spu, reverb::Reverb};

// Four-point Gaussian interpolation, indexed by the upper eight pitch
// fraction bits. Reconstruct the symmetric PSX-SPX curve from 16-step
// knots at compile time (within one Q15 unit of the tabulated weights).
const fn coefficients() -> [[i32; 4]; 256] {
    const KNOTS: [i32; 35] = [
        -1, -1, 0, 3, 15, 39, 84, 156, 266, 424, 643, 935, 1312, 1789, 2374, 3079, 3910, 4871,
        5959, 7170, 8489, 9901, 11382, 12905, 14439, 15948, 17396, 18746, 19959, 21004, 21848,
        22467, 22842, 22963, 22826,
    ];
    let mut curve = [0; 512];
    let mut i = 0;
    while i < 512 {
        let k = i / 16;
        let (a, b, c, d) = (KNOTS[k], KNOTS[k + 1], KNOTS[k + 2], KNOTS[k + 3]);
        let t = (i % 16) as i32;
        let cubic = 3 * (b - c) + d - a;
        let quadratic = 2 * a - 5 * b + 4 * c - d;
        let delta = t * ((c - a) * 256 + t * (quadratic * 16 + t * cubic));
        curve[i] = b + ((delta + 4096) >> 13);
        i += 1;
    }
    let mut table = [[0; 4]; 256];
    i = 0;
    while i < 256 {
        table[i] = [curve[255 - i], curve[511 - i], curve[256 + i], curve[i]];
        i += 1;
    }
    table
}
static GAUSS: [[i32; 4]; 256] = coefficients();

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

    fn interpolate(&self, history: [i16; 2]) -> i32 {
        let pos = (self.position >> 12) as usize;
        let weights = GAUSS[(self.position >> 4 & 255) as usize];
        let s = &self.samples;
        let taps = match pos {
            0 => [history[0], history[1], s[0], s[1]],
            1 => [history[1], s[0], s[1], s[2]],
            _ => [s[pos - 2], s[pos - 1], s[pos], s[pos + 1]],
        };
        taps.into_iter()
            .zip(weights)
            .map(|(x, w)| i32::from(x) * w)
            .sum::<i32>()
            >> 15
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
pub(crate) struct Effects {
    history: [[[i16; 2]; 24]; 2],
    pub(super) reverb: [Reverb; 2],
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Voices {
    #[serde(skip)]
    pub(crate) effects: Effects,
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
            self.effects.history[core][n] = [0; 2];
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
        let mut sum = [0i32; 2];
        for core in 0..2 {
            let base = core * 0x400;
            let mix = spu.get(base + 0x198);
            let mut pending = self.active[core];
            let mut dry = [0i32; 2];
            let mut wet = [0i32; 2];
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
                    self.effects.history[core][n] = [v.samples[26], v.samples[27]];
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
                let sample = v.interpolate(self.effects.history[core][n]);
                let sample = (sample * i32::from(level)) >> 15;
                v.position += u32::from(spu.get(reg + 4).min(0x4000));
                if v.position >= BLOCK {
                    v.decoded = false;
                }
                for (ch, dst) in dry.iter_mut().enumerate() {
                    let value = (sample * volume(spu.get(reg + ch * 2))) >> 15;
                    if spu.get(bank + 0x188 + ch * 8) & bit != 0 && mix & (0x800 >> ch) != 0 {
                        *dst += value;
                    }
                    if spu.get(bank + 0x18c + ch * 8) & bit != 0 && mix & (0x200 >> ch) != 0 {
                        wet[ch] += value;
                    }
                }
            }
            if core == 1 {
                for ch in 0..2 {
                    let external = (sum[ch] * i32::from(volumes[ch + 4] as i16)) >> 15;
                    if mix & (8 >> ch) != 0 {
                        dry[ch] += external;
                    }
                    if mix & (2 >> ch) != 0 {
                        wet[ch] += external;
                    }
                }
            }
            let effect = self.effects.reverb[core].mix(spu, core, wet);
            for ch in 0..2 {
                let gain = if core == 0 {
                    spu.get(0x764 + ch * 2)
                } else {
                    volumes[2 + ch]
                };
                dry[ch] += (effect[ch] * i32::from(gain as i16)) >> 15;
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
    fn gaussian_taps_use_the_previous_block_and_keep_constant_gain() {
        let mut v = Voice::default();
        v.samples.fill(0x4000);
        for (i, weights) in GAUSS.iter().enumerate() {
            let mut mirrored = GAUSS[255 - i];
            mirrored.reverse();
            assert_eq!(*weights, mirrored);
            v.position = (i as u32) << 4;
            assert!((16317..=16322).contains(&v.interpolate([0x4000; 2])));
        }
        v.samples.fill(0);
        v.position = 0;
        // At the start of a block the peak weight is on the second-last
        // sample of the previous block, moving to its last one at phase 1.
        assert_eq!(v.interpolate([0, 16384]), 22963 >> 1);
        v.position = 1 << 12;
        v.samples[0] = 16384;
        assert_eq!(v.interpolate([0; 2]), 22963 >> 1);
    }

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
