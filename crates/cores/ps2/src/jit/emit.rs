//! x0 GPR file, x1..8 cached GPRs, x9..11 and x13/17 scratch,
//! x12 RAM, w14 latched PC, w15 budget, x16 Context. Never touch x18.
//! Only the shared entry trampoline uses the platform C calling convention.
mod cop2;
mod fpu;

#[derive(Default)]
pub(super) struct Block {
    pub code: Vec<u32>,
    pub len: u32,
    pub links: Vec<(usize, u32)>,
}

#[derive(Default)]
pub(super) struct Emitter {
    pub(super) code: Vec<u32>,
    links: Vec<(usize, u32)>,
    // Keep side exits out of the fall-through path. Each fixup pairs a
    // branch in code with its destination word in exits.
    exits: Vec<u32>,
    exit_fixups: Vec<(usize, usize)>,
    host: [u32; 32],
    used: u32,
    dirty: u32,
    verify: bool,
    undo_link: u32,
    stores: u32,
    pc: u32,
    n: u32,
}

const RET: [u32; 2] = [0xaa0f81c0, 0xd65f03c0];

impl Emitter {
    fn flush(&mut self) {
        let mut bits = self.dirty;
        while bits != 0 {
            let g = bits.trailing_zeros();
            bits &= bits - 1;
            self.code.push(0xf9000000 | g << 11 | self.host[g as usize]);
        }
    }
    fn spill(&mut self) {
        self.flush();
        self.dirty = 0;
        self.host = [0; 32];
        self.used = 0;
    }
    fn room(&mut self, need: u32) {
        if self.used + need > 8 {
            self.spill();
        }
    }
    fn patch(&mut self, index: usize) {
        self.patch_to(index, self.code.len());
    }
    fn patch_to(&mut self, index: usize, target: usize) {
        let delta = target - index;
        assert!(delta < 8192);
        self.code[index] |= (delta as u32) << 5;
    }
    fn exit_if(&mut self, op: u32, target: usize) {
        self.exit_fixups.push((self.code.len(), target));
        self.code.push(op);
    }
    fn jump_if(&mut self, op: u32) -> usize {
        let i = self.code.len();
        self.code.push(op);
        i
    }
    fn finish(&mut self, n: u32) {
        self.flush();
        self.code.push(0x510001ef | n << 10); // sub w15,w15,#n
    }
    fn edge(&mut self, dest: u32) {
        // Never link across the user/kernel boundary. A kernel branch to
        // itself must return to the scheduler for idle-loop detection.
        let kernel = self.pc >= 0x8000_0000;
        let same_region = kernel == (dest >= 0x8000_0000);
        let branch_pc = self.pc.wrapping_add(self.n * 4).wrapping_sub(8);
        if !self.verify && same_region && !(kernel && dest == branch_pc) {
            self.links.push((self.code.len(), dest));
        }
        self.code.extend(RET);
    }
    fn indirect(&mut self) {
        if !self.verify && self.pc < 0x80000000 {
            // Hash as in slot(). Check the full tag and the pointer (PC 0
            // is valid). An unaligned target cannot match an installed PC.
            // Only user-to-user indirect links are allowed.
            self.code.push(0x37f8018e); // tbnz w14,#31,return
            self.code.extend([
                0x53027dca, // lsr w10,w14,#2
                0x4a4e414a, // eor w10,w10,w14,lsr #16
                0x53003d4a, // uxth w10,w10
                0xf9400a11, // ldr x17,[x16,#16]
                0x8b0a1231, // add x17,x17,x10,lsl #4
                0xb940022a, // ldr w10,[x17]
                0x6b0e015f, // cmp w10,w14
                0x54000081, // b.ne return
                0xf9400631, // ldr x17,[x17,#8]
                0xb4000051, // cbz x17,return
                0xd61f0220, // br x17
            ]);
        }
        self.code.extend(RET);
    }
    // Guards precede all effects of this instruction. A delay slot guard
    // exits at the branch, which must be replayable including the link.
    fn bail(&mut self) -> usize {
        // Capture the current register allocation before emitting any
        // more guest instructions. Reuse one exit buffer for the block.
        std::mem::swap(&mut self.code, &mut self.exits);
        let start = self.code.len();
        self.finish(self.n);
        if self.undo_link != 0 {
            self.code.push(0xfd000004 | self.undo_link << 11);
        }
        self.constant(14, self.pc.wrapping_add(4 * self.n));
        self.code.extend(RET);
        std::mem::swap(&mut self.code, &mut self.exits);
        start
    }
    fn reg(&mut self, guest: u32, write: bool) -> u32 {
        if guest == 0 {
            return 31;
        }
        let h = &mut self.host[guest as usize];
        if *h == 0 {
            self.used += 1;
            assert!(self.used <= 8, "exhausted caller-saved GPRs");
            *h = self.used;
            if !write {
                self.code.push(0xf9400000 | guest << 11 | *h);
            } // LDR Xh,[X0,#16*g]
        }
        if write {
            self.dirty |= 1 << guest;
        }
        *h
    }
    pub(super) fn constant(&mut self, rd: u32, imm: u32) {
        self.code.push(0x52800000 | (imm & 65535) << 5 | rd);
        if imm >> 16 != 0 {
            self.code.push(0x72a00000 | (imm >> 16) << 5 | rd);
        }
    }
    fn sx(&mut self, r: u32) {
        self.code.push(0x93407c00 | r << 5 | r);
    }
    fn effective(&mut self, rs: u32, imm: i16) {
        if rs == 0 {
            self.constant(9, imm as u32);
            return;
        }
        let r = self.reg(rs, false);
        if imm.unsigned_abs() < 4096 {
            let op = if imm < 0 { 0x51000000 } else { 0x11000000 };
            self.code
                .push(op | u32::from(imm.unsigned_abs()) << 10 | r << 5 | 9);
        } else {
            self.constant(9, imm as u32);
            self.code.push(0x0b090009 | r << 5);
        }
    }
    fn address(&mut self, width: u32, store: bool, partial: bool) {
        // Lookup by the full virtual page number. Only validated RAM and
        // scratchpad pages enter the table. A miss exits before dereference.
        self.code.extend([0xf9400211, 0x530c7d2a, 0xb86a5a2b]);
        // Only a page miss records the address. All guards resume at
        // the same guest instruction, with the same register state.
        self.exit_if(0x37f8000b, self.exits.len()); // tbnz w11,#31,miss
        self.exits.extend([0x12144d29, 0xb9003e09]);
        let slow = self.bail();
        if store {
            self.exit_if(0x3700000b, slow); // bit 0: clean page
            self.code.extend([0x530c7d6a, 0xf9400611, 0x386a4a2a]);
            self.exit_if(0x3500000a, slow); // cbnz w10,slow
        }
        if width == 16 || partial {
            // Preserve w9 for the byte index on partial transfers.
            self.code.push(
                0x1200000a
                    | ((32 - width.trailing_zeros()) << 16)
                    | ((31 - width.trailing_zeros()) << 10)
                    | 9 << 5,
            );
            self.code.push(0x33002d4b); // bfxil w11,w10,#0,#12
        } else {
            if width > 1 {
                self.code
                    .push(0x7200013f | (width.trailing_zeros() - 1) << 10);
                self.exit_if(0x54000001, slow); // b.ne
            }
            self.code.push(0x33002d2b);
        }
        // Preserve w11 as the tagged offset for the verification journal.
        self.code.push(0x8b2b4191); // add x17,x12,w11,uxtw
        let ram = self.jump_if(0x36c8000b); // tbz w11,#25,ram
        self.code.extend([
            0xf9404a11, // ldr x17,[x16,#144] (scratchpad)
            0x1200356a, // and w10,w11,#0x3fff
            0x8b2a4231, // add x17,x17,w10,uxtw
        ]);
        self.patch(ram);
        if store && self.verify {
            // Save the aligned 16-byte span before each store for replay.
            self.code.extend([
                0x12000d6a, // and w10,w11,#15
                0xcb0a022a, // sub x10,x17,x10
                0x3dc00141,
                0xf940220a,
                0x3d800541 | self.stores << 11,
                0xb900014b | self.stores << 13,
            ]);
            self.stores += 1;
        }
    }

    fn transfer(&mut self, op: u32) -> bool {
        let k = op >> 26;
        let partial = matches!(k, 0x1a | 0x1b | 0x22 | 0x26 | 0x2a | 0x2c | 0x2d | 0x2e);
        let (ins, width, store): (u32, u32, bool) = match k {
            0x1a | 0x1b => (0, 8, false),
            0x22 | 0x26 => (0, 4, false),
            0x2c | 0x2d => (0, 8, true),
            0x2a | 0x2e => (0, 4, true),
            0x1e => (0x3dc00000, 16, false),
            0x1f => (0x3d800000, 16, true),
            0x20 => (0x39800000, 1, false),
            0x21 => (0x79800000, 2, false),
            0x23 => (0xb9800000, 4, false),
            0x24 => (0x39400000, 1, false),
            0x25 => (0x79400000, 2, false),
            0x27 => (0xb9400000, 4, false),
            0x37 => (0xf9400000, 8, false),
            0x28 => (0x39000000, 1, true),
            0x29 => (0x79000000, 2, true),
            0x2b => (0xb9000000, 4, true),
            0x3f => (0xf9000000, 8, true),
            _ => return false,
        };
        let rt = op >> 16 & 31;
        self.effective(op >> 21 & 31, op as i16);
        self.address(width, store, partial);
        if partial {
            let left = matches!(k, 0x1a | 0x22 | 0x2a | 0x2c);
            self.merge(rt, width, left, store);
        } else if width == 16 {
            if store {
                if self.dirty & (1 << rt) != 0 {
                    self.code
                        .push(0xf9000000 | rt << 11 | self.host[rt as usize]);
                }
                self.code.extend([0x3dc00000 | rt << 10, ins | 17 << 5]);
            } else if rt != 0 {
                self.code.extend([ins | 17 << 5, 0x3d800000 | rt << 10]);
                self.host[rt as usize] = 0;
                self.dirty &= !(1 << rt);
            }
        } else {
            let data = self.reg(rt, !store);
            self.code.push(ins | 17 << 5 | data);
        }
        true
    }

    fn merge(&mut self, rt: u32, width: u32, left: bool, store: bool) {
        // Variable shifts mask their count, so ~addr selects the mirrored
        // byte index for left accesses. Stores reverse the shift direction.
        let data = self.reg(rt, false);
        let wide = if width == 8 { 1 << 31 } else { 0 };
        let load = if width == 8 { 0xf940022b } else { 0xb940022b };
        self.code.push(load);
        if left {
            self.code.push(0x2a2903e9);
        }
        self.code.push(0x531d7129);
        let shift = wide
            | if left != store {
                0x1ac92000
            } else {
                0x1ac92400
            };
        let (src, old) = if store { (data, 11) } else { (11, data) };
        self.code.extend([
            wide | 0x1280000a,
            shift | 10 << 5 | 10,
            wide | 0x0a2a000a | old << 5,
            shift | src << 5 | 11,
            wide | 0x2a0a016a,
        ]);
        if store {
            self.code
                .push(if width == 8 { 0xf900022a } else { 0xb900022a });
        } else {
            let dst = self.reg(rt, true);
            self.code
                .push(if width == 8 { 0xaa0a03e0 } else { 0x93407d40 } | dst);
        }
    }

    fn accumulator(&mut self, op: u32, second: bool, add: bool) {
        let func = op & 63;
        let rs = op >> 21 & 31;
        let rt = op >> 16 & 31;
        let rd = op >> 11 & 31;
        let hi = if second { 5 } else { 3 }; // offset in Context, in doublewords
        let lo = hi + 1;
        if matches!(func, 0x10..=0x13) {
            let index = hi + (func >> 1 & 1);
            if func & 1 == 0 {
                let dst = self.reg(rd, true);
                self.code.push(0xf9400200 | index << 10 | dst);
            } else {
                let src = self.reg(rs, false);
                self.code.push(0xf9000200 | index << 10 | src);
            }
            return;
        }
        let a = self.reg(rs, false);
        let b = self.reg(rt, false);
        if func & 2 == 0 {
            // Signed or unsigned 32x32. Reconstruct an MADD accumulator
            // from the low words only, then sign extend each half again.
            self.code
                .push(0x9b207c09 | (func & 1) << 23 | b << 16 | a << 5);
            if add {
                self.code.extend([
                    0xb940020a | lo << 11,
                    0xb940020b | hi << 11,
                    0x8b0a0129,
                    0x8b0b8129,
                ]);
            }
            self.code.push(0x9360fd2a);
            self.sx(9);
            if rd != 0 {
                let dst = self.reg(rd, true);
                self.code.push(0xaa0903e0 | dst);
            }
        } else {
            self.divide(a, b, func & 1 == 0);
        }
        self.code
            .extend([0xf9000209 | lo << 10, 0xf900020a | hi << 10]);
    }

    fn divide(&mut self, a: u32, b: u32, signed: bool) {
        // SDIV wraps MIN/-1. For zero divisors the architectural quotient
        // depends on the sign of the dividend, and the remainder is a.
        self.code
            .push((if signed { 0x1ac00c09 } else { 0x1ac00809 }) | b << 16 | a << 5);
        self.code.push(0x1b00812a | b << 16 | a << 10); // msub w10,w9,b,a
        if signed {
            self.code
                .extend([0x131f7c0b | a << 5, 0x3200016b, 0x4b0b03eb]);
        } else {
            self.code.push(0x1280000b);
        }
        self.code.extend([0x6b1f001f | b << 5, 0x1a8b1129]);
        self.sx(9);
        self.sx(10);
    }

    fn packed(&mut self, op: u32) -> bool {
        let rs = op >> 21 & 31;
        let rt = op >> 16 & 31;
        let rd = op >> 11 & 31;
        let sub = op >> 6 & 31;
        let f = op & 63;
        if matches!(f, 0x10..=0x13 | 0x18..=0x1b | 0 | 1 | 0x20 | 0x21) {
            self.accumulator(op, f >= 0x10, f & 0x1e == 0);
            return true;
        }
        self.spill();
        let start = self.code.len();
        self.code
            .extend([0x3dc00000 | rs << 10, 0x3dc00001 | rt << 10]);
        let lane = (2u32.saturating_sub((sub & 15) / 4)) << 22;
        match (f, sub) {
            (0x09, 18) => self.code.push(0x4e211c00), // PAND
            (0x09, 19) => self.code.push(0x6e211c00), // PXOR
            (0x29, 18) => self.code.push(0x4ea11c00), // POR
            (0x29, 19) => self.code.extend([0x4ea11c00, 0x6e205800]),
            (0x09, 14) => self.code.push(0x4ec03820), // PCPYLD
            (0x29, 14) => self.code.push(0x4ec17800), // PCPYUD
            (0x29, 27) => self.code.extend([0x4e020420, 0x4e120421, 0x4ec13800]),
            (0x09, 30) if rs == 0 => self.code.extend([0x6e014020, 0x6e0c2420, 0x6e1c6420]),
            (0x09, 31) => self
                .code
                .extend([0x6e042420, 0x6e0c4420, 0x6e140420, 0x6e1c6420]),
            (8, 18 | 22 | 26) => self.code.push(0x4e003820 | lane), // PEXTL
            (0x28, 18 | 22 | 26) => self.code.push(0x4e007820 | lane), // PEXTU
            (8, 19 | 23 | 27) => self.code.push(0x4e001820 | lane), // PPAC
            (8, 0 | 1 | 4 | 5 | 8 | 9) => self.code.push(0x4e218400 | lane | (sub & 1) << 29),
            (0x28, 16 | 20 | 24) => self.code.push(0x6e210c00 | lane),
            (0x34 | 0x36 | 0x37 | 0x3c | 0x3e | 0x3f, _) => {
                let width = if f & 8 == 0 { 16 } else { 32 };
                let shift = sub & (width - 1);
                self.code.push(if f & 3 == 0 || shift == 0 {
                    0x4f005420 | (width + shift) << 16
                } else {
                    (if f & 1 == 0 { 0x6f000420 } else { 0x4f000420 }) | (2 * width - shift) << 16
                });
            }
            (4, _) => {
                if rd != 0 {
                    self.code.extend([0x0ea04800, 0xfd000000 | rd << 11]);
                }
                return true;
            }
            (0x09, 8 | 9) if rs == 0 && rt == 0 => {
                if rd != 0 {
                    let idx = 3 + (sub & 1);
                    self.code.extend([
                        0xf9400209 | idx << 10,
                        0xf940020a | (idx + 2) << 10,
                        0xf9000009 | rd << 11,
                        0xf900040a | rd << 11,
                    ]);
                }
                return true;
            }
            (0x30, 0) => {
                if rd != 0 {
                    for (i, idx) in [4, 3, 6, 5].into_iter().enumerate() {
                        self.code.extend([
                            0xb9400209 | idx << 11,
                            0xb9000009 | rd << 12 | (i as u32) << 10,
                        ]);
                    }
                }
                return true;
            }
            (0x09 | 0x29, 13) if rd == 0 => {
                for i in 0..2 {
                    self.code.extend([
                        0xb9400001 | rs << 12 | i << 11,
                        0xb9400002 | rt << 12 | i << 11,
                    ]);
                    self.divide(1, 2, f == 9);
                    self.code
                        .extend([0xf9001209 | i << 11, 0xf9000e0a + (i << 11)]);
                }
                return true;
            }
            (0x28, 27) => {
                // QFSRV concatenates RT and RS and extracts a byte window.
                // TBL indexes v0:v1 using offsets 0..15 plus SA.
                self.code.extend([
                    0x3dc00000 | rt << 10,
                    0x3dc00001 | rs << 10,
                    0xb9403a09,
                    0x12000d29,
                    0x4e010d22,
                ]);
                for (r, lo) in [(9, 0u32), (10, 8)] {
                    self.code.push(0xd2800000 | (lo * 0x101 + 0x100) << 5 | r);
                    for i in 1..4 {
                        self.code
                            .push(0xf2800000 | i << 21 | ((lo + i * 2) * 0x101 + 0x100) << 5 | r);
                    }
                }
                self.code
                    .extend([0x9e670123, 0x4e181d43, 0x4e238442, 0x4e022000]);
            }
            _ => {
                self.code.truncate(start);
                return false;
            }
        }
        if rd != 0 {
            self.code.push(0x3d800000 | rd << 10);
        }
        true
    }
    fn alu(&mut self, op: u32) -> bool {
        let k = op >> 26;
        let rs = op >> 21 & 31;
        let rt = op >> 16 & 31;
        let rd = op >> 11 & 31;
        let imm = op & 65535;
        let dest = if k == 0 { rd } else { rt };
        let (base, word) = match k {
            17 => return self.cop1(op),
            18 => return self.cop2(op),
            0x36 | 0x3e => return self.vector_ram(op),
            0x31 | 0x39 => return self.float_ram(op),
            0 => match op & 63 {
                0 | 2 | 3 => {
                    if rd == 0 {
                        return true;
                    }
                    let sh = op >> 6 & 31;
                    let src = self.reg(rt, false);
                    let dst = self.reg(rd, true);
                    let shift = match op & 63 {
                        0 => 0x53000000 | ((32 - sh) & 31) << 16 | (31 - sh) << 10,
                        2 => 0x53007c00 | sh << 16,
                        _ => 0x13007c00 | sh << 16,
                    };
                    self.code.push(shift | src << 5 | dst);
                    self.code.push(0x93407c00 | dst << 5 | dst);
                    return true;
                }
                4 | 6 | 7 | 0x14 | 0x16 | 0x17 => {
                    let a = self.reg(rs, false);
                    let b = self.reg(rt, false);
                    let dst = self.reg(rd, true);
                    let wide = op & 16 != 0;
                    let base = match op & 3 {
                        0 => 0x1ac02000,
                        2 => 0x1ac02400,
                        _ => 0x1ac02800,
                    };
                    self.code
                        .push(base | u32::from(wide) << 31 | a << 16 | b << 5 | dst);
                    if !wide {
                        self.sx(dst);
                    }
                    return true;
                }
                0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => {
                    let sh = (op >> 6 & 31) + ((op & 4) << 3);
                    let b = self.reg(rt, false);
                    let dst = self.reg(rd, true);
                    let base = match op & 3 {
                        0 => 0xd3400000 | ((64 - sh) & 63) << 16 | (63 - sh) << 10,
                        2 => 0xd340fc00 | sh << 16,
                        _ => 0x9340fc00 | sh << 16,
                    };
                    self.code.push(base | b << 5 | dst);
                    return true;
                }
                0x0a | 0x0b => {
                    let a = self.reg(rs, false);
                    let b = self.reg(rt, false);
                    self.reg(rd, false);
                    let dst = self.reg(rd, true);
                    self.code.extend([
                        0xeb1f001f | b << 5,
                        0x9a800000 | dst << 16 | (op & 1) << 12 | a << 5 | dst,
                    ]);
                    return true;
                }
                0x0f => return true,
                0x10..=0x13 | 0x18..=0x1b => {
                    self.accumulator(op, false, false);
                    return true;
                }
                0x27 => {
                    let a = self.reg(rs, false);
                    let b = self.reg(rt, false);
                    let dst = self.reg(rd, true);
                    self.code.extend([
                        0xaa000000 | b << 16 | a << 5 | dst,
                        0xaa2003e0 | dst << 16 | dst,
                    ]);
                    return true;
                }
                0x28 | 0x29 => {
                    if op & 1 == 0 {
                        let dst = self.reg(rd, true);
                        self.code.push(0xb9403a00 | dst);
                    } else {
                        let src = self.reg(rs, false);
                        self.code.push(0xb9003a00 | src);
                    }
                    return true;
                }
                0x2a | 0x2b => {
                    let a = self.reg(rs, false);
                    let b = self.reg(rt, false);
                    let dst = self.reg(rd, true);
                    self.code.push(0xeb00001f | b << 16 | a << 5);
                    self.code
                        .push(0x9a9f07e0 | (if op & 1 == 0 { 10 } else { 2 }) << 12 | dst);
                    return true;
                }
                0x20 => (0x2b000000, true),
                0x22 => (0x6b000000, true),
                0x2c => (0xab000000, false),
                0x2e => (0xeb000000, false),
                0x21 => (0x0b000000, true),
                0x23 => (0x4b000000, true),
                0x24 => (0x8a000000, false),
                0x25 => (0xaa000000, false),
                0x26 => (0xca000000, false),
                0x2d => (0x8b000000, false),
                0x2f => (0xcb000000, false),
                _ => return false,
            },
            0x2f | 0x33 => return true, // CACHE / PREF in the coherent interpreter
            0x1a | 0x1b | 0x1e..=0x2e | 0x37 | 0x3f => return self.transfer(op),
            0x1c => return self.packed(op),
            1 if matches!(rt, 0x18 | 0x19) => {
                let src = self.reg(rs, false);
                self.constant(9, imm);
                self.code.push(0x4a090009 | src << 5);
                if rt == 0x18 {
                    self.code.push(0x12000d29);
                } else {
                    self.code.extend([0x12000929, 0x531f7929]);
                }
                self.code.push(0xb9003a09);
                return true;
            }
            8 => (0x2b000000, true),
            10 | 11 => {
                if rt != 0 {
                    let src = self.reg(rs, false);
                    let dst = self.reg(rt, true);
                    self.constant(13, op as i16 as u32);
                    self.code.push(0x93407dad); // SXTW X13,W13
                    self.code.push(0xeb0d001f | src << 5); // CMP Xsrc,X13
                    let inverse = if k == 10 { 10 } else { 2 }; // GE or HS
                    self.code.push(0x9a9f07e0 | inverse << 12 | dst); // CSET Xdst,LT/LO
                }
                return true;
            }
            9 => (0x0b000000, true),
            12 => (0x8a000000, false),
            13 => (0xaa000000, false),
            14 => (0xca000000, false),
            15 if rs == 0 => {
                if rt != 0 {
                    let dst = self.reg(rt, true);
                    self.code.push(0x52a00000 | imm << 5 | dst);
                    self.code.push(0x93407c00 | dst << 5 | dst);
                }
                return true;
            }
            _ => return false,
        };
        let checked = matches!(base, 0x2b000000 | 0x6b000000 | 0xab000000 | 0xeb000000);
        if dest == 0 && !checked {
            return true;
        }
        let a = self.reg(rs, false);
        let b = if k == 0 {
            self.reg(rt, false)
        } else {
            self.constant(
                13,
                if matches!(k, 8 | 9) {
                    op as i16 as u32
                } else {
                    imm
                },
            );
            13
        };
        if checked {
            self.code.push(base | b << 16 | a << 5 | 9);
            let overflow = self.bail();
            self.exit_if(0x54000006, overflow); // b.vs
            let dst = self.reg(dest, true);
            self.code
                .push((if word { 0x93407d20 } else { 0xaa0903e0 }) | dst);
            return true;
        }
        let dst = self.reg(dest, true);
        self.code.push(base | b << 16 | a << 5 | dst);
        if word {
            self.code.push(0x93407c00 | dst << 5 | dst);
        }
        true
    }
}

impl Emitter {
    fn branch(&mut self, op: u32, delay: u32) -> bool {
        let k = op >> 26;
        let rt = op >> 16 & 31;
        let after = self.pc.wrapping_add(4 * (self.n + 1));
        let fall = after.wrapping_add(4);
        let likely = k >= 20 || matches!(k, 1 | 17 | 18) && rt & 2 != 0;
        let link = match k {
            0 if op & 1 != 0 => op >> 11 & 31,
            1 if rt & 16 != 0 => 31,
            3 => 31,
            _ => 0,
        };
        // Snapshot the target before executing the slot (including JALR
        // with rd == rs). A likely branch skips the slot on fallthrough.
        let mut conditional = false;
        let dest = match k {
            0 => {
                let r = self.reg(op >> 21 & 31, false);
                self.code.push(0x2a0003ee | r << 16);
                0
            }
            2 | 3 => {
                let target = (after & 0xf0000000) | ((op & 0x03ff_ffff) << 2);
                self.constant(14, target);
                target
            }
            _ => {
                conditional = true;
                let cond = if k == 18 {
                    // Like Machine::vpu_stat, VU programs finish synchronously.
                    self.code.push(0x6b1f03ff); // cmp wzr,wzr
                    rt & 1
                } else if k == 17 {
                    self.code.extend([0xb9405209, 0x7209013f]); // tst FCR31,#1<<23
                    rt & 1
                } else {
                    let a = self.reg(op >> 21 & 31, false);
                    let b = if k != 1 && k & 3 <= 1 {
                        self.reg(rt, false)
                    } else {
                        31
                    };
                    let cond = if k == 1 {
                        if rt & 1 == 0 { 11 } else { 10 }
                    } else {
                        [0, 1, 13, 12][(k & 3) as usize]
                    };
                    self.code.push(0xeb00001f | b << 16 | a << 5);
                    cond
                };
                let target = after.wrapping_add_signed(op as i16 as i32 * 4);
                self.constant(14, target);
                if !likely {
                    self.constant(13, fall);
                    self.code.push(0x1a8d01ce | cond << 12);
                }
                if link != 0 {
                    self.link(link, fall);
                }
                if likely {
                    let take = self.jump_if(0x54000000 | cond);
                    self.constant(14, fall);
                    self.finish(self.n + 1);
                    self.edge(fall);
                    self.patch(take);
                }
                target
            }
        };
        if !conditional && link != 0 {
            self.link(link, fall);
        }
        self.room(3);
        if !self.alu(delay) {
            return false;
        }
        self.n += 2;
        self.finish(self.n);
        if k == 0 {
            self.indirect();
        } else {
            if conditional && !likely && dest != fall {
                self.constant(13, fall);
                self.code.push(0x6b0d01df);
                let taken = self.jump_if(0x54000001);
                self.edge(fall);
                self.patch(taken);
            }
            self.edge(dest);
        }
        true
    }

    fn link(&mut self, r: u32, fall: u32) {
        // A guard in the slot must roll the link register back before
        // the interpreter retries the branch. v4 is reserved for this.
        let src = self.reg(r, false);
        self.code.push(0x9e670004 | src << 5);
        self.undo_link = r;
        let dst = self.reg(r, true);
        self.constant(dst, fall);
        self.sx(dst);
    }
}

pub(super) fn compile(pc: u32, bytes: &[u8], verify: bool) -> Option<Block> {
    assert!(bytes.len() <= super::LIMIT * 4);
    let words = bytes.as_chunks::<4>().0;
    let mut e = Emitter {
        pc,
        verify,
        ..Default::default()
    };
    // A linked block with too little budget returns with w14 intact.
    e.code.push(0x710001ff); // cmp w15,#len
    e.exit_if(0x54000003, 0); // b.lo
    e.exits.extend(RET);
    let mut branched = false;
    let mut splits = [None; 4];
    while (e.n as usize) < words.len() {
        e.room(3);
        let op = u32::from_le_bytes(words[e.n as usize]);
        let k = op >> 26;
        let branch = matches!(k, 2..=7 | 20..=23)
            || matches!(k, 17 | 18) && op >> 21 & 31 == 8 && op >> 16 & 31 < 4
            || k == 0 && matches!(op & 63, 8 | 9)
            || k == 1 && (op >> 16 & 31) & !0x13 == 0;
        // Leave room for the delay slot, even on a short IOP or DMA
        // budget. Keep cached registers live when continuing past a cut.
        if matches!(e.n, 2 | 4 | 6 | 8) || (branch && matches!(e.n, 3 | 5 | 7)) {
            let index = ((e.n - 1) / 2) as usize;
            splits[index] = Some((e.n, e.code.len()));
            e.code.push(0x710001ff); // cmp w15,#next_cut (patched below)
            let short = e.bail();
            e.exit_if(0x54000003, short); // b.lo
        }
        if branch {
            let slot = u32::from_le_bytes(*words.get(e.n as usize + 1)?);
            if !e.branch(op, slot) {
                return None;
            }
            branched = true;
            break;
        }
        if !e.alu(op) {
            break;
        }
        e.n += 1;
    }
    if !branched {
        while e.n > 0 && words[e.n as usize - 1] == [0; 4] {
            e.n -= 1;
        }
        if e.n < 4 {
            return None;
        }
        let next = pc.wrapping_add(e.n * 4);
        e.constant(14, next);
        e.finish(e.n);
        e.edge(next);
    }
    let mut len = e.n;
    for (prefix, at) in splits.into_iter().flatten().rev() {
        e.code[at] |= len << 10;
        len = len.min(prefix);
    }
    e.code[0] |= len << 10;
    let base = e.code.len();
    for (at, target) in std::mem::take(&mut e.exit_fixups) {
        e.patch_to(at, base + target);
    }
    e.code.append(&mut e.exits);
    Some(Block {
        code: e.code,
        len,
        links: e.links,
    })
}
