//! EE system control subset. Count uses one tick per interpreted instruction.
use crate::tlb::{ENTRIES, Tlb};
const INDEX: usize = 0;
const RANDOM: usize = 1;
const LO0: usize = 2;
const LO1: usize = 3;
const PAGE_MASK: usize = 5;
const WIRED: usize = 6;
const ENTRY_HI: usize = 10;
const COUNT: usize = 9;
const COMPARE: usize = 11;
const STATUS: usize = 12;
const CAUSE: usize = 13;
const EPC: usize = 14;
const PRID: usize = 15;
const ERROR_EPC: usize = 30;

const IE: u32 = 1;
const EXL: u32 = 2;
const ERL: u32 = 4;
const EIE: u32 = 1 << 16;
const BEV: u32 = 1 << 22;
const TIMER: u32 = 1 << 15;
const BD: u32 = 1 << 31;

#[derive(Clone, Copy)]
enum Access {
    Load,
    Store,
    Fetch,
}

const PAGE_SLOTS: usize = 256;

struct PageCache([[(u32, u32); PAGE_SLOTS]; 3]);

impl Default for PageCache {
    fn default() -> Self {
        Self([[(0, 0); PAGE_SLOTS]; 3])
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Cop0 {
    regs: [u32; 32],
    tlb: Tlb,
    // Derived translations only. Never cache instruction bytes or MMIO data.
    #[serde(skip)]
    pages: PageCache,
    #[serde(skip)]
    pub counters: [u32; 2],
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    pub jit_epoch: u64,
}

impl Cop0 {
    pub fn valid(&self) -> bool {
        self.tlb.valid()
            && self.regs[RANDOM] < ENTRIES as u32
            && self.regs[RANDOM] >= self.regs[WIRED].min(ENTRIES as u32 - 1)
    }

    pub fn reset() -> Self {
        let mut cpu = Self::default();
        cpu.regs[RANDOM] = ENTRIES as u32 - 1;
        cpu.regs[PRID] = 0x2e20;
        cpu.regs[STATUS] = (1 << 28) | BEV | ERL;
        cpu
    }

    pub fn tick(&mut self) {
        self.regs[RANDOM] = if self.regs[RANDOM] <= self.regs[WIRED] {
            ENTRIES as u32 - 1
        } else {
            self.regs[RANDOM] - 1
        };
        self.advance_count(1);
    }

    // Leave the comparison tick itself to the single-instruction path.
    pub fn quiet_ticks(&self) -> u32 {
        self.regs[COMPARE]
            .wrapping_sub(self.regs[COUNT])
            .wrapping_sub(1)
    }

    pub fn advance_idle(&mut self, ticks: u32) {
        let top = ENTRIES as u32 - 1;
        let wired = self.regs[WIRED].min(top);
        let period = top + 1 - wired;
        let offset = top - self.regs[RANDOM];
        self.regs[RANDOM] = top - (offset + ticks) % period;
        self.advance_count(ticks);
    }

    fn advance_count(&mut self, ticks: u32) {
        // Approximate cycle events with the interpreter clock. Other events
        // remain at the explicitly programmed value.
        let control = self.regs[25];
        if control >> 31 != 0 {
            for (i, counter) in self.counters.iter_mut().enumerate() {
                let config = control >> (i * 10);
                if config & 0x3e0 == 0x20 && config & 0x1e != 0 {
                    *counter = counter.wrapping_add(ticks);
                }
            }
        }
        self.regs[COUNT] = self.regs[COUNT].wrapping_add(ticks);
        if self.regs[COUNT] == self.regs[COMPARE] {
            self.regs[CAUSE] |= TIMER;
        }
    }

    pub fn interrupts(&mut self, intc: bool, dma: bool) -> bool {
        let lines = ((intc as u32) << 10) | ((dma as u32) << 11);
        self.regs[CAUSE] = (self.regs[CAUSE] & !0xc00) | lines;
        let status = self.regs[STATUS];
        status & (IE | EIE | EXL | ERL) == (IE | EIE)
            && status & self.regs[CAUSE] & (TIMER | 0xc00) != 0
    }

    pub fn exception(&mut self, pc: u32, delay: bool, code: u32) -> u32 {
        if self.regs[STATUS] & EXL == 0 {
            self.regs[EPC] = if delay { pc.wrapping_sub(4) } else { pc };
            self.regs[CAUSE] = (self.regs[CAUSE] & !BD) | if delay { BD } else { 0 };
        }
        self.regs[CAUSE] = (self.regs[CAUSE] & !0x7c) | (code << 2);
        self.regs[STATUS] |= EXL;
        let base = if self.regs[STATUS] & BEV != 0 {
            0xbfc0_0200
        } else {
            0x8000_0000
        };
        base + if code == 0 { 0x200 } else { 0x180 }
    }

    pub fn eret(&mut self) -> u32 {
        if self.regs[STATUS] & ERL != 0 {
            self.regs[STATUS] &= !ERL;
            self.regs[ERROR_EPC]
        } else {
            self.regs[STATUS] &= !EXL;
            self.regs[EPC]
        }
    }

    pub fn set_eie(&mut self, enable: bool) {
        let status = &mut self.regs[STATUS];
        if *status & (1 << 17 | EXL | ERL) != 0 || *status & 0x18 == 0 {
            if enable {
                *status |= EIE;
            } else {
                *status &= !EIE;
            }
        }
    }

    #[inline(always)]
    pub fn translate(&mut self, addr: u32, store: bool) -> Result<u32, String> {
        self.translate_page(addr, if store { Access::Store } else { Access::Load })
    }

    #[inline]
    pub fn fetch_address(&mut self, addr: u32) -> Result<u32, String> {
        self.translate_page(addr, Access::Fetch)
    }

    #[inline(always)]
    fn translate_page(&mut self, addr: u32, access: Access) -> Result<u32, String> {
        if (0x8000_0000..0xc000_0000).contains(&addr) {
            return Ok(addr & 0x1fff_ffff);
        }
        // Separate data reads, writes and fetches so a data access
        // does not evict the code page. Bit 8 marks a valid tag,
        // since virtual page zero and ASID zero are both legitimate.
        let asid = self.regs[ENTRY_HI] as u8;
        let tag = (addr & !4095) | 0x100 | u32::from(asid);
        let slot = &mut self.pages.0[access as usize][(addr >> 12) as usize & (PAGE_SLOTS - 1)];
        if slot.0 == tag {
            return Ok(slot.1 | (addr & 4095));
        }
        let p = self
            .tlb
            .translate(addr, asid, matches!(access, Access::Store))?;
        *slot = (tag, p & !4095);
        Ok(p)
    }

    pub fn tlb_op(&mut self, funct: u32) -> Result<(), String> {
        let r = &mut self.regs;
        match funct {
            1 => {
                let (mask, hi, [lo0, lo1]) = self.tlb.read(r[INDEX])?;
                r[PAGE_MASK] = mask;
                r[ENTRY_HI] = hi;
                r[LO0] = lo0;
                r[LO1] = lo1;
            }
            2 | 6 => {
                self.pages = Default::default();
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                {
                    self.jit_epoch = self.jit_epoch.wrapping_add(1);
                }
                self.tlb.write(
                    r[if funct == 2 { INDEX } else { RANDOM }],
                    r[PAGE_MASK],
                    r[ENTRY_HI],
                    [r[LO0], r[LO1]],
                )?;
            }
            8 => r[INDEX] = self.tlb.probe(r[ENTRY_HI]),
            _ => unreachable!(),
        }
        Ok(())
    }

    pub fn read(&self, index: usize) -> u32 {
        self.regs[index]
    }
    pub fn write(&mut self, index: usize, value: u32) {
        match index {
            PRID | CAUSE | RANDOM | 8 | 23 => return,
            WIRED => {
                self.regs[RANDOM] = ENTRIES as u32 - 1;
                self.regs[WIRED] = value & 63;
                return;
            }
            COMPARE => self.regs[CAUSE] &= !TIMER,
            _ => {}
        }
        self.regs[index] = value;
    }
}
