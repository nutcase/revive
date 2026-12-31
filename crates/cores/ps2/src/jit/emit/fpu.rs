//! COP1. The bit filters are shared with VU0, and do not change FPCR.
//! v4 is reserved for the link register when executing a delay slot.
use super::Emitter;

impl Emitter {
    // Match vu0::finite: flush subnormals to signed zero and saturate
    // exponent 255 to signed MAX. v27..29 are constant across all links.
    pub(super) fn finite(&mut self, v: u32) {
        self.code.extend([
            0x4ea0f803 | v << 5, // fabs v3.4s,v.4s
            0x6ebc3c65,          // cmhs v5.4s,v3.4s,v28.4s
            0x6ebb6c63,          // umin v3.4s,v3.4s,v27.4s
            0x4e251c63,          // and v3.16b,v3.16b,v5.16b
            0x6efd1c60 | v,      // bif v.16b,v3.16b,v29.16b
        ]);
    }

    pub(super) fn quotient(&mut self, sqrt: bool, divide: bool) {
        if sqrt {
            self.code.extend([0x1e20c021, 0x1e21c021]); // sqrt(abs(t))
        }
        if divide {
            // 0/0 must also return signed MAX, with sign(s) XOR sign(t).
            self.code.push(0x1e202028); // fcmp s1,#0
            let nonzero = self.jump_if(0x54000001);
            self.code.extend([0x6e211c00, 0x6efd1f60, 0x14000002]);
            self.patch(nonzero);
            self.code.push(0x1e211800); // fdiv s0,s0,s1
            self.finite(0);
        } else {
            self.code.push(0x1e204020); // fmov s0,s1
        }
    }

    pub(super) fn float_ram(&mut self, op: u32) -> bool {
        let store = op >> 26 == 0x39;
        let ft = op >> 16 & 31;
        self.effective(op >> 21 & 31, op as i16);
        self.address(4, store, false);
        self.code.push(0xf940260d); // ldr x13,[x16,#72]
        if store {
            self.code.extend([0xbd4001a0 | ft << 10, 0xbd000220]);
        } else {
            self.code.extend([0xbd400220, 0xbd0001a0 | ft << 10]);
        }
        true
    }

    pub(super) fn cop1(&mut self, op: u32) -> bool {
        let fmt = op >> 21 & 31;
        let ft = op >> 16 & 31;
        let fs = op >> 11 & 31;
        let fd = op >> 6 & 31;
        let f = op & 63;
        if !matches!(fmt, 16 | 20) {
            if op & 0x7ff != 0 {
                return false;
            }
            match fmt {
                0 | 4 => {
                    let r = self.reg(ft, fmt == 0);
                    let ins = if fmt == 0 { 0xb98001a0 } else { 0xb90001a0 };
                    self.code.extend([0xf940260d, ins | fs << 10 | r]);
                }
                2 | 6 if fs == 31 => {
                    let r = self.reg(ft, fmt == 2);
                    self.code
                        .push((if fmt == 2 { 0xb9805200 } else { 0xb9005200 }) | r);
                }
                _ => return false,
            }
            return true;
        }
        if !(fmt == 20 && f == 32
            || fmt == 16
                && matches!(f, 0..=7 | 0x16 | 0x18..=0x1a | 0x1c..=0x1f | 36 | 48 | 50 | 52 | 54))
        {
            return false;
        }
        self.code.extend([0xf940260d, 0xbd4001a0 | fs << 10]);
        // CVT.S.W and raw moves consume unfiltered input.
        if !matches!(f, 5..=7 | 32) {
            self.finite(0);
        }
        if !matches!(f, 5..=7 | 32 | 36) {
            self.code.push(0xbd4001a1 | ft << 10);
            self.finite(1);
        }
        match f {
            5 => self.code.push(0x1e20c000),
            6 => (),
            7 => self.code.push(0x1e214000),
            32 => self.code.push(0x5e21d800),
            36 => self.code.push(0x5ea1b800),
            3 | 4 | 0x16 => self.quotient(f != 3, f != 4),
            48 | 50 | 52 | 54 => {
                self.code.push(0x1e212000); // fcmp s0,s1
                self.code.push(match f {
                    50 => 0x1a9f17ea,
                    52 => 0x1a9fa7ea,
                    54 => 0x1a9fc7ea,
                    _ => 0x5280000a,
                });
                self.code.extend([0xb9405209, 0x33090149, 0xb9005209]); // replace bit 23
                return true;
            }
            _ => {
                self.code.push(match f {
                    0 | 0x18 => 0x1e212800,
                    1 | 0x19 => 0x1e213800,
                    _ => 0x1e210800,
                });
                if f >= 0x1c {
                    // Round the product separately, never use FMADD.
                    self.code.push(0xbd405602);
                    self.finite(2);
                    self.code
                        .push(if f & 1 == 0 { 0x1e202840 } else { 0x1e203840 });
                }
                self.finite(0);
                if matches!(f, 0x18..=0x1a | 0x1e | 0x1f) {
                    self.code.push(0xbd005600); // ACC
                    return true;
                }
            }
        }
        self.code.push(0xbd0001a0 | fd << 10);
        true
    }
}
