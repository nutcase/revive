//! EE paired pages. Direct kernel segments bypass the TLB. Early boot and
//! standalone ELF probes retain direct windows for addresses with no entry.
use crate::memory::physical;

pub(super) const ENTRIES: usize = 48;

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Entry {
    mask: u32,
    hi: u32,
    lo: [u32; 2],
}

impl Entry {
    fn matches(self, addr: u32, asid: u8) -> bool {
        let global = self.lo[0] & self.lo[1] & 1 != 0;
        (global || self.hi as u8 == asid) && (addr ^ self.hi) & !(self.mask | 0x1fff) == 0
    }

    fn map(self, addr: u32, store: bool) -> Result<u32, String> {
        let page_size = (self.mask + 0x2000) >> 1;
        let low = self.lo[usize::from(addr & page_size != 0)];
        if low & 2 == 0 {
            return Err(format!("invalid TLB page at {addr:#010x}"));
        }
        if store && low & 4 == 0 {
            return Err(format!("TLB write to clean page at {addr:#010x}"));
        }
        if self.lo[0] & 0x8000_0000 != 0 {
            return Ok(0x7000_0000 | (addr & 0x3fff));
        }
        let base = (low & 0x03ff_ffc0) << 6;
        let offset_mask = page_size - 1;
        Ok((base & !offset_mask) | (addr & offset_mask))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Tlb(Vec<Option<Entry>>);

impl Default for Tlb {
    fn default() -> Self {
        Self(vec![None; ENTRIES])
    }
}

impl Tlb {
    pub fn valid(&self) -> bool {
        self.0.len() == ENTRIES && self.0.iter().flatten().all(|e| e.mask <= 0x01ffe000)
    }

    pub fn translate(&self, addr: u32, asid: u8, store: bool) -> Result<u32, String> {
        if !(0x8000_0000..=0xbfff_ffff).contains(&addr)
            && let Some(entry) = self.0.iter().flatten().find(|e| e.matches(addr, asid))
        {
            return entry.map(addr, store);
        }
        Ok(physical(addr))
    }

    pub fn write(&mut self, index: u32, mask: u32, hi: u32, lo: [u32; 2]) -> Result<(), String> {
        let mask = mask & 0x01ff_e000;
        if !matches!(mask >> 13, 0 | 3 | 15 | 63 | 255 | 1023 | 4095) {
            return Err(format!("unsupported PageMask {mask:#010x}"));
        }
        *self
            .0
            .get_mut((index & 63) as usize)
            .ok_or("TLB index out of range")? = Some(Entry { mask, hi, lo });
        Ok(())
    }

    pub fn read(&self, index: u32) -> Result<(u32, u32, [u32; 2]), String> {
        Ok(
            match self
                .0
                .get((index & 63) as usize)
                .ok_or("TLB index out of range")?
            {
                Some(e) => (e.mask, e.hi, e.lo),
                None => (0, 0, [0; 2]),
            },
        )
    }

    pub fn probe(&self, hi: u32) -> u32 {
        self.0
            .iter()
            .position(|item| item.is_some_and(|e| e.matches(hi, hi as u8)))
            .map_or(0x8000_0000, |i| i as u32)
    }
}
