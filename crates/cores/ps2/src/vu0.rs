//! VU0 macro mode. Vector lanes use host single precision like COP1.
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
}
impl Vu0 {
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

    pub fn execute(&mut self, op: u32) -> Result<(), String> {
        let fs = self.read((op as usize >> 11) & 31);
        let ft = self.read((op as usize >> 16) & 31);
        let fd = (op as usize >> 6) & 31;
        let function = op & 63;
        let extended = ((fd as u32) << 2) | (op & 3);
        if function >= 0x3c && extended == 0x2f {
            return Ok(());
        } // VNOP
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
        if function >= 0x3c && matches!(extended, 0x38..=0x3b) {
            let s = f32::from_bits((fs >> (((op >> 21) & 3) * 32)) as u32);
            let t = f32::from_bits((ft >> (((op >> 23) & 3) * 32)) as u32);
            self.q = match extended {
                0x38 => (s / t).to_bits(),
                0x39 => t.abs().sqrt().to_bits(),
                0x3a => (s / t.abs().sqrt()).to_bits(),
                _ => self.q, // VWAITQ, results are synchronous.
            };
            return Ok(());
        }
        let to_acc = function >= 0x3c
            && matches!(extended, 0..=15 | 0x18..=0x1b | 0x28..=0x2a | 0x2c..=0x2e);
        let dest = match function {
            0x00..=0x0f | 0x18..=0x1c | 0x20 | 0x21 | 0x24 | 0x25 | 0x28..=0x2a | 0x2c..=0x2e => fd,
            _ if to_acc => 0,
            0x3c..=0x3f if matches!(extended, 0x10..=0x17 | 0x30 | 0x31 | 0x41) => {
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
            let a = f32::from_bits((fs >> shift) as u32);
            let bc = if function < 0x20 {
                (function & 3) * 32
            } else {
                shift
            };
            let b = f32::from_bits((ft >> bc) as u32);
            let acc = f32::from_bits((self.acc >> shift) as u32);
            let value = match function {
                // VOPMULA and VOPMSUB form the two halves of a cross product.
                0x2e if lane == 3 => continue,
                0x2e => {
                    let s = f32::from_bits((fs >> (((lane + 1) % 3) * 32)) as u32);
                    let t = f32::from_bits((ft >> (((lane + 2) % 3) * 32)) as u32);
                    if to_acc {
                        (s * t).to_bits()
                    } else {
                        (acc - s * t).to_bits()
                    }
                }
                8..=11 | 0x29 => (acc + a * b).to_bits(),
                12..=15 | 0x2d => (acc - a * b).to_bits(),
                0x20 => (a + f32::from_bits(self.q)).to_bits(),
                0x21 => (acc + a * f32::from_bits(self.q)).to_bits(),
                0x24 => (a - f32::from_bits(self.q)).to_bits(),
                0x25 => (acc - a * f32::from_bits(self.q)).to_bits(),
                0x1c => (a * f32::from_bits(self.q)).to_bits(),
                0..=3 | 0x28 => (a + b).to_bits(),
                4..=7 | 0x2c => (a - b).to_bits(),
                0x18..=0x1b | 0x2a => (a * b).to_bits(),
                // VMOVE and VMR32 preserve raw bits even for in-place shuffles.
                _ if extended == 0x41 => self.random | 0x3f800000, // VRGET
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
            result = (result & !(u128::from(u32::MAX) << shift)) | (u128::from(value) << shift);
        }
        if to_acc {
            self.acc = result;
        } else {
            self.write(dest, result);
        }
        Ok(())
    }
}
