//! VU0 macro mode. Vector lanes use host single precision like COP1.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
mod neon;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Vu0 {
    // VF00 is hardwired to (0, 0, 0, 1).
    registers: [u128; 31],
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

pub(super) type Control = (u32, u128, u32, u32, u16, u32);
impl Vu0 {
    pub fn control(&self) -> Control {
        (self.random, self.acc, self.q, self.i, self.mac, self.clip)
    }
    pub fn set_control(&mut self, c: Control) {
        (self.random, self.acc, self.q, self.i, self.mac, self.clip) = c;
    }
    pub fn read(&self, reg: usize) -> u128 {
        if reg == 0 {
            u128::from(1.0f32.to_bits()) << 96
        } else {
            self.registers[reg - 1]
        }
    }

    pub fn write(&mut self, reg: usize, value: u128) {
        if reg != 0 {
            self.registers[reg - 1] = value;
        }
    }

    #[inline]
    pub fn execute(&mut self, op: u32) -> Result<(), String> {
        // VNOP and VWAITQ (Q is evaluated synchronously) need no operands.
        if matches!(op & 0x7ff, 0x2ff | 0x3bf) {
            return Ok(());
        }
        self.execute_lanes::<true>(op)
    }

    fn execute_lanes<const SIMD: bool>(&mut self, op: u32) -> Result<(), String> {
        let fd = (op as usize >> 6) & 31;
        let function = op & 63;
        let extended = ((fd as u32) << 2) | (op & 3);
        let to_acc = function >= 0x3c
            && matches!(extended, 0..=15 | 0x18..=0x1c | 0x1e | 0x20..=0x2a | 0x2c..=0x2e);
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        if SIMD && (function < 0x30 || to_acc) {
            // SAFETY: This path is compiled only for targets with NEON enabled.
            unsafe { self.arithmetic(if to_acc { extended } else { function }, op, to_acc) };
            return Ok(());
        }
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
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        if SIMD && function >= 0x3c && matches!(extended, 0x10..=0x17) {
            // SAFETY: NEON is enabled for this target.
            let value = unsafe { self.convert(extended, op, fs, result) };
            self.write(dest, value);
            return Ok(());
        }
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
            self.mac = mac & (((op >> 21) as u16 & 15) * 0x11);
            let flags = u16::from(self.mac & 15 != 0) | (u16::from(self.mac & 240 != 0) << 1);
            self.status = self.status & !15 | flags | flags << 6;
        }
        if to_acc {
            self.acc = result;
        } else {
            self.write(dest, result);
        }
    }
}
