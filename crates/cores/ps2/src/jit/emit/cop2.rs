//! VU0 macro instructions. x13 points to Vu0 (32 contiguous VF registers
//! followed by control fields). VI lives in VIF0 and is shared with microcode.
use super::Emitter;
use crate::vu0::Vu0;
use std::mem::offset_of;

const VU: u32 = 0xf9402e0d; // ldr x13,[x16,#88]
const VI: u32 = 0xf940320b; // ldr x11,[x16,#96]
const ACC: u32 = (offset_of!(Vu0, acc) as u32 / 16) << 10;
const MAC: u32 = (offset_of!(Vu0, mac) as u32 / 2) << 10;
const STATUS: u32 = (offset_of!(Vu0, status) as u32 / 2) << 10;
const Q: u32 = (offset_of!(Vu0, q) as u32 / 4) << 10;
const I: u32 = (offset_of!(Vu0, i) as u32 / 4) << 10;
const CLIP: u32 = (offset_of!(Vu0, clip) as u32 / 4) << 10;
const RANDOM: u32 = (offset_of!(Vu0, random) as u32 / 4) << 10;

impl Emitter {
    pub(super) fn vector_ram(&mut self, op: u32) -> bool {
        let store = op >> 26 == 0x3e;
        let ft = op >> 16 & 31;
        self.effective(op >> 21 & 31, op as i16);
        // LQC2/SQC2 fault on unaligned addresses, unlike LQ/SQ.
        self.code.push(0x72000d3f); // tst w9,#15
        let aligned = self.jump_if(0x54000000);
        self.bail();
        self.patch(aligned);
        self.address(16, store, false);
        self.code.push(VU);
        if store {
            self.code.extend([0x3dc001a0 | ft << 10, 0x3d800220]);
        } else if ft != 0 {
            self.code.extend([0x3dc00220, 0x3d8001a0 | ft << 10]);
        }
        true
    }

    fn control(&mut self, read: bool, rd: u32, rt: u32) -> bool {
        // FBRST writes can reclaim VU1 work and reset both units.
        if !(matches!(rd, 0..=18 | 20..=22) || read && matches!(rd, 28 | 29)) {
            return false;
        }
        self.code.push(VU);
        let word = match rd {
            18 => CLIP,
            20 => RANDOM,
            21 => I,
            22 => Q,
            _ => 0,
        };
        if read {
            match rd {
                0..=15 => self.code.extend([VI, 0x79400169 | rd << 10]),
                16 => self.code.push(0x794001a9 | STATUS),
                17 => self.code.push(0x794001a9 | MAC),
                28 | 29 => self.constant(9, 0),
                _ => {
                    self.code.push(0xb94001a9 | word);
                    if rd == 20 {
                        self.code.push(0x32091929);
                    }
                }
            }
            let dst = self.reg(rt, true);
            self.code.push(0x93407d20 | dst); // sxtw
        } else {
            let r = self.reg(rt, false);
            self.code.push(0x2a0003e9 | r << 16);
            match rd {
                0 => (),
                1..=15 => self.code.extend([VI, 0x79000169 | rd << 10]),
                16 => self.code.extend([
                    0x794001aa | STATUS,
                    0x1200154a,
                    0x121a1529,
                    0x2a0a0129,
                    0x790001a9 | STATUS,
                ]),
                17 => self.code.push(0x790001a9 | MAC),
                _ => {
                    if rd == 18 {
                        self.code.push(0x12005d29);
                    }
                    if rd == 20 {
                        self.code.push(0x12005929);
                    }
                    self.code.push(0xb90001a9 | word);
                }
            }
        }
        true
    }

    // v0 contains the new value. v30 holds [8,4,2,1] for the VF mask.
    pub(in crate::jit) fn mask_lanes(&mut self, mask: u32, dest: u32) {
        if mask != 15 {
            self.constant(9, mask);
            self.code
                .extend([0x4e040d26, 0x4ebe8cc6, 0x3dc001a2 | dest, 0x6ee61c40]);
        }
    }

    fn mac_flags(&mut self, mask: u32) {
        // Zero ignores the sign bit. Negative zero sets both bits.
        self.code.extend([
            0x4f215403, // shl v3.4s,v0.4s,#1
            0x4ea09863, // cmeq v3.4s,v3.4s,#0
            0x4ea0a805, // cmlt v5.4s,v0.4s,#0
            0x4e3e1c63, 0x4e3f1ca5, 0x4ea51c63, // apply weights, combine
            0x4eb1b863, 0x1e260069, // addv s3,v3.4s; fmov w9,s3
        ]);
        if mask != 15 {
            self.constant(10, mask * 0x11);
            self.code.push(0x0a0a0129);
        }
        self.code.extend([
            0x790001a9 | MAC,
            0x72000d3f,
            0x1a9f07ea, // any zero
            0x721c0d3f,
            0x1a9f07eb, // any sign
            0x2a0b054a,
            0x2a0a194a, // flags | flags << 6
            0x794001ab | STATUS,
            0x121c6d6b,
            0x2a0b014a,
            0x790001aa | STATUS,
        ]);
    }

    pub(in crate::jit) fn vector_math(&mut self, op: u32, f: u32, acc: bool) {
        let mask = op >> 21 & 15;
        let dest = if acc { ACC } else { (op >> 6 & 31) << 10 };
        self.code.push(0x3dc001a0 | (op >> 11 & 31) << 10);
        self.finite(0);
        match f {
            0x1c..=0x27 => {
                let src = if matches!(f, 0x1c | 0x20 | 0x21 | 0x24 | 0x25) {
                    Q
                } else {
                    I
                };
                self.code.extend([0xbd4001a1 | src, 0x4e040421]);
            }
            _ => {
                self.code.push(0x3dc001a1 | (op >> 16 & 31) << 10);
                if f < 0x1c {
                    self.code.push(0x4e040421 | (f & 3) << 19);
                }
            }
        }
        self.finite(1);
        match f {
            0..=3 | 0x20 | 0x22 | 0x28 => self.code.push(0x4e21d400),
            4..=7 | 0x24 | 0x26 | 0x2c => self.code.push(0x4ea1d400),
            0x10..=0x13 | 0x1d | 0x2b => self.code.push(0x4e21f400),
            0x14..=0x17 | 0x1f | 0x2f => self.code.push(0x4ea1f400),
            0x18..=0x1c | 0x1e | 0x2a => self.code.push(0x6e21dc00),
            _ => {
                if f == 0x2e {
                    // Cross product uses yzx * zxy, preserving w.
                    self.code.extend([
                        0x4ea00806, 0x6e0c4406, 0x6e140406, 0x6e1c0421, 0x6e014021, 0x6e146421,
                        0x6e21dcc0,
                    ]);
                } else {
                    self.code.push(0x6e21dc00); // fmul, rounded before adding
                }
                if f != 0x2e || !acc {
                    self.code.push(0x3dc001a2 | ACC);
                    self.finite(2);
                    self.code.push(if matches!(f, 8..=11 | 0x21 | 0x23 | 0x29) {
                        0x4e20d440
                    } else {
                        0x4ea0d440
                    });
                }
            }
        }
        self.finite(0);
        self.mask_lanes(if f == 0x2e { mask & 14 } else { mask }, dest);
        if !matches!(f, 0x10..=0x17 | 0x1d | 0x1f | 0x2b | 0x2f) {
            self.mac_flags(mask);
        }
        if dest != 0 {
            self.code.push(0x3d8001a0 | dest);
        }
    }

    pub(in crate::jit) fn vector_quotient(&mut self, ext: u32) {
        self.finite(0);
        self.finite(1);
        self.quotient(ext != 0x38, ext != 0x39);
        self.code.push(0xbd0001a0 | Q);
    }

    pub(in crate::jit) fn extended_vector(&mut self, op: u32, ext: u32) {
        let fs = op >> 11 & 31;
        let ft = op >> 16 & 31;
        let mask = op >> 21 & 15;
        let s = (fs * 4 + (mask & 3)) << 10;
        let t = (ft * 4 + (mask >> 2)) << 10;
        match ext {
            0x38..=0x3a => {
                self.code.extend([0xbd4001a0 | s, 0xbd4001a1 | t]);
                self.vector_quotient(ext);
                return;
            }
            0x1f => {
                self.code
                    .extend([0x3dc001a0 | fs << 10, 0x3dc001a1 | ft << 10]);
                self.finite(0);
                self.finite(1);
                // VCLIP appends xyz > |w| and xyz < -|w| to the history.
                self.code.extend([
                    0x4e1c0421,
                    0x4ea0f821,
                    0x6ea1e402,
                    0x6ea0f821,
                    0x6ea0e420,
                    0x3dc02203,
                    0x4e231c42,
                    0x4e231c00,
                    0x4f215400,
                    0x4ea21c03,
                    0x4eb1b863,
                    0x1e260069,
                    0xb94001aa | CLIP,
                    0x2a0a1929,
                    0x12005d29,
                    0xb90001a9 | CLIP,
                ]);
                return;
            }
            0x42 | 0x43 => {
                self.code.extend([0xb94001a9 | s, 0x12005929]);
                if ext == 0x43 {
                    self.code.extend([0xb94001aa | RANDOM, 0x4a090149]);
                }
                self.code.push(0xb90001a9 | RANDOM);
                return;
            }
            0x40 | 0x41 => {
                self.code.push(0xb94001a9 | RANDOM);
                if ext == 0x40 {
                    self.code.extend([
                        0x5316592a,
                        0x4a49114a,
                        0x331f552a,
                        0x12005949,
                        0xb90001a9 | RANDOM,
                    ]);
                }
                self.code.extend([0x32091929, 0x4e040d20]);
            }
            0x3c => {
                if ft != 0 {
                    self.code
                        .extend([VI, 0x794001a9 | s << 1, 0x79000169 | ft << 10]);
                }
                return;
            }
            0x3d => self.code.extend([VI, 0x79c00169 | fs << 10, 0x4e040d20]),
            _ => {
                self.code.push(0x3dc001a0 | fs << 10);
                match ext {
                    0x10..=0x17 => {
                        // Scale by 2^n using fixed-point SCVTF / FCVTZS.
                        let shift = [0, 4, 12, 15][(ext & 3) as usize];
                        if ext < 0x14 {
                            self.code.push(if shift == 0 {
                                0x4e21d800
                            } else {
                                0x4f00e400 | (64 - shift) << 16
                            });
                        } else {
                            self.finite(0);
                            self.code.push(if shift == 0 {
                                0x4ea1b800
                            } else {
                                0x4f00fc00 | (64 - shift) << 16
                            });
                        }
                    }
                    0x1d => {
                        self.finite(0);
                        self.code.push(0x4ea0f800);
                    }
                    0x30 => (), // VMOVE
                    0x31 => self.code.push(0x6e002000),
                    _ => unreachable!(),
                }
            }
        }
        if ft != 0 {
            self.mask_lanes(mask, ft << 10);
            self.code.push(0x3d8001a0 | ft << 10);
        }
    }

    pub(super) fn cop2(&mut self, op: u32) -> bool {
        let rs = op >> 21 & 31;
        let rt = op >> 16 & 31;
        let rd = op >> 11 & 31;
        if rs < 16 {
            if op & 0x7fe != 0 {
                return false;
            }
            match rs {
                1 | 5 => {
                    self.spill();
                    self.code.push(VU);
                    if rs == 1 && rt != 0 {
                        self.code
                            .extend([0x3dc001a0 | rd << 10, 0x3d800000 | rt << 10]);
                    } else if rs == 5 && rd != 0 {
                        self.code
                            .extend([0x3dc00000 | rt << 10, 0x3d8001a0 | rd << 10]);
                    }
                    return true;
                }
                2 | 6 => return self.control(rs == 2, rd, rt),
                _ => return false,
            }
        }
        let f = op & 63;
        if matches!(op & 0x7ff, 0x2ff | 0x3bf) {
            return true;
        }
        if f < 0x30 {
            self.code.push(VU);
            self.vector_math(op, f, false);
        } else if f >= 0x3c {
            let ext = Vu0::extended(op);
            if Vu0::writes_acc(ext) {
                self.code.push(VU);
                self.vector_math(op, ext, true);
            } else if matches!(ext, 0x10..=0x17 | 0x1d | 0x1f | 0x30 | 0x31 | 0x38..=0x3a | 0x40..=0x43)
                || ext == 0x3c && rs < 20 && rt < 16
                || ext == 0x3d && rd < 16
            {
                self.code.push(VU);
                self.extended_vector(op, ext);
            } else {
                return false;
            }
        } else {
            return false;
        }
        true
    }
}
