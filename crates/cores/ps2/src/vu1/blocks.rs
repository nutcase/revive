//! Decode straight-line VU microcode up to and including a delay slot.
use super::Vu1;

type Handler = fn(&mut Vu1, u32, u32, &mut [u8], u16, u16, &mut u16) -> Result<(), String>;

// Resolve lower dispatch and upper VNOP once. The specialized calls let
// the compiler omit unused pre-pair register reads in Vu1::apply.
macro_rules! lower_ops {
    ($($name:ident),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq)]
        pub(crate) enum Lower { $($name,)+ }

        impl Lower {
            fn handler(self, nop: bool) -> Handler {
                match self {
                    $(Self::$name => if nop {
                        |vu, _, lo, data, pc, mask, next| vu.apply(Self::$name, 0x2ff, lo, data, pc, mask, next)
                    } else {
                        |vu, hi, lo, data, pc, mask, next| vu.apply(Self::$name, hi, lo, data, pc, mask, next)
                    },)+
                }
            }
        }
    };
}

lower_ops!(
    Invalid,
    Idle,
    Immediate,
    Load,
    Store,
    LoadAuto,
    StoreAuto,
    Read,
    Write,
    ReadIndirect,
    WriteIndirect,
    AddImm,
    SubImm,
    ClipEq,
    ClipSet,
    ClipAnd,
    ClipOr,
    ClipGet,
    MacAnd,
    Link,
    Jump,
    CompareZero,
    Mtir,
    Mfir,
    Add,
    Sub,
    AddShort,
    And,
    Or,
    Branch,
    Compare,
    Move,
    Divide,
    Vector,
    Top,
    Itop,
    Kick
);

impl Lower {
    // For frequent NEON pairs, pass a constant upper function through
    // apply so LLVM can inline the vector math into the lower handler.
    // Normal functions use 6 bits, extended functions also occupy fd.
    // Keep register indices, lane masks and control bits from the program.
    fn decode_handler(self, hi: u32) -> Handler {
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        {
            macro_rules! specialize {
                ($mask:literal, $($lower:ident => [$($op:literal),+]),+ $(,)?) => {
                    match (self, hi & $mask) {
                        $($((Self::$lower, $op) => return |vu, hi, lo, data, pc, mask, next| {
                            vu.apply(Self::$lower, (hi & !$mask) | $op, lo, data, pc, mask, next)
                        },)+)+
                        _ => {}
                    }
                }
            }
            specialize!(0x3f,
                Idle => [0x03, 0x0b, 0x1b, 0x1c, 0x2a, 0x2c],
                AddImm => [0x2c], Load => [0x1c, 0x1e], Store => [0x0b],
                Mtir => [0x1c], Add => [0x0b, 0x2e],
            );
            specialize!(0x7ff,
                Idle => [0x1bc, 0xbd, 0xbe, 0x1ff],
                Move => [0x1ff, 0x13c], Load => [0x1ff, 0x13e],
                Store => [0xbd, 0xbe], Add => [0x1bc, 0xbd, 0x17c],
                AddImm => [0x17d], ClipAnd => [0xbe], Sub => [0x2fe],
            );
        }
        self.handler(hi & 0x7ff == 0x2ff)
    }

    fn decode(hi: u32, lo: u32) -> Self {
        if hi >> 31 != 0 {
            return Self::Immediate;
        }
        // MOVE without destination lanes and synchronous WAITQ.
        if lo == 0x8000_033c || lo == 0x8000_03bf {
            return Self::Idle;
        }
        match lo >> 25 {
            0 => Self::Load,
            1 => Self::Store,
            4 => Self::Read,
            5 => Self::Write,
            8 => Self::AddImm,
            9 => Self::SubImm,
            0x10 => Self::ClipEq,
            0x11 => Self::ClipSet,
            0x12 => Self::ClipAnd,
            0x13 => Self::ClipOr,
            0x1c => Self::ClipGet,
            0x1a => Self::MacAnd,
            0x21 | 0x25 => Self::Link,
            0x24 => Self::Jump,
            0x2c..=0x2f => Self::CompareZero,
            0x20 => Self::Branch,
            0x28 | 0x29 => Self::Compare,
            0x40 => match lo & 0x7ff {
                0x37c | 0x37e => Self::LoadAuto,
                0x37d | 0x37f => Self::StoreAuto,
                0x3fe => Self::ReadIndirect,
                0x3ff => Self::WriteIndirect,
                0x3fc => Self::Mtir,
                0x3fd => Self::Mfir,
                0x33c => Self::Move,
                0x3bc..=0x3be => Self::Divide,
                0x43c..=0x43f | 0x3bf | 0x33d => Self::Vector,
                0x6bc => Self::Top,
                0x6bd => Self::Itop,
                0x6fc => Self::Kick,
                _ => match lo & 63 {
                    0x30 => Self::Add,
                    0x31 => Self::Sub,
                    0x32 => Self::AddShort,
                    0x34 => Self::And,
                    0x35 => Self::Or,
                    _ => Self::Invalid,
                },
            },
            _ => Self::Invalid,
        }
    }
}

// Each entry describes one pair and, for block entry points, the
// number of contiguous pairs through the first control transfer.
#[derive(Clone, Copy)]
pub(crate) struct Instruction {
    pub(super) exec: Handler,
    pub(crate) hi: u32,
    pub(crate) lo: u32,
    pub(crate) kind: Lower,
    len: u16,
    generation: u32,
}

impl Instruction {
    pub(super) fn decode(bytes: &[u8; 8]) -> Self {
        let pair = u64::from_le_bytes(*bytes);
        let lo = pair as u32;
        let hi = (pair >> 32) as u32;
        let kind = Lower::decode(hi, lo);
        Self {
            exec: kind.decode_handler(hi),
            hi,
            lo,
            kind,
            len: 0,
            generation: 0,
        }
    }
    pub(crate) fn terminates(self) -> bool {
        self.hi & (1 << 30) != 0
            || matches!(
                self.kind,
                Lower::Branch | Lower::Link | Lower::Jump | Lower::Compare | Lower::CompareZero
            )
    }
}

// Changed MPG words invalidate all entry points, including overlapping
// blocks. VU1 also invalidates on worker ownership changes. VU0 keeps
// its cache until the next code change or interface reset.
#[derive(Default)]
pub(crate) struct Blocks {
    entries: Vec<Instruction>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) native: Option<Box<crate::jit::micro::Engine>>,
    generation: u32,
}
impl Blocks {
    pub(crate) fn new(pairs: usize) -> Self {
        Self {
            entries: vec![Instruction::default(); pairs],
            generation: 1,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            native: None,
        }
    }

    pub(crate) fn invalidate(&mut self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(engine) = &mut self.native {
            engine.invalidate();
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.entries.fill(Instruction::default());
            self.generation = 1;
        }
    }

    #[inline]
    pub(crate) fn prepare(&mut self, code: &[u8], start: usize) {
        if self.entries[start].generation != self.generation {
            self.decode(code, start);
        }
    }

    #[inline]
    pub(crate) fn block(&self, start: usize) -> &[Instruction] {
        &self.entries[start..start + self.entries[start].len as usize]
    }

    #[cold]
    fn decode(&mut self, code: &[u8], start: usize) {
        let mut len = 0;
        // Include the delay slot unless it wraps at the end of micro RAM.
        // Never mark an interior instruction as a block entry.
        let mut delay = false;
        for (slot, bytes) in self.entries[start..]
            .iter_mut()
            .zip(&code.as_chunks::<8>().0[start..])
        {
            len += 1;
            if slot.generation != self.generation {
                *slot = Instruction::decode(bytes);
            }
            if delay {
                break;
            }
            delay = slot.terminates();
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(engine) = &mut self.native {
            let end = start + len as usize;
            engine.install(start, &code[start * 8..end * 8], &self.entries[start..end]);
        }
        self.entries[start].len = len;
        self.entries[start].generation = self.generation;
    }
}

impl Default for Instruction {
    fn default() -> Self {
        Self {
            exec: Lower::Invalid.handler(false),
            lo: 0,
            hi: 0,
            kind: Lower::Invalid,
            len: 0,
            generation: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOP: u64 = 0x0000_02ff_8000_033c;
    const END: u64 = 1 << 62;

    fn program(start: usize, words: &[u64]) -> Vec<u8> {
        let mut code = NOP.to_le_bytes().repeat(2048);
        for (i, word) in words.iter().enumerate() {
            let offset = ((start + i) % 2048) * 8;
            code[offset..offset + 8].copy_from_slice(&word.to_le_bytes());
        }
        code
    }

    fn compare(code: &[u8], start: u16) -> (Vu1, Result<(), String>) {
        let mut cache = Blocks::new(2048);
        let mut vu = Vu1::default();
        let mut reference = Vu1::default();
        let mut memory = Vec::new();
        let mut expected = Vec::new();
        let mut result = Ok(());
        for _ in 0..2 {
            result = vu.execute::<true>(code, &mut memory, Some(start), &mut cache);
            assert_eq!(result, reference.run(code, &mut expected, Some(start)));
            assert_eq!(vu.pc, reference.pc);
            assert_eq!(vu.vi, reference.vi);
            assert_eq!(vu.vf.control(), reference.vf.control());
            assert_eq!(vu.vf.status, reference.vf.status);
            for n in 0..32 {
                assert_eq!(vu.vf.read(n), reference.vf.read(n));
            }
            assert_eq!(memory, expected);
            assert_eq!(vu.gif, reference.gif);
        }
        (vu, result)
    }

    #[test]
    fn wrapped_branch_and_nested_delay_slots() {
        let branch = 0x0000_02ff_4000_0002;
        let add = 0x0000_02ff_1001_0801;
        let invalid = 0x0000_02ff_8000_07ff;
        for start in [0, 2046, 2047] {
            let code = program(start, &[branch, branch, invalid, add, add | END, add]);
            let (vu, r) = compare(&code, start as u16);
            r.unwrap();
            assert_eq!(vu.vi[1], 6);
            assert_eq!(vu.pc, (start as u16 + 6) & 2047);
            let code = program(start, &[branch, add | END, invalid, add, invalid]);
            let (vu, r) = compare(&code, start as u16);
            r.unwrap();
            assert_eq!(vu.vi[1], 4);
            assert_eq!(vu.pc, (start as u16 + 4) & 2047);
        }
    }

    #[test]
    fn grouped_pairs_preserve_mac_delay_end_and_fault_pc() {
        let add = 0x0000_02ff_1001_0801;
        let invalid = 0x0000_02ff_8000_07ff;
        for n in 0..12 {
            let mut words = vec![add; 16];
            words[14] |= END;
            words[n] = invalid;
            let (vu, result) = compare(&program(0, &words), 0);
            assert!(result.is_err());
            assert_eq!(vu.pc as usize, n + 1);
            // compare executes the same program twice to exercise the cache.
            assert_eq!(vu.vi[1] as usize, n * 2);
        }
        // A signed subtract in the first group feeds FMAND in the
        // second. Finish the delay slot at the end of micro RAM.
        let words = [
            0x0000_02ff_1001_00ff, // IADDIU vi1, vi0, 255
            0x0020_002c_8000_033c, // SUB.w vf0, vf0, vf0 sets zero
            NOP,
            NOP,
            NOP,
            0x0000_02ff_3402_0800, // FMAND vi2, vi1
            NOP,
            NOP,
            add | END,
            add,
        ];
        let (vu, result) = compare(&program(2038, &words), 2038);
        result.unwrap();
        assert_eq!(vu.pc, 0);
        assert_eq!(vu.vi[2] & 1, 1);
    }

    #[test]
    fn block_budget_and_fault_pc_match_single_steps() {
        let (_, r) = compare(&program(0, &[NOP, 0x0000_02ff_4000_07fe, NOP]), 0);
        assert!(r.unwrap_err().contains("instruction budget"));
        let (vu, r) = compare(
            &program(0, &[0x0000_02ff_4000_0007, 0x0000_02ff_8000_07ff]),
            0,
        );
        assert_eq!(vu.pc, 8);
        assert!(r.unwrap_err().contains("VU lower at 0x001"));
    }

    #[test]
    fn immediates_do_not_branch_and_upper_writes_preserve_lower_inputs() {
        // LOI sets I even though the literal looks like a branch.
        // MULi writes vf1 as SQ stores its pre-pair value at vector zero.
        let code = program(
            0,
            &[
                0x8000_02ff_4000_0002,
                0x0000_02ff_81e1_033c,
                0x41e0_085e_03e0_0800,
                0x0000_02ff_01e2_0000,
            ],
        );
        let (vu, result) = compare(&code, 0);
        result.unwrap();
        assert_eq!(vu.vf.i, 0x4000_0002);
        assert_eq!(vu.vf.read(1), 0x4000_0002u128 << 96);
        assert_eq!(vu.vf.read(2), vu.vf.read(0));
    }

    #[test]
    fn specialized_pairs_preserve_masks_and_read_before_write() {
        // Load a nonzero vector, then overwrite it while transferring
        // its old value to memory or the integer register file.
        for mask in 0..16u64 {
            let lanes = mask << 53;
            for pair in [
                0x0000_084b_03e0_0800, // MADDw + SQ
                0x0000_085c_8003_0bfc, // MULq + MTIR
                0x0001_08bd_03e0_0800, // MADDAy + SQ
                0x0001_09ff_81e2_0b3c, // CLIP + MOVE
            ] {
                let code = program(0, &[0x0000_02ff_81e1_033c, pair | lanes | END, NOP]);
                let (_, result) = compare(&code, 0);
                result.unwrap();
            }
        }
    }

    #[test]
    fn overlapping_entries_and_rewritten_end_bits() {
        let mut cache = Blocks::new(2048);
        let mut code = program(0, &[NOP, NOP, NOP | END, NOP, NOP | END, NOP]);
        cache.prepare(&code, 1);
        assert_eq!(cache.block(1).len(), 3);
        cache.prepare(&code, 0);
        assert_eq!(cache.block(0).len(), 4);
        cache.prepare(&code, 1);
        assert_eq!(cache.block(1).len(), 3);
        code[23] &= !0x40;
        cache.invalidate();
        cache.prepare(&code, 0);
        assert_eq!(cache.block(0).len(), 6);
        cache.prepare(&code, 1);
        assert_eq!(cache.block(1).len(), 5);
    }
}
