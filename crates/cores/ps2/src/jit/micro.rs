//! Worker-local VU1 microcode. Only complete blocks (including their delay
//! slot) enter native code. Unhandled pairs and split delays stay in Rust.
use super::{Arena, ENTER, emit::Emitter};
use crate::{
    vu0::Vu0,
    vu1::{Instruction, Lower, Vu1},
};
use std::mem::offset_of;

const PAIRS: usize = 2048;
const END: u32 = PAIRS as u32;
const MAX_BLOCKS: usize = 4096;

// The shared vector emitter reads clip weights at x16 + 128.
static WEIGHTS: [u128; 9] = {
    let mut values = [0; 9];
    values[0] = 0x00000001_00000002_00000004_00000008;
    values[8] = 0x00000000_00000010_00000004_00000001;
    values
};

// x0 Vu1, x1 VI, x2 data, x3 targets, w4 pairs left, w5 guest PC,
// x6 history pointer, x8 history, x13 VF, x16 constants. The shared
// NEON operations clobber w9..11 and v0..6. No host calls or stack.
const RETURN: [u32; 3] = [
    0xf90000c8, // str x8,[x6]
    0xaa0480a0, // orr x0,x5,x4,lsl #32
    0xd65f03c0,
];
const DISPATCH: [u32; 3] = [
    0xf8655871, // ldr x17,[x3,w5,uxtw #3]
    0xb4000051, // cbz x17,return
    0xd61f0220, // br x17
];

type Run = unsafe extern "C" fn(*mut Vu1, *const u128, *mut u8, *const usize, usize, usize) -> u64;

type Version = (Box<[u8]>, usize);

pub(crate) struct Engine {
    arena: Arena,
    targets: Vec<usize>,
    // MPG often restores the same short program. Compare the exact bytes
    // at this PC only when decoding, never in the native dispatch loop.
    versions: Vec<Vec<Version>>,
    count: usize,
    entry_size: usize,
    linked: bool,
    verify: bool,
}

impl Engine {
    pub(crate) fn configured() -> Option<Box<Self>> {
        let verify = std::env::var("REVIVE_PS2_VU1_JIT_VERIFY").as_deref() == Ok("1");
        Self::from_setting(std::env::var_os("REVIVE_PS2_VU1_JIT").as_deref(), verify)
    }

    fn from_setting(setting: Option<&std::ffi::OsStr>, verify: bool) -> Option<Box<Self>> {
        // Match the EE default and fallback. Explicit verification still
        // forces native execution with chaining disabled.
        if !verify && setting.is_some_and(|value| value != "1") {
            return None;
        }
        Self::new(verify)
    }

    fn new(verify: bool) -> Option<Box<Self>> {
        let mut arena = Arena::new()?;
        const {
            assert!(size_of::<Vu1>() < 4096);
        }
        let mut code = vec![
            0xaa0103f0, // mov x16,x1
            0x3dc0003e, // ldr q30,[x1]
            0x91000001 | (offset_of!(Vu1, vi) as u32) << 10,
            0x91000006 | (offset_of!(Vu1, mac_history) as u32) << 10,
            0x9100000d | (offset_of!(Vu1, vf) as u32) << 10,
            0xf94000c8, // ldr x8,[x6]
        ];
        // Initialize v27..29 and v31 exactly like the EE trampoline.
        code.extend_from_slice(&ENTER[1..6]);
        code.extend(DISPATCH);
        code.extend(RETURN);
        arena.append(&code)?;
        Some(Box::new(Self {
            entry_size: arena.used,
            arena,
            targets: vec![0; PAIRS],
            versions: vec![vec![]; PAIRS],
            count: 0,
            linked: false,
            verify,
        }))
    }

    pub(crate) fn invalidate(&mut self) {
        // A burst of MPG writes invalidates many times before the next run.
        if self.linked {
            self.targets.fill(0);
            self.linked = false;
        }
        // Recycle only at a decoder invalidation, when there are no live
        // targets or in-flight native blocks. Keep the entry trampoline.
        if self.count >= MAX_BLOCKS {
            self.arena.used = self.entry_size;
            self.count = 0;
            for versions in &mut self.versions {
                versions.clear();
            }
        }
    }

    pub(crate) fn install(&mut self, start: usize, bytes: &[u8], ops: &[Instruction]) {
        if !(2..=96).contains(&ops.len()) {
            return;
        }
        let versions = &mut self.versions[start];
        let address = if let Some((_, address)) = versions.iter().find(|(key, _)| &**key == bytes) {
            *address
        } else {
            // Bound both successful translations and negative entries.
            if self.count >= MAX_BLOCKS {
                return;
            }
            let mut emitter = Emitter::default();
            let address = if emitter.micro_block(start as u32, ops, self.verify) {
                let Some(offset) = self.arena.append(&emitter.code) else {
                    self.count = MAX_BLOCKS;
                    return;
                };
                self.arena.base.as_ptr() as usize + offset
            } else {
                0
            };
            versions.push((bytes.into(), address));
            self.count += 1;
            address
        };
        self.targets[start] = address;
        self.linked |= address != 0;
    }

    #[inline]
    pub(crate) fn run(
        &self,
        vu: &mut Vu1,
        data: &mut [u8],
        remaining: &mut usize,
        ops: &[Instruction],
    ) -> Result<Option<bool>, String> {
        let start = vu.pc as usize;
        if self.targets[start] == 0 {
            return Ok(None);
        }
        assert_eq!(data.len(), 16384);
        let check = self.verify.then(|| (vu.clone(), data.to_vec()));
        // SAFETY: entry is the fixed C trampoline. Every jump goes through
        // the worker's private table indexed by an 11-bit PC. All VI/VF
        // indices are masked, and data addresses are limited to 1024 vectors.
        // No code is emitted or invalidated until the call returns.
        let result = unsafe {
            let run: Run = std::mem::transmute(self.arena.base.as_ptr());
            run(
                vu,
                WEIGHTS.as_ptr(),
                data.as_mut_ptr(),
                self.targets.as_ptr(),
                *remaining,
                start,
            )
        };
        let left = (result >> 32) as usize;
        if left == *remaining {
            return Ok(None);
        }
        let done = result as u32 & END != 0;
        vu.pc = (result as u16) & 2047;
        if let Some((mut expected, mut buf)) = check {
            // Verification disables chaining, so the interpreter advances
            // exactly one block from the pre-call state.
            let mut next = (expected.pc + 1) & 2047;
            let end = ops[ops.len() - 2].hi & (1 << 30) != 0;
            for op in ops {
                let pc = expected.pc;
                expected.pc = next;
                next = (next + 1) & 2047;
                expected.mac_history = (expected.mac_history << 16) | u64::from(expected.vf.mac);
                expected.apply(op.kind, op.hi, op.lo, &mut buf, pc, 2047, &mut next)?;
            }
            if *vu != expected
                || data != buf.as_slice()
                || left + ops.len() != *remaining
                || done != end
            {
                return Err(format!(
                    "VU1 JIT mismatch at {start:#x}: PC {:#x}/{:#x}, VI {:?}/{:?}, VF {:?}, memory {:?}, history {:x}/{:x}",
                    vu.pc,
                    expected.pc,
                    vu.vi,
                    expected.vi,
                    (0..32).find(|&i| vu.vf.read(i) != expected.vf.read(i)),
                    data.iter().zip(&buf).position(|(a, b)| *a != *b),
                    vu.mac_history,
                    expected.mac_history
                ));
            }
        }
        *remaining = left;
        Ok(Some(done))
    }
}

const MAC: u32 = (offset_of!(Vu0, mac) as u32 / 2) << 10;
const CLIP: u32 = (offset_of!(Vu0, clip) as u32 / 4) << 10;
const I: u32 = (offset_of!(Vu0, i) as u32 / 4) << 10;

impl Emitter {
    fn micro_block(&mut self, start: u32, ops: &[Instruction], verify: bool) -> bool {
        let n = ops.len();
        if !ops[n - 2].terminates() || ops[n - 1].terminates() {
            return false;
        }
        let done = ops[n - 2].hi & (1 << 30) != 0;
        self.code
            .extend([0x7100009f | (n as u32) << 10, 0x54000082]); // cmp; b.hs body
        self.code.extend(RETURN);
        self.code.push(0x51000084 | (n as u32) << 10);
        // Retain the four samples visible at exit and at every FMAND.
        let mut history = 0xfu128 << (n.saturating_sub(4));
        for (i, op) in ops.iter().enumerate() {
            if op.kind == Lower::MacAnd {
                history |= 0xfu128 << i.saturating_sub(3);
            }
        }
        for (i, op) in ops.iter().enumerate() {
            if (history >> i) & 1 != 0 {
                self.code.extend([0x794001a9 | MAC, 0xaa084128]); // insert previous MAC
            }
            if !self.micro_pair(op, start + i as u32) {
                return false;
            }
        }
        if done {
            if matches!(
                ops[n - 2].kind,
                Lower::Branch | Lower::Link | Lower::Jump | Lower::Compare | Lower::CompareZero
            ) {
                self.code.push(0x321500a5); // orr w5,w5,#2048
            } else {
                self.constant(5, END | ((start + n as u32) & 2047));
            }
        } else if !verify {
            self.code.extend(DISPATCH);
        }
        self.code.extend(RETURN);
        true
    }

    fn micro_pair(&mut self, op: &Instruction, pc: u32) -> bool {
        use Lower::*;
        let (hi, lo, k) = (op.hi, op.lo, op.kind);
        let s = lo >> 11 & 31;
        let t = lo >> 16 & 31;
        let mask = lo >> 21 & 15;
        let nop = matches!(hi & 2047, 0x2ff | 0x3bf);
        // These lower operands are latched before the upper writes.
        match k {
            Move | Store | StoreAuto => self.code.push(0x3dc001a7 | s << 10),
            Mtir => self.code.push(0x794001ac | (s * 8 + (mask & 3) * 2) << 10),
            ClipAnd | ClipGet => self.code.push(0xb94001ac | CLIP),
            Divide if !nop => {
                // Keep the old dividend and divisor in caller-saved registers.
                // The paired upper may also read the previous value of Q.
                self.code.extend([
                    0xbd4001b0 | (s * 4 + (mask & 3)) << 10,
                    0xbd4001b1 | (t * 4 + (mask >> 2)) << 10,
                ]);
            }
            _ => {}
        }
        if !nop {
            let f = hi & 63;
            if f < 0x30 {
                self.vector_math(hi, f, false);
            } else if f >= 60 {
                let ext = Vu0::extended(hi);
                if Vu0::writes_acc(ext) {
                    self.vector_math(hi, ext, true);
                } else if matches!(ext, 0x10..=0x17 | 0x1d | 0x1f) {
                    self.extended_vector(hi, ext);
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }

        let is = s & 15;
        let it = t & 15;
        let imm = ((lo << 21) as i32 >> 21) as u32;
        let branch = pc.wrapping_add(1).wrapping_add(imm) & 2047;
        let fallthrough = (pc + 2) & 2047;
        match k {
            Idle => {}
            Immediate => {
                self.constant(9, lo);
                self.code.push(0xb90001a9 | I);
            }
            Mtir => self.put_vi(it, 12),
            ClipAnd => {
                self.constant(9, lo & 0xffffff);
                self.code.extend([0x6a0c013f, 0x1a9f07e9]); // tst; cset ne
                self.put_vi(1, 9);
            }
            ClipGet => {
                self.code.push(0x12002d89);
                self.put_vi(it, 9);
            }
            MacAnd => {
                self.get_vi(is, 9);
                self.code.extend([0xd370fd0a, 0x0a0a0129]);
                self.put_vi(it, 9);
            }
            Top | Itop => {
                let offset = if k == Top {
                    offset_of!(Vu1, top)
                } else {
                    offset_of!(Vu1, itop)
                };
                self.code.push(0x79400009 | (offset as u32 / 2) << 10);
                self.put_vi(it, 9);
            }
            Add | Sub | And | Or => {
                self.get_vi(is, 9);
                self.get_vi(it, 10);
                self.code.push(match k {
                    Add => 0x0b0a0129,
                    Sub => 0x4b0a0129,
                    And => 0x0a0a0129,
                    _ => 0x2a0a0129,
                });
                self.put_vi(lo >> 6 & 15, 9);
            }
            AddImm | SubImm | AddShort => {
                self.get_vi(is, 9);
                let n = if k == AddShort {
                    (lo << 21) as i32 >> 27
                } else {
                    let n = ((lo >> 10) & 0x7800 | lo & 2047) as i32;
                    if k == SubImm { -n } else { n }
                };
                self.micro_add(n);
                self.put_vi(it, 9);
            }
            Branch => self.constant(5, branch),
            Jump | Link => {
                if lo >> 25 == 0x21 {
                    self.constant(5, branch);
                } else {
                    self.get_vi(is, 9);
                    self.code.push(0x12002925);
                }
                if k == Link {
                    self.constant(9, fallthrough);
                    self.put_vi(it, 9);
                }
            }
            Compare | CompareZero => {
                let cond = if k == Compare {
                    self.get_vi(is, 9);
                    self.get_vi(it, 10);
                    self.code.push(0x6b0a013f);
                    lo >> 25 & 1
                } else {
                    self.code.extend([0x79c00029 | is << 10, 0x7100013f]); // ldrsh; cmp
                    [11, 12, 13, 10][(lo >> 25 & 3) as usize]
                };
                self.constant(5, branch);
                self.constant(14, fallthrough);
                self.code.push(0x1a8e00a5 | cond << 12);
            }
            Move => {
                self.code.push(0x4ea71ce0);
                self.put_vf(t, mask);
            }
            Load | Store | LoadAuto | StoreAuto => {
                let load = matches!(k, Load | LoadAuto);
                let base = if load { is } else { it };
                self.get_vi(base, 9);
                if matches!(k, LoadAuto | StoreAuto) {
                    if lo & 2 != 0 {
                        self.micro_add(-1);
                        self.put_vi(base, 9);
                    } else {
                        self.code.push(0x1100052a);
                        self.put_vi(base, 10);
                    }
                } else {
                    self.micro_add(imm as i32);
                }
                self.micro_address();
                if load {
                    self.code.push(0x3dc00180);
                    self.put_vf(t, mask);
                } else if mask == 15 {
                    self.code.push(0x3d800187);
                } else {
                    self.constant(9, mask);
                    self.code.extend([
                        0x4ea71ce0, 0x4e040d26, 0x4ebe8cc6, 0x3dc00182, 0x6ee61c40, 0x3d800180,
                    ]);
                }
            }
            Read | ReadIndirect | Write | WriteIndirect => {
                self.get_vi(is, 9);
                if matches!(k, Read | Write) {
                    self.micro_add(imm as i32);
                }
                self.micro_address();
                if matches!(k, Read | ReadIndirect) {
                    if mask != 0 {
                        self.code
                            .push(0x79400189 | (3 - mask.trailing_zeros()) << 11);
                        self.put_vi(it, 9);
                    }
                } else {
                    self.get_vi(it, 10);
                    for lane in 0..4 {
                        if mask & (8 >> lane) != 0 {
                            self.code.push(0xb900018a | lane << 10);
                        }
                    }
                }
            }
            Divide if !nop => {
                self.code.extend([0x1e204200, 0x1e204221]); // fmov s0,s16; fmov s1,s17
                self.vector_quotient(Vu0::extended(lo));
            }
            Divide => self.extended_vector(lo, Vu0::extended(lo)),
            Mfir => {
                self.code.extend([0x79c00029 | is << 10, 0x4e040d20]);
                self.put_vf(t, mask);
            }
            Vector if lo & 2047 == 0x33d => self.extended_vector(lo, 0x31),
            _ => return false,
        }
        true
    }

    fn micro_address(&mut self) {
        // Wrap at 1024 vectors before adding the data base.
        self.code.extend([0x12002529, 0x8b09104c]);
    }
    fn micro_add(&mut self, n: i32) {
        match n {
            0 => {}
            1..=4095 => self.code.push(0x11000129 | (n as u32) << 10),
            -4095..=-1 => self.code.push(0x51000129 | n.unsigned_abs() << 10),
            _ => {
                self.constant(10, n as u32);
                self.code.push(0x0b0a0129);
            }
        }
    }
    fn get_vi(&mut self, index: u32, r: u32) {
        self.code.push(0x79400020 | index << 10 | r);
    }
    fn put_vi(&mut self, index: u32, r: u32) {
        if index != 0 {
            self.code.push(0x79000020 | index << 10 | r);
        }
    }
    fn put_vf(&mut self, index: u32, mask: u32) {
        if index != 0 {
            self.mask_lanes(mask, index << 10);
            self.code.push(0x3d8001a0 | index << 10);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vu1::Blocks;

    const NOP: u64 = 0x0000_02ff_8000_033c;
    const E: u64 = 1 << 62;
    const INC: u64 = 0x0000_02ff_1001_0801;

    #[test]
    fn vu1_jit_defaults_on_and_keeps_verification_independent() {
        for setting in [None, Some("1".as_ref())] {
            assert!(!Engine::from_setting(setting, false).unwrap().verify);
        }
        for value in ["0", "", "invalid"] {
            assert!(Engine::from_setting(Some(value.as_ref()), false).is_none());
        }
        assert!(
            Engine::from_setting(Some("0".as_ref()), true)
                .unwrap()
                .verify
        );
    }

    fn program(ops: &[u64]) -> Vec<u8> {
        let mut code = NOP.to_le_bytes().repeat(PAIRS);
        for (word, op) in code.as_chunks_mut::<8>().0.iter_mut().zip(ops) {
            word.copy_from_slice(&op.to_le_bytes());
        }
        code
    }

    fn blocks(verify: bool) -> Blocks {
        let mut blocks = Blocks::new(PAIRS);
        blocks.native = Some(Engine::new(verify).expect("ARM64 JIT unavailable"));
        blocks
    }

    #[test]
    fn linked_branch_budget_rewrite_and_reuse() {
        let mut cache = blocks(false);
        let mut vu = Vu1::default();
        let mut data = vec![0; 16384];
        // Branch to 3 with an IADDIU delay. Replacing only the target must
        // invalidate incoming jumps even if the first block is unchanged.
        for increment in [1, 2, 1] {
            let code = program(&[
                0x0000_02ff_4000_0002,
                INC,
                NOP,
                E | (INC - 1 + increment),
                NOP,
            ]);
            cache.invalidate();
            cache.prepare(&code, 0);
            cache.prepare(&code, 3);
            let engine = cache.native.as_ref().unwrap();
            vu.pc = 0;
            vu.vi[1] = 0;
            let mut left = 3;
            assert_eq!(
                engine.run(&mut vu, &mut data, &mut left, cache.block(0)),
                Ok(Some(false))
            );
            assert_eq!((vu.pc, vu.vi[1], left), (3, 1, 1));
            vu.pc = 0;
            left = 4;
            assert_eq!(
                engine.run(&mut vu, &mut data, &mut left, cache.block(0)),
                Ok(Some(true))
            );
            assert_eq!((vu.pc, vu.vi[1], left), (5, 2 + increment as u16, 0));
        }
        assert_eq!(cache.native.as_ref().unwrap().count, 3);
    }

    #[test]
    fn verify_pair_sources_masks_and_delayed_flags() {
        let mut cache = blocks(true);
        let mut vu = Vu1::default();
        let mut data = vec![0x55; 16384];
        for mask in 0..16u64 {
            vu.vf.write(1, 0x40000000_40400000_80000000_3f800000);
            vu.vf.write(2, 0x7f800000_00000001_80000000_40800000);
            vu.vf.q = 0x40400000;
            vu.vi[4] = 0xffff;
            let lanes = mask << 53;
            let code = program(&[
                lanes | 0x0000_085c_8002_0bbc, // MULq and DIV read the old VF and Q
                lanes | 0x0001_09ff_2400_003f, // CLIP and FCAND read previous flags
                lanes | 0x0000_084b_0204_0800 | (mask << 21), // MADDw + masked SQ
                0x0000_02ff_01e2_2000,         // load from wrapped vi4
                0x0000_02ff_3402_2000,         // FMAND
                0x0000_02ff_4000_0001,
                NOP,
                0x0000_02ff_3403_2000 | E,
                INC,
            ]);
            cache.invalidate();
            vu.execute::<true>(&code, &mut data, Some(0), &mut cache)
                .unwrap();
            let engine = cache.native.as_ref().unwrap();
            assert_ne!(engine.targets[0], 0);
            assert_ne!(engine.targets[7], 0);
        }
    }

    #[test]
    fn fallback_for_nested_delay_and_unsupported_lower() {
        let mut cache = blocks(false);
        let branch = 0x0000_02ff_4000_0002;
        let invalid = 0x0000_02ff_8000_07ff;
        let code = program(&[branch, branch, invalid, INC, INC | E, INC]);
        let mut vu = Vu1::default();
        let mut data = vec![];
        vu.execute::<true>(&code, &mut data, Some(0), &mut cache)
            .unwrap();
        assert_eq!((vu.pc, vu.vi[1]), (6, 3));
        assert_eq!(cache.native.as_ref().unwrap().targets[0], 0);
        cache.invalidate();
        let code = program(&[INC, invalid | E, NOP]);
        let err = vu
            .execute::<true>(&code, &mut data, Some(0), &mut cache)
            .unwrap_err();
        assert!(err.contains("VU lower at 0x001"));
        assert_eq!((vu.pc, vu.vi[1]), (2, 4));
        assert_eq!(cache.native.as_ref().unwrap().targets[0], 0);
    }
}
