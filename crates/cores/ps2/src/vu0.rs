//! VU0 macro mode. Vector lanes use host single precision like COP1.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Vu0 {
    // VF00 is hardwired to (0, 0, 0, 1).
    registers: [u128; 31],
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
        let mut result = self.read(fd);
        let function = op & 63;
        if !matches!(function, 0x28 | 0x2a | 0x2c) {
            return Err(format!("unsupported VU0 instruction {op:#010x}"));
        }
        // Destination mask bits 24..21 select x, y, z and w in that order.
        for lane in 0..4 {
            if op & (1 << (24 - lane)) == 0 {
                continue;
            }
            let shift = lane * 32;
            let a = f32::from_bits((fs >> shift) as u32);
            let b = f32::from_bits((ft >> shift) as u32);
            let value = match function {
                0x28 => a + b,
                0x2a => a * b,
                _ => a - b,
            };
            result = (result & !(u128::from(u32::MAX) << shift))
                | (u128::from(value.to_bits()) << shift);
        }
        self.write(fd, result);
        Ok(())
    }
}
