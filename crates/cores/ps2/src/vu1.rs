//! Synchronous VU1 micro mode. Addresses are instruction or vector indices.
use crate::vu0::Vu0;
mod blocks;
pub(super) use blocks::Blocks;
pub(crate) use blocks::{Instruction, Lower};
mod worker;
pub(super) use worker::Worker;

#[derive(Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Vu1 {
    pub vf: Vu0,
    // Transient within execute(). No in-flight pairs survive a microprogram.
    #[serde(skip)]
    pub(super) mac_history: u64,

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

// VU mask bits select x through w in reverse bit order.
const LANE_MASK: [u128; 16] = {
    let mut masks = [0; 16];
    let mut bits = 0;
    while bits < 16 {
        let mut lane = 0;
        while lane < 4 {
            if bits & (8 >> lane) != 0 {
                masks[bits] |= (u32::MAX as u128) << (32 * lane);
            }
            lane += 1;
        }
        bits += 1;
    }
    masks
};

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
        // VU0 and synchronous stepping share the same pair semantics.
        self.execute::<false>(code, data, start, &mut Blocks::default())
    }

    pub(super) fn execute<const CACHED: bool>(
        &mut self,
        code: &[u8],
        data: &mut Vec<u8>,
        start: Option<u16>,
        cache: &mut Blocks,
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
        self.mac_history = u64::from(self.vf.mac) * 0x0001_0001_0001_0001;
        let mut end = false;
        // A taken branch replaces the PC following the delay slot.
        let mut next_pc = (self.pc + 1) & pc_mask;

        let mut remaining = 65536usize;
        while remaining > 0 {
            let start = usize::from(self.pc);
            // A delay slot crossing a block boundary must execute alone.
            let delay = end || next_pc != ((self.pc + 1) & pc_mask);
            let single;
            let block = if CACHED {
                cache.prepare(code, start);
                let block = cache.block(start);
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                if !delay
                    && data.len() == 16384
                    && pc_mask == 2047
                    && let Some(native) = &cache.native
                    && let Some(done) = native.run(self, data, &mut remaining, block)?
                {
                    if done {
                        return Ok(());
                    }
                    next_pc = (self.pc + 1) & pc_mask;
                    continue;
                }
                block
            } else {
                single = [Instruction::decode(&code.as_chunks::<8>().0[start])];
                &single[..]
            };
            let count = if delay { 1 } else { remaining.min(block.len()) };
            remaining -= count;
            let mut pairs = &block[..count];
            if CACHED {
                let mut pc = self.pc;
                // A cached block ends at the first branch/E bit and its
                // delay slot, or earlier at wrap/budget. Only group pairs
                // known to fall through. Keep the MAC pipeline live across
                // blocks because the following block may start with FMAND.
                while pairs.len() >= 6 {
                    let (chunk, rest) = pairs.split_first_chunk::<4>().unwrap();
                    for op in chunk {
                        self.mac_history = (self.mac_history << 16) | u64::from(self.vf.mac);
                        if let Err(e) =
                            (op.exec)(self, op.hi, op.lo, data, pc, pc_mask, &mut next_pc)
                        {
                            self.pc = pc + 1;
                            return Err(e);
                        }
                        pc += 1;
                    }
                    pairs = rest;
                }
                if pc != self.pc {
                    self.pc = pc;
                    next_pc = pc + 1;
                }
            }
            for &Instruction {
                lo, hi, kind, exec, ..
            } in pairs
            {
                let pc = self.pc;
                self.pc = next_pc;
                next_pc = (next_pc + 1) & pc_mask;
                // FMAND sees flags four cycles after the producing upper op.
                // Approximate one cycle per issued pair, including delay slots.
                self.mac_history = (self.mac_history << 16) | u64::from(self.vf.mac);
                if CACHED {
                    exec(self, hi, lo, data, pc, pc_mask, &mut next_pc)?;
                } else {
                    self.apply(kind, hi, lo, data, pc, pc_mask, &mut next_pc)?;
                }
                if end {
                    return Ok(());
                }
                end = hi & (1 << 30) != 0;
            }
        }
        Err(format!("VU1 exceeded instruction budget at {:#x}", self.pc))
    }

    // Keep this inlined so block handlers can specialize the lower operation.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply(
        &mut self,
        kind: Lower,
        hi: u32,
        lo: u32,
        data: &mut [u8],
        pc: u16,
        pc_mask: u16,
        next_pc: &mut u16,
    ) -> Result<(), String> {
        let old_clip = self.vf.clip;
        let old_s = self.vf.read((lo >> 11 & 31) as usize);
        // A paired upper instruction can overwrite the divisor while
        // itself reading Q. Latch both inputs before committing either.
        let old_t = self.vf.read((lo >> 16 & 31) as usize);
        if hi & 0x7ff != 0x2ff {
            self.vf
                .execute(hi)
                .map_err(|e| format!("VU upper at {pc:#05x}: {e}"))?;
        }
        if kind == Lower::Immediate {
            self.vf.i = lo;
        } else if kind != Lower::Idle {
            let s = (lo >> 11 & 31) as usize;
            let t = (lo >> 16 & 31) as usize;
            let is = self.vi[s & 15];
            let it = self.vi[t & 15];
            let imm = ((lo << 21) as i32 >> 21) as u16;
            let mask = (data.len() / 16 - 1) as u16;
            let branch = |v: u16| (pc + 1).wrapping_add(v) & pc_mask;
            let auto = matches!(kind, Lower::LoadAuto | Lower::StoreAuto);
            let imm = if auto || matches!(kind, Lower::ReadIndirect | Lower::WriteIndirect) {
                0
            } else {
                imm
            };
            let addr = |v: u16| usize::from(v.wrapping_add(imm) & mask) * 16;
            match kind {
                Lower::Load | Lower::Store | Lower::LoadAuto | Lower::StoreAuto => {
                    let load = matches!(kind, Lower::Load | Lower::LoadAuto);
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
                    let lanes = LANE_MASK[(lo >> 21 & 15) as usize];
                    let memory = u128::from_le_bytes(block.try_into().unwrap());
                    if load {
                        self.vf
                            .write(t, (memory & lanes) | (self.vf.read(t) & !lanes));
                    } else {
                        block.copy_from_slice(&((old_s & lanes) | (memory & !lanes)).to_le_bytes());
                    }
                }
                Lower::AddImm | Lower::SubImm => {
                    let n = ((lo >> 10) & 0x7800 | (lo & 2047)) as u16;
                    self.vi[t & 15] = if lo >> 25 == 8 {
                        is.wrapping_add(n)
                    } else {
                        is.wrapping_sub(n)
                    };
                }
                Lower::ClipEq => self.vi[1] = u16::from(old_clip == lo & 0xffffff),
                Lower::ClipSet => self.vf.clip = lo & 0xffffff,
                Lower::ClipAnd => self.vi[1] = u16::from(old_clip & lo & 0xffffff != 0),
                Lower::ClipOr => self.vi[1] = u16::from((old_clip | lo) & 0xffffff == 0xffffff),
                Lower::ClipGet => self.vi[t & 15] = old_clip as u16 & 4095,
                Lower::MacAnd => self.vi[t & 15] = is & (self.mac_history >> 48) as u16,
                Lower::Link => {
                    self.vi[t & 15] = (pc + 2) & pc_mask;
                    *next_pc = if lo >> 25 == 0x21 {
                        branch(imm)
                    } else {
                        is & pc_mask
                    };
                }
                Lower::Jump => *next_pc = is & pc_mask,
                Lower::CompareZero => {
                    if match lo >> 25 {
                        0x2c => (is as i16) < 0,
                        0x2d => (is as i16) > 0,
                        0x2e => (is as i16) <= 0,
                        _ => (is as i16) >= 0,
                    } {
                        *next_pc = branch(imm)
                    }
                }
                Lower::Read | Lower::Write | Lower::ReadIndirect | Lower::WriteIndirect => {
                    let read = matches!(kind, Lower::Read | Lower::ReadIndirect);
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
                Lower::Mtir => self.vi[t & 15] = crate::vu0::mtir(lo, old_s),
                Lower::Mfir => self.vf.mfir(lo, is),
                Lower::Add => self.vi[(lo >> 6 & 15) as usize] = is.wrapping_add(it),
                Lower::Sub => self.vi[(lo >> 6 & 15) as usize] = is.wrapping_sub(it),
                Lower::AddShort => {
                    self.vi[t & 15] = is.wrapping_add(((lo << 21) as i32 >> 27) as u16)
                }
                Lower::And => self.vi[(lo >> 6 & 15) as usize] = is & it,
                Lower::Or => self.vi[(lo >> 6 & 15) as usize] = is | it,
                Lower::Branch => *next_pc = branch(imm),
                Lower::Compare => {
                    if (is == it) == (lo >> 25 == 0x28) {
                        *next_pc = branch(imm)
                    }
                }
                Lower::Move => {
                    let lanes = LANE_MASK[(lo >> 21 & 15) as usize];
                    self.vf
                        .write(t, (old_s & lanes) | (self.vf.read(t) & !lanes));
                }
                Lower::Divide => {
                    self.vf.q = crate::vu0::quotient(lo, old_s, old_t);
                }
                Lower::Vector => self.vf.execute(lo)?,
                Lower::Top => self.vi[t & 15] = self.top,
                Lower::Itop => self.vi[t & 15] = self.itop,
                Lower::Kick if data.len() == 16384 => self.kick(data, is)?,
                _ => return Err(format!("VU lower at {pc:#05x}: {lo:#010x}")),
            }
            self.vi[0] = 0;
        }
        Ok(())
    }
    fn kick(&mut self, data: &[u8], start: u16) -> Result<(), String> {
        let memory = data.as_chunks::<16>().0;
        let mut at = usize::from(start) & 1023;
        let mut left = 1024;
        while left != 0 {
            let tag = u128::from_le_bytes(memory[at]);
            let loops = tag as usize & 32767;
            let n = (tag >> 60) as usize & 15;
            let items = loops * if n == 0 { 16 } else { n };
            let count = 1 + match tag >> 58 & 3 {
                0 => items,
                1 => items.div_ceil(2),
                _ => loops,
            };
            // Copy through the end of this packet, wrapping at VU memory.
            // Malformed lists still retire at most one full traversal.
            let available = Self::GIF_LIMIT.saturating_sub(self.gif.len());
            let len = count.min(left).min(available);
            let first = len.min(1024 - at);
            self.gif.extend(
                memory[at..at + first]
                    .iter()
                    .copied()
                    .map(u128::from_le_bytes),
            );
            if first < len {
                self.gif.extend(
                    memory[..len - first]
                        .iter()
                        .copied()
                        .map(u128::from_le_bytes),
                );
            }
            if len < count.min(left) {
                return Self::check_gif_len(self.gif.len() + 1);
            }
            if len == count && tag & 32768 != 0 {
                return Ok(());
            }
            at = (at + len) & 1023;
            left -= len;
        }
        Err("VU1 XGKICK missing EOP".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmand_reads_successive_sign_masks_four_pairs_later_across_branch() {
        // SUB.x and SUB.y generate different signs for two clipping planes.
        // Branch over a NOP. The delay slot still advances the flag pipeline.
        let pairs = [
            0x0101_002c_8000_033cu64, // SUB.x vf0, vf0, vf1
            0x0081_002c_8000_033c,    // SUB.y vf0, vf0, vf1
            0x0000_02ff_4000_0002,    // B +2
            0x0000_02ff_3402_0800,    // FMAND vi2, vi1 (incoming MAC)
            0x0000_02ff_8000_033c,    // skipped
            0x4000_02ff_3403_0800,    // FMAND vi3, vi1 (X)
            0x0000_02ff_3404_0800,    // FMAND vi4, vi1 (Y)
        ];
        for size in [4096, 16384] {
            let mut code = vec![0; size];
            let bytes = pairs.map(u64::to_le_bytes);
            code[..bytes.len() * 8].copy_from_slice(bytes.as_flattened());
            let mut vu = Vu1::default();
            vu.vf.write(1, 0x3f80_0000_3f80_0000);
            vu.vi[1] = 0xf0;
            let mut blocks = Blocks::new(size / 8);
            for cached in [false, true] {
                vu.vf.mac = 0x21;
                vu.vi[2..5].fill(0);
                let mut data = Vec::new();
                if cached {
                    vu.execute::<true>(&code, &mut data, Some(0), &mut blocks)
                        .unwrap();
                } else {
                    vu.run(&code, &mut data, Some(0)).unwrap();
                }
                assert_eq!(&vu.vi[2..5], &[0x20, 0x80, 0x40]);
            }
        }
    }

    #[test]
    fn kick_wraps_through_payload_and_stops_at_complete_eop() {
        let mut vu = Vu1::default();
        let mut data = vec![0; 16384];
        // Three REGLIST values occupy two words. A zero-loop EOP follows.
        let words = [(1u128 << 58) | (3 << 60) | 1, 0x8000, 7, 0x8000];
        for (i, word) in words.iter().enumerate() {
            let at = ((1022 + i) & 1023) * 16;
            data[at..at + 16].copy_from_slice(&word.to_le_bytes());
        }
        vu.kick(&data, 2046).unwrap();
        assert_eq!(vu.gif, words);
        vu.gif.resize(Vu1::GIF_LIMIT - 2, 0);
        assert!(vu.kick(&data, 1022).unwrap_err().contains("overflow"));
        assert_eq!(&vu.gif[Vu1::GIF_LIMIT - 2..], &words[..2]);
        vu.gif.clear();
        data[..16].copy_from_slice(&((2u128 << 58) | 0x8400).to_le_bytes());
        assert!(vu.kick(&data, 0).unwrap_err().contains("missing EOP"));
        assert_eq!(vu.gif.len(), 1024);
    }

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
    fn masked_move_preserves_unselected_lanes_and_nop_ends_delay_slot() {
        let mut code = vec![0; 4096];
        let mut vu = Vu1::default();
        vu.vf.write(1, u128::MAX);
        for mask in 0..16u64 {
            vu.vf.write(2, 0);
            let pair = 0x4000_02ff_8002_0b3c | (mask << 21);
            code[..8].copy_from_slice(&pair.to_le_bytes());
            code[8..16].copy_from_slice(&0x0000_02ff_8000_033cu64.to_le_bytes());
            vu.run(&code, &mut Vec::new(), Some(0)).unwrap();
            assert_eq!(vu.pc, 2);
            for lane in 0..4 {
                let expected = if mask & (8 >> lane) != 0 { u32::MAX } else { 0 };
                assert_eq!((vu.vf.read(2) >> (32 * lane)) as u32, expected);
            }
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
