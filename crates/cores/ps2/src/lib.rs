//! Experimental PS2 EE interpreter for small, self-contained graphics probes.
mod elf;
mod gs;

pub use gs::{HEIGHT, WIDTH};
const RAM_BYTES: usize = 32 * 1024 * 1024;
const GIF_FIFO: u32 = 0x1000_6000;

pub struct Machine {
    ram: Vec<u8>,
    regs: [u128; 32],
    pc: u32,
    next_pc: u32,
    gs: gs::Graphics,
}

impl Machine {
    pub fn from_elf(bytes: &[u8]) -> Result<Self, String> {
        let (pc, ram) = elf::load(bytes)?;
        Ok(Self {
            ram,
            regs: [0; 32],
            pc,
            next_pc: pc + 4,
            gs: gs::Graphics::new(),
        })
    }

    pub fn rgb(&self) -> &[u8] {
        &self.gs.pixels
    }

    /// BREAK is a debugger stop in this probe. No BIOS exception handlers run.
    pub fn run_until_break(&mut self, budget: usize) -> Result<usize, String> {
        for count in 1..=budget {
            let pc = self.pc;
            if self.step().map_err(|e| format!("EE at {pc:#010x}: {e}"))? {
                self.gs.finish()?;
                return Ok(count);
            }
        }
        Err(format!("instruction budget exhausted at {:#010x}", self.pc))
    }

    // Scalar instructions update only the low 64 bits of an EE register.
    fn write64(&mut self, reg: usize, value: u64) {
        if reg != 0 {
            self.regs[reg] = (self.regs[reg] & (!0u128 << 64)) | value as u128;
        }
    }

    fn step(&mut self) -> Result<bool, String> {
        let ip = self.pc as usize;
        let op = u32::from_le_bytes(
            self.ram
                .get(ip..)
                .and_then(|tail| tail.get(..4))
                .ok_or("fetch outside RAM")?
                .try_into()
                .unwrap(),
        );
        let rs = ((op >> 21) & 31) as usize;
        let rt = ((op >> 16) & 31) as usize;
        let rd = ((op >> 11) & 31) as usize;
        let a = self.regs[rs] as u64;
        let b = self.regs[rt] as u64;
        let imm = op as i16 as i32;
        let addr = (a as u32).wrapping_add_signed(imm);
        let pc4 = self.pc.wrapping_add(4);
        self.pc = self.next_pc;
        self.next_pc = self.pc.wrapping_add(4);
        match op >> 26 {
            0 if op & 63 == 13 => return Ok(true),
            0 if op & 63 == 0 && rs == 0 => {
                self.write64(rd, ((b as u32) << ((op >> 6) & 31)) as i32 as u64)
            }
            0 if op & 63 == 0x21 => {
                self.write64(rd, (a as u32).wrapping_add(b as u32) as i32 as u64)
            }
            2 | 3 => {
                if op >> 26 == 3 {
                    self.write64(31, pc4.wrapping_add(4) as u64);
                }
                self.next_pc = (pc4 & 0xf000_0000) | ((op & 0x03ff_ffff) << 2);
            }
            4 | 5 => {
                if (a == b) == (op >> 26 == 4) {
                    self.next_pc = pc4.wrapping_add_signed(imm * 4);
                }
            }
            9 => self.write64(rt, addr as i32 as u64),
            13 => self.write64(rt, a | (op & 0xffff) as u64),
            15 if rs == 0 => self.write64(rt, (op << 16) as i32 as u64),
            0x1e | 0x1f => {
                // EE LQ and SQ transfer the entire containing aligned quadword.
                let base = (addr & !15) as usize;
                let store = op >> 26 == 0x1f;
                if store && base == GIF_FIFO as usize {
                    self.gs.push(self.regs[rt])?;
                } else {
                    let buf = self
                        .ram
                        .get_mut(base..)
                        .and_then(|tail| tail.get_mut(..16))
                        .ok_or("quadword outside RAM")?;
                    if store {
                        buf.copy_from_slice(&self.regs[rt].to_le_bytes());
                    } else if rt != 0 {
                        self.regs[rt] = u128::from_le_bytes(buf.try_into().unwrap());
                    }
                }
            }
            _ => return Err(format!("unsupported instruction {op:#010x}")),
        }
        Ok(false)
    }
}
