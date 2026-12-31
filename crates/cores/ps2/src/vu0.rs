//! VU0 macro mode. Vector lanes use host single precision like COP1.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
mod neon;

// Keep VF00 in the register file for indexed reads, but retain the 31
// writable registers on disk for compatibility with existing states.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(from = "[u128; 31]", into = "[u128; 31]")]
#[repr(transparent)]
struct Registers([u128; 32]);
impl From<[u128; 31]> for Registers {
    fn from(values: [u128; 31]) -> Self {
        let mut regs = [0; 32];
        regs[0] = u128::from(1.0f32.to_bits()) << 96;
        regs[1..].copy_from_slice(&values);
        Self(regs)
    }
}
impl From<Registers> for [u128; 31] {
    fn from(value: Registers) -> Self {
        value.0[1..].try_into().unwrap()
    }
}
impl Default for Registers {
    fn default() -> Self {
        Self::from([0; 31])
    }
}
#[derive(Default, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[repr(C)]
pub(super) struct Vu0 {
    // VF00 is hardwired to (0, 0, 0, 1).
    registers: Registers,
    #[serde(skip)]
    pub random: u32,
    #[serde(skip)]
    pub acc: u128,
    #[serde(skip)]
    pub q: u32,
    #[serde(skip)]
    pub i: u32,
    #[serde(skip)]
    pub mac: u16,
    #[serde(skip)]
    pub status: u16,
    #[serde(skip)]
    pub clip: u32,
}
// The EE floating point units have no IEEE infinities or NaNs. Keep
// arithmetic finite even when host f32 overflows or the divisor is zero.
// Raw register transfers and conversions still preserve the original bits.
pub fn finite(bits: u32) -> u32 {
    match bits & 0x7f800000 {
        0 => bits & 0x80000000,
        0x7f800000 => bits & 0x80000000 | 0x7f7fffff,
        _ => bits,
    }
}
pub fn number(bits: u32) -> f32 {
    f32::from_bits(finite(bits))
}
pub fn divide(a: f32, b: f32) -> u32 {
    if b == 0.0 {
        0x7f7fffff | ((a.to_bits() ^ b.to_bits()) & 0x80000000)
    } else {
        finite((a / b).to_bits())
    }
}

// DIV, SQRT and RSQRT select scalar components independently of the
// destination mask. Micro mode supplies the vectors from before the pair.
pub(super) fn quotient(op: u32, fs: u128, ft: u128) -> u32 {
    let s = number((fs >> (((op >> 21) & 3) * 32)) as u32);
    let t = number((ft >> (((op >> 23) & 3) * 32)) as u32);
    match op & 3 {
        0 => divide(s, t),
        1 => t.abs().sqrt().to_bits(),
        2 => divide(s, t.abs().sqrt()),
        _ => unreachable!(),
    }
}

// Micro mode passes the source latched before the paired upper instruction.
pub(super) fn mtir(op: u32, fs: u128) -> u16 {
    (fs >> (32 * (op >> 21 & 3))) as u16
}

pub(super) type Control = (u32, u128, u32, u32, u16, u32);
impl Vu0 {
    pub fn control(&self) -> Control {
        (self.random, self.acc, self.q, self.i, self.mac, self.clip)
    }
    pub fn set_control(&mut self, c: Control) {
        (self.random, self.acc, self.q, self.i, self.mac, self.clip) = c;
    }
    pub fn read(&self, reg: usize) -> u128 {
        self.registers.0[reg]
    }

    pub fn write(&mut self, reg: usize, value: u128) {
        if reg != 0 {
            self.registers.0[reg] = value;
        }
    }

    pub(super) fn mfir(&mut self, op: u32, source: u16) {
        // Sign-extend the raw integer into each selected 32-bit lane.
        let t = (op >> 16 & 31) as usize;
        let mut v = self.read(t);
        for lane in 0..4 {
            if op & (1 << (24 - lane)) != 0 {
                let shift = lane * 32;
                v = (v & !(0xffffffffu128 << shift)) | (u128::from(source as i16 as u32) << shift);
            }
        }
        self.write(t, v);
    }

    #[inline(always)]
    pub fn execute(&mut self, op: u32) -> Result<(), String> {
        // VNOP and VWAITQ (Q is evaluated synchronously) need no operands.
        if matches!(op & 0x7ff, 0x2ff | 0x3bf) {
            return Ok(());
        }
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        // SAFETY: NEON is enabled at compile time.
        unsafe {
            // Full-vector matrix transforms need neither a lane mask nor
            // the old destination. Specialize the accumulator target too.
            if op >> 21 & 15 == 15 {
                match op & 0x7ff {
                    0x1bc => {
                        self.compute::<0x18>(op, true);
                        return Ok(());
                    } // VMULAx
                    0xbd => {
                        self.compute::<9>(op, true);
                        return Ok(());
                    } // VMADDAy
                    0xbe => {
                        self.compute::<10>(op, true);
                        return Ok(());
                    } // VMADDAz
                    _ if op & 63 == 11 => {
                        self.compute::<11>(op, false);
                        return Ok(());
                    } // VMADDw
                    _ => (),
                }
            }
            let function = op & 63;
            if function < 0x30 {
                self.arithmetic(function, op, false);
                return Ok(());
            }
            if function >= 0x3c {
                let ext = Self::extended(op);
                match ext {
                    0x1f => self.clip_vector(op),
                    0x10..=0x17 => {
                        let t = (op >> 16 & 31) as usize;
                        self.write(
                            t,
                            self.convert(
                                ext,
                                op,
                                self.read((op >> 11 & 31) as usize),
                                self.read(t),
                            ),
                        );
                    }
                    _ if Self::writes_acc(ext) => self.arithmetic(ext, op, true),
                    _ => return self.execute_lanes(op),
                }
                return Ok(());
            }
        }
        self.execute_lanes(op)
    }

    #[inline]
    pub(super) fn extended(op: u32) -> u32 {
        ((op >> 6 & 31) << 2) | (op & 3)
    }

    #[inline]
    pub(super) fn writes_acc(extended: u32) -> bool {
        matches!(extended, 0..=15 | 0x18..=0x1c | 0x1e | 0x20..=0x2a | 0x2c..=0x2e)
    }

    fn execute_lanes(&mut self, op: u32) -> Result<(), String> {
        let fd = (op as usize >> 6) & 31;
        let function = op & 63;
        let extended = Self::extended(op);
        let to_acc = function >= 0x3c && Self::writes_acc(extended);
        let fs = self.read((op as usize >> 11) & 31);
        let ft = self.read((op as usize >> 16) & 31);
        if function >= 0x3c && extended == 0x1f {
            let w = number((ft >> 96) as u32).abs();
            self.clip = (self.clip << 6) & 0xffffff;
            for l in 0..3 {
                let x = number((fs >> (32 * l)) as u32);
                self.clip |= (u32::from(x > w) | (u32::from(x < -w) << 1)) << (2 * l);
            }
            return Ok(());
        }
        if function >= 0x3c && matches!(extended, 0x42 | 0x43) {
            // VRINIT / VRXOR use the mantissa of FS[fsf].
            let mantissa = ((fs >> (((op >> 21) & 3) * 32)) as u32) & 0x7fffff;
            if extended == 0x42 {
                self.random = mantissa;
            } else {
                self.random ^= mantissa;
            }
            return Ok(());
        }
        if function >= 0x3c && matches!(extended, 0x38..=0x3a) {
            self.q = quotient(op, fs, ft);
            return Ok(());
        }
        if function >= 0x3c && extended == 0x40 {
            let bit = ((self.random >> 22) ^ (self.random >> 4)) & 1;
            self.random = (self.random << 1 | bit) & 0x7fffff;
        }
        let dest = match function {
            0x00..=0x2f => fd,
            _ if to_acc => 0,
            0x3c..=0x3f if matches!(extended, 0x10..=0x17 | 0x1d | 0x30 | 0x31 | 0x40 | 0x41) => {
                (op as usize >> 16) & 31
            }
            _ => return Err(format!("unsupported VU0 instruction {op:#010x}")),
        };
        let function = if to_acc { extended } else { function };
        let mut result = if to_acc { self.acc } else { self.read(dest) };
        // Destination mask bits 24..21 select x, y, z and w in that order.
        for lane in 0..4 {
            if op & (1 << (24 - lane)) == 0 {
                continue;
            }
            let shift = lane * 32;
            let a = number((fs >> shift) as u32);
            let bc = if function < 0x20 {
                (function & 3) * 32
            } else {
                shift
            };
            let b = number((ft >> bc) as u32);
            let acc = number((self.acc >> shift) as u32);
            let value = match function {
                // VOPMULA and VOPMSUB form the two halves of a cross product.
                0x2e if lane == 3 => continue,
                0x2e => {
                    let s = number((fs >> (((lane + 1) % 3) * 32)) as u32);
                    let t = number((ft >> (((lane + 2) % 3) * 32)) as u32);
                    if to_acc {
                        (s * t).to_bits()
                    } else {
                        (acc - s * t).to_bits()
                    }
                }
                8..=11 | 0x29 => (acc + a * b).to_bits(),
                12..=15 | 0x2d => (acc - a * b).to_bits(),
                0x10..=0x13 | 0x2b => a.max(b).to_bits(),
                0x14..=0x17 | 0x2f => a.min(b).to_bits(),
                0x1d => a.max(number(self.i)).to_bits(),
                0x1f => a.min(number(self.i)).to_bits(),
                _ if extended == 0x1d && function >= 60 => a.abs().to_bits(),
                0x1e => (a * number(self.i)).to_bits(),
                0x22 => (a + number(self.i)).to_bits(),
                0x23 => (acc + a * number(self.i)).to_bits(),
                0x26 => (a - number(self.i)).to_bits(),
                0x27 => (acc - a * number(self.i)).to_bits(),
                0x20 => (a + number(self.q)).to_bits(),
                0x21 => (acc + a * number(self.q)).to_bits(),
                0x24 => (a - number(self.q)).to_bits(),
                0x25 => (acc - a * number(self.q)).to_bits(),
                0x1c => (a * number(self.q)).to_bits(),
                0..=3 | 0x28 => (a + b).to_bits(),
                4..=7 | 0x2c => (a - b).to_bits(),
                0x18..=0x1b | 0x2a => (a * b).to_bits(),
                // VMOVE and VMR32 preserve raw bits even for in-place shuffles.
                _ if extended == 0x41 || extended == 0x40 => self.random | 0x3f800000, // VRGET
                _ if extended == 0x30 => (fs >> shift) as u32,
                _ if extended == 0x31 => (fs.rotate_right(32) >> shift) as u32,
                _ => {
                    let scale = [1., 16., 4096., 32768.][(extended & 3) as usize];
                    if extended < 0x14 {
                        (((fs >> shift) as i32 as f32) / scale).to_bits()
                    } else {
                        (a * scale) as i32 as u32
                    }
                }
            };
            let value = if function < 60 || matches!(extended, 0x10..=0x13) {
                finite(value)
            } else {
                value
            };
            result = (result & !(u128::from(u32::MAX) << shift)) | (u128::from(value) << shift);
        }
        self.commit_result(op, function, to_acc, dest, result);
        Ok(())
    }

    #[inline]
    fn commit_result(&mut self, op: u32, function: u32, to_acc: bool, dest: usize, result: u128) {
        if function <= 0x2e && !matches!(function, 0x10..=0x17 | 0x1d | 0x1f | 0x2b) {
            // One nibble each for zero and sign. Mask once for all lanes;
            // negative zero sets both bits.
            let mut mac = 0;
            for n in 0..4 {
                let val = (result >> (32 * n)) as u32;
                let zero = u16::from(val << 1 == 0);
                let sign = (val >> 31) as u16;
                mac |= (zero | (sign << 4)) << (3 - n);
            }
            self.update_flags(op, mac);
        }
        self.store_result(to_acc, dest, result);
    }

    #[inline(always)]
    fn update_flags(&mut self, op: u32, mac: u16) {
        self.mac = mac & (((op >> 21) as u16 & 15) * 0x11);
        let flags = u16::from(self.mac & 15 != 0) | (u16::from(self.mac & 240 != 0) << 1);
        self.status = self.status & !15 | flags | flags << 6;
    }

    #[inline(always)]
    fn store_result(&mut self, to_acc: bool, dest: usize, result: u128) {
        if to_acc {
            self.acc = result;
        } else {
            self.write(dest, result);
        }
    }
}

#[test]
fn vf_zero_is_constant_and_not_stored_in_snapshots() {
    let mut vu = Vu0::default();
    vu.write(0, u128::MAX);
    vu.write(31, 123);
    let mut old = [0u128; 31];
    old[30] = 123;
    let bytes = bincode::serialize(&old).unwrap();
    assert_eq!(bincode::serialize(&vu).unwrap(), bytes);
    let restored: Vu0 = bincode::deserialize(&bytes).unwrap();
    assert_eq!(restored.read(0), u128::from(1.0f32.to_bits()) << 96);
    assert_eq!(restored.read(31), 123);
}
