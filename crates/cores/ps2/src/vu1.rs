//! Synchronous VU1 micro mode. Addresses are instruction or vector indices.
use crate::vu0::Vu0;
mod worker;
pub(super) use worker::Worker;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Vu1 {
    pub vf: Vu0,

    pub vi: [u16; 16],
    pub pc: u16,
    pub top: u16,
    pub itop: u16,
    pub dbf: bool,
    pub partial: u128,
    pub parts: u8,
    pub cycle: u16,
    pub pack: u8,
    pub gif: Vec<u128>,
}

impl Vu1 {
    const GIF_LIMIT: usize = 16384;

    pub(super) fn check_gif_len(len: usize) -> Result<(), String> {
        if len > Self::GIF_LIMIT {
            return Err("VU1 GIF queue overflow".into());
        }
        Ok(())
    }

    pub fn valid(&self, id: usize) -> bool {
        self.pc < (512 << (id * 2))
            && self.vi[0] == 0
            && self.gif.len() <= Self::GIF_LIMIT
            && self.pack & 3 < 3
            && self.parts < 4
            && self.cycle <= 256
    }
    pub fn run(
        &mut self,
        code: &[u8],
        data: &mut Vec<u8>,
        start: Option<u16>,
    ) -> Result<(), String> {
        if !matches!(code.len(), 4096 | 16384) {
            return Err("VU micro memory empty".into());
        }
        let pc_mask = (code.len() / 8 - 1) as u16;
        if let Some(addr) = start {
            self.pc = addr & pc_mask;
        }
        if data.is_empty() {
            data.resize(code.len(), 0);
        }
        let mut end = false;
        let mut target = None;
        for _ in 0..65536 {
            let pc = self.pc;
            let at = usize::from(pc) * 8;
            let pair = u64::from_le_bytes(code[at..at + 8].try_into().unwrap());
            let lo = pair as u32;
            let hi = (pair >> 32) as u32;
            self.pc = target.take().unwrap_or((pc + 1) & pc_mask);
            let old_clip = self.vf.clip;
            let old_mac = self.vf.mac;
            let old_s = self.vf.read((lo >> 11 & 31) as usize);
            // A paired upper instruction can overwrite the divisor while
            // itself reading Q. Latch both inputs before committing either.
            let old_t = self.vf.read((lo >> 16 & 31) as usize);
            self.vf
                .execute(hi)
                .map_err(|e| format!("VU upper at {pc:#05x}: {e}"))?;
            if hi >> 31 != 0 {
                self.vf.i = lo;
            } else {
                let s = (lo >> 11 & 31) as usize;
                let t = (lo >> 16 & 31) as usize;
                let is = self.vi[s & 15];
                let it = self.vi[t & 15];
                let imm = ((lo << 21) as i32 >> 21) as u16;
                let mask = (data.len() / 16 - 1) as u16;
                let branch = |v: u16| Some((pc + 1).wrapping_add(v) & pc_mask);
                let auto = lo >> 25 == 64 && matches!(lo & 2047, 0x37c..=0x37f);
                let indirect = lo >> 25 == 64 && matches!(lo & 2047, 0x3fe | 0x3ff);
                let kind = if auto {
                    lo & 1
                } else if indirect {
                    4 + (lo & 1)
                } else {
                    lo >> 25
                };
                let imm = if auto || indirect { 0 } else { imm };
                let addr = |v: u16| usize::from(v.wrapping_add(imm) & mask) * 16;
                match kind {
                    0 | 1 => {
                        let load = kind == 0;
                        let base = if load { s & 15 } else { t & 15 };
                        let mut ptr = self.vi[base];
                        if auto {
                            if lo & 2 != 0 {
                                ptr = ptr.wrapping_sub(1);
                                self.vi[base] = ptr;
                            } else {
                                self.vi[base] = ptr.wrapping_add(1);
                            }
                        }
                        let off = addr(ptr);
                        let block = &mut data[off..off + 16];
                        if (lo >> 21) & 15 == 15 {
                            if load {
                                self.vf
                                    .write(t, u128::from_le_bytes(block.try_into().unwrap()));
                            } else {
                                block.copy_from_slice(&old_s.to_le_bytes());
                            }
                        } else {
                            let mut bits =
                                (if load { self.vf.read(t) } else { old_s }).to_le_bytes();
                            for i in 0..4 {
                                if lo & (1 << (24 - i)) == 0 {
                                    continue;
                                }
                                let a = &mut bits[i * 4..i * 4 + 4];
                                let b = &mut block[i * 4..i * 4 + 4];
                                if load {
                                    a.copy_from_slice(b)
                                } else {
                                    b.copy_from_slice(a)
                                }
                            }
                            if load {
                                self.vf.write(t, u128::from_le_bytes(bits));
                            }
                        }
                    }
                    8 | 9 => {
                        let n = ((lo >> 10) & 0x7800 | (lo & 2047)) as u16;
                        self.vi[t & 15] = if lo >> 25 == 8 {
                            is.wrapping_add(n)
                        } else {
                            is.wrapping_sub(n)
                        };
                    }
                    0x10 => self.vi[1] = u16::from(old_clip == lo & 0xffffff),
                    0x11 => self.vf.clip = lo & 0xffffff,
                    0x12 => self.vi[1] = u16::from(old_clip & lo & 0xffffff != 0),
                    0x13 => self.vi[1] = u16::from((old_clip | lo) & 0xffffff == 0xffffff),
                    0x1c => self.vi[t & 15] = old_clip as u16 & 4095,
                    0x1a => self.vi[t & 15] = is & old_mac,
                    0x21 | 0x25 => {
                        self.vi[t & 15] = (pc + 2) & pc_mask;
                        target = if lo >> 25 == 0x21 {
                            branch(imm)
                        } else {
                            Some(is & pc_mask)
                        };
                    }
                    0x24 => target = Some(is & pc_mask),
                    0x2c..=0x2f => {
                        if match lo >> 25 {
                            0x2c => (is as i16) < 0,
                            0x2d => (is as i16) > 0,
                            0x2e => (is as i16) <= 0,
                            _ => (is as i16) >= 0,
                        } {
                            target = branch(imm)
                        }
                    }
                    4 | 5 => {
                        let read = kind == 4;
                        let off = addr(is);
                        for lane in 0..4 {
                            if lo & (1 << (24 - lane)) != 0 {
                                let b = &mut data[off + lane * 4..off + lane * 4 + 4];
                                if read {
                                    self.vi[t & 15] = u16::from_le_bytes([b[0], b[1]]);
                                } else {
                                    b.copy_from_slice(&u32::from(it).to_le_bytes());
                                }
                            }
                        }
                    }
                    0x40 if lo & 0x7ff == 0x3fc => {
                        self.vi[t & 15] = (old_s >> (32 * (lo >> 21 & 3))) as u16
                    }
                    0x40 if lo & 0x7ff == 0x3fd => {
                        let mut v = self.vf.read(t);
                        for lane in 0..4 {
                            if lo & (1 << (24 - lane)) != 0 {
                                let shift = lane * 32;
                                v = (v & !(0xffffffffu128 << shift))
                                    | (u128::from(is as i16 as u32) << shift);
                            }
                        }
                        self.vf.write(t, v);
                    }
                    0x40 if lo & 63 == 0x30 => {
                        self.vi[(lo >> 6 & 15) as usize] = is.wrapping_add(it)
                    }
                    0x40 if lo & 63 == 0x31 => {
                        self.vi[(lo >> 6 & 15) as usize] = is.wrapping_sub(it)
                    }
                    0x40 if lo & 63 == 0x32 => {
                        self.vi[t & 15] = is.wrapping_add(((lo << 21) as i32 >> 27) as u16)
                    }
                    0x40 if lo & 63 == 0x34 => self.vi[(lo >> 6 & 15) as usize] = is & it,
                    0x40 if lo & 63 == 0x35 => self.vi[(lo >> 6 & 15) as usize] = is | it,
                    0x20 => target = branch(imm),
                    0x28 | 0x29 => {
                        if (is == it) == (lo >> 25 == 0x28) {
                            target = branch(imm)
                        }
                    }
                    0x40 if lo & 0x7ff == 0x33c => {
                        let mut result = self.vf.read(t);
                        for lane in 0..4 {
                            if lo & (1 << (24 - lane)) != 0 {
                                let mask = u128::from(u32::MAX) << (32 * lane);
                                result = (result & !mask) | (old_s & mask);
                            }
                        }
                        self.vf.write(t, result);
                    }
                    0x40 if matches!(lo & 0x7ff, 0x3bc..=0x3be) => {
                        self.vf.q = crate::vu0::quotient(lo, old_s, old_t);
                    }
                    0x40 if matches!(lo & 0x7ff, 0x43c..=0x43f | 0x3bf | 0x33d) => {
                        self.vf.execute(lo)?
                    }
                    0x40 if lo & 0x7ff == 0x6bc => self.vi[t & 15] = self.top,
                    0x40 if lo & 0x7ff == 0x6bd => self.vi[t & 15] = self.itop,
                    0x40 if data.len() == 16384 && lo & 0x7ff == 0x6fc => self.kick(data, is)?,
                    _ => return Err(format!("VU lower at {pc:#05x}: {lo:#010x}")),
                }
                self.vi[0] = 0;
            }
            if end {
                return Ok(());
            }
            end = hi & (1 << 30) != 0;
        }
        Err(format!("VU1 exceeded instruction budget at {:#x}", self.pc))
    }

    fn kick(&mut self, data: &[u8], start: u16) -> Result<(), String> {
        let mut remaining = 0;
        let mut end = false;
        for i in 0..1024 {
            let at = ((usize::from(start) + i) & 1023) * 16;
            let q = u128::from_le_bytes(data[at..at + 16].try_into().unwrap());
            if remaining == 0 {
                let loops = (q & 32767) as usize;
                let n = ((q >> 60) & 15) as usize;
                let items = loops * if n == 0 { 16 } else { n };
                remaining = match q >> 58 & 3 {
                    0 => items,
                    1 => items.div_ceil(2),
                    _ => loops,
                };
                end = q & 32768 != 0;
            } else {
                remaining -= 1;
            }
            Self::check_gif_len(self.gif.len() + 1)?;
            self.gif.push(q);
            if end && remaining == 0 {
                return Ok(());
            }
        }
        Err("VU1 XGKICK missing EOP".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_division_reads_both_old_vectors_and_preserves_q_for_upper() {
        // MULq.xy vf2, vf3, Q writes both possible source lanes of the
        // lower instruction. It must still multiply by the incoming Q.
        let upper = 0x4000_0000u32 | (12 << 21) | (3 << 11) | (2 << 6) | 0x1c;
        let xy = |x: f32, y: f32| u128::from(x.to_bits()) | (u128::from(y.to_bits()) << 32);
        for (op, expected) in [(0x3bc, 3.0f32), (0x3bd, 2.0), (0x3be, 6.0)] {
            let mut vu = Vu1::default();
            vu.vf.q = 5.0f32.to_bits();
            vu.vf.write(2, xy(12., 4.));
            vu.vf.write(3, xy(7., 8.));
            // DIV / SQRT / RSQRT with vf2.x and vf2.y.
            let lower = 0x8000_0000u32 | (1 << 23) | (2 << 16) | (2 << 11) | op;
            let mut code = vec![0; 16384];
            code[..4].copy_from_slice(&lower.to_le_bytes());
            code[4..8].copy_from_slice(&upper.to_le_bytes());
            code[8..16].copy_from_slice(&0x0000_02ff_8000_03bfu64.to_le_bytes());
            vu.run(&code, &mut Vec::new(), Some(0)).unwrap();
            assert_eq!(vu.vf.read(2), xy(35., 40.));
            assert_eq!(f32::from_bits(vu.vf.q), expected);
        }
    }

    #[test]
    fn vector_transfers_preserve_unselected_words_and_wrap_addresses() {
        let mut vu = Vu1::default();
        let mut data = vec![0xff; 4096];
        let mut code = vec![0; 4096];
        vu.vi[1] = 255;
        vu.vf.write(2, 0x00000004_00000003_00000002_00000001);
        // SQ.xyzw vf2, 1(vi1), then LQ.xz vf3, 1(vi1).
        code[..8].copy_from_slice(&0x4000_02ff_03e1_1001u64.to_le_bytes());
        code[8..16].copy_from_slice(&0x0000_02ff_0143_0801u64.to_le_bytes());
        vu.run(&code, &mut data, Some(0)).unwrap();
        assert_eq!(&data[..16], &vu.vf.read(2).to_le_bytes());
        assert_eq!(vu.vf.read(3), 0x00000000_00000003_00000000_00000001);
        code[8..16].copy_from_slice(&0x0000_02ff_01e3_0801u64.to_le_bytes());
        vu.run(&code, &mut data, Some(0)).unwrap();
        assert_eq!(vu.vf.read(3), vu.vf.read(2));
    }

    #[test]
    fn mtir_reads_selected_word_and_mfir_sign_extends_into_masked_lanes() {
        let mut vu = Vu1::default();
        vu.vf.write(3, 0x1234_8ff0_0000_0003_0000_0002_0000_0001);
        vu.vf.write(5, 0x0000_0004_0000_0003_0000_0002_0000_0001);
        let mut code = vec![0; 16384];
        // MTIR vi4, vf3w, then MFIR.xz vf5, vi4 in the E-bit delay slot.
        code[..8].copy_from_slice(&0x4000_02ff_8064_1bfcu64.to_le_bytes());
        code[8..16].copy_from_slice(&0x0000_02ff_8145_23fdu64.to_le_bytes());
        vu.run(&code, &mut Vec::new(), Some(0)).unwrap();
        assert_eq!(vu.vi[4], 0x8ff0);
        assert_eq!(vu.vf.read(5), 0x0000_0004_ffff_8ff0_0000_0002_ffff_8ff0);
    }
}
