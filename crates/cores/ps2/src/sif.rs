//! Chain transfers used by the EE and IOP to submit and answer device requests.
//! Both ends must be armed. Move one quadword per tick, without FIFO timing.
use crate::memory::Memory;

const EE_START: u32 = 1 << 8;
const IOP_START: u32 = 1 << 24;
const IOP_RAM: u32 = 0x1c00_0000;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Link {
    // EE CHCR, MADR, QWC, TADR. IOP MADR, BCR, CHCR, TADR.
    pub ee: [u32; 4],
    pub iop: [u32; 4],
    end_ee: bool,
    end_iop: bool,
    words: u32,
}

impl Link {
    pub fn active(&self) -> bool {
        self.ee[0] & EE_START != 0 && self.iop[2] & IOP_START != 0
    }
    fn complete(&mut self) -> (bool, bool) {
        let ee = self.end_ee && self.ee[2] == 0;
        let iop = self.end_iop && self.words == 0;
        if ee {
            self.ee[0] &= !EE_START;
        }
        if iop {
            self.iop[2] &= !IOP_START;
        }
        (ee, iop)
    }
    // Source chain in EE memory. The first quadword of each IOP packet
    // carries its destination address and length in 32-bit words.
    pub fn send_to_iop(&mut self, mem: &mut Memory) -> Result<(bool, bool), String> {
        if !self.active() {
            return Ok((false, false));
        }
        if self.ee[0] & 0x4d != 5 || self.iop[2] & 0x701 != 0x700 {
            return Err("unsupported SIF1 DMA mode".into());
        }
        if self.ee[2] == 0 {
            if self.ee[3] > 0x01fffff0 {
                return Err("SIF1 tag outside EE RAM".into());
            }
            let tag = u64::from_le_bytes(mem.read(self.ee[3])?);
            let id = (tag >> 28) & 7;
            self.ee[3] = self.ee[3].wrapping_add(16);
            self.ee[0] = (self.ee[0] & 65535) | (tag as u32 & 0xffff0000);
            self.ee[2] = tag as u32 & 65535;
            self.ee[1] = match id {
                0 | 3 => (tag >> 32) as u32 & !15,
                1 | 7 => {
                    let src = self.ee[3];
                    self.ee[3] = src.wrapping_add(self.ee[2] * 16);
                    src
                }
                _ => return Err(format!("unsupported SIF1 tag {id}")),
            };
            self.end_ee = matches!(id, 0 | 7) || self.ee[0] & 0x80000080 == 0x80000080;
            if self.ee[2] == 0 {
                return Ok(self.complete());
            }
        }
        if self.ee[1] > 0x01fffff0 {
            return Err("SIF1 data outside EE RAM".into());
        }
        let q = mem.read::<16>(self.ee[1])?;
        self.ee[1] = self.ee[1].wrapping_add(16);
        self.ee[2] -= 1;
        if self.words == 0 {
            let dest = u32::from_le_bytes(q[..4].try_into().unwrap());
            self.end_iop = dest & 0x80000000 != 0;
            self.iop[0] = dest & 0xfffffc;
            self.words = u32::from_le_bytes(q[4..8].try_into().unwrap()) & 0xffffff;
        } else {
            let n = self.words.min(4);
            mem.write(IOP_RAM + self.iop[0], &q[..n as usize * 4])?;
            self.iop[0] += 4 * n;
            self.words -= n;
        }
        Ok(self.complete())
    }
    // IOP source tags contain the EE destination tag in the upper 64 bits.
    pub fn send_to_ee(&mut self, mem: &mut Memory) -> Result<(bool, bool), String> {
        if !self.active() {
            return Ok((false, false));
        }
        if self.ee[0] & 0xd != 4 || self.iop[2] & 0x701 != 0x701 {
            return Err("unsupported SIF0 DMA mode".into());
        }
        if self.words == 0 {
            let tag = u128::from_le_bytes(mem.read(IOP_RAM + (self.iop[3] & 0xfffffc))?);
            self.iop[3] = self.iop[3].wrapping_add(16);
            self.iop[0] = tag as u32 & 0xfffffc;
            self.words = (tag >> 32) as u32 & 0xffffff;
            self.end_iop = tag & (1 << 31) != 0;
            self.ee[0] = (self.ee[0] & 65535) | ((tag >> 64) as u32 & 0xffff0000);
            self.ee[1] = (tag >> 96) as u32 & !15;
            self.ee[2] = (tag >> 64) as u32 & 65535;
            let id = (self.ee[0] >> 28) & 7;
            if !matches!(id, 1 | 7) || self.words != self.ee[2] * 4 {
                return Err(format!("unsupported SIF0 tag {tag:#034x}"));
            }
            self.end_ee = id == 7 || self.ee[0] & 0x80000080 == 0x80000080;
        }
        if self.words != 0 {
            if self.iop[0] > 0x1ffff0 || self.ee[1] > 0x01fffff0 || self.ee[2] == 0 {
                return Err("invalid SIF0 RAM range or remaining count".into());
            }
            let q = mem.read::<16>(IOP_RAM + self.iop[0])?;
            mem.write(self.ee[1], &q)?;
            self.iop[0] += 16;
            self.ee[1] = self.ee[1].wrapping_add(16);
            self.words -= 4;
            self.ee[2] -= 1;
        }
        Ok(self.complete())
    }
}
