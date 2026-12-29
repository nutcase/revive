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

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Cop0 {
    regs: [u32; 32],
    tlb: Tlb,
    #[serde(skip)]
    pub counters: [u32; 2],
}

impl Cop0 {
    pub fn valid(&self) -> bool {
        self.tlb.valid()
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
        // Approximate cycle events with the interpreter clock. Other events
        // remain at the explicitly programmed value.
        let control = self.regs[25];
        if control >> 31 != 0 {
            for (i, counter) in self.counters.iter_mut().enumerate() {
                let config = control >> (i * 10);
                if config & 0x3e0 == 0x20 && config & 0x1e != 0 {
                    *counter = counter.wrapping_add(1);
                }
            }
        }
        self.regs[COUNT] = self.regs[COUNT].wrapping_add(1);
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

    pub fn translate(&self, addr: u32, store: bool) -> Result<u32, String> {
        self.tlb.translate(addr, self.regs[ENTRY_HI] as u8, store)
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
            2 | 6 => self.tlb.write(
                r[if funct == 2 { INDEX } else { RANDOM }],
                r[PAGE_MASK],
                r[ENTRY_HI],
                [r[LO0], r[LO1]],
            )?,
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
