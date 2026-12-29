//! Early EE peripherals. MMIO outside the implemented set stops the probe.
use crate::{Machine, timer::Timer};

pub const GIF_FIFO: u32 = 0x1000_6000;
const DMA_START: u32 = 1 << 8;
const D2_DONE: u32 = 1 << 2;
const UART_LIMIT: usize = 64 * 1024;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Io {
    vif: [[u32; 2]; 2],
    pub links: [crate::sif::Link; 2],
    pub sif: [u32; 4],
    timers: [Timer; 4],
    status: u32,
    mask: u32,
    mch_command: u32,
    mch_data: u32,
    devices: u8,
    pub console: Vec<u8>,
    dma_enable: u32,
    dma_ctrl: u32,
    dma_stat: u32,
    gif_ctrl: u32,
    gif_addr: u32,
    gif_count: u32,
    // D_PCR, D_SQWC, D_RBSR, D_RBOR. Only D_PCR condition bits are active.
    dma_config: [u32; 4],
    gif_tag: u32,
    gif_stack: [u32; 2],
    gif_end: bool,
    #[serde(skip)]
    pub spr: [ScratchDma; 2],
    #[serde(skip)]
    pub vif1: VifDma,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct VifDma {
    ctrl: u32,
    addr: u32,
    count: u32,
    reverse: bool,
    direct: u32,
}
impl VifDma {
    fn tick(
        &mut self,
        mem: &mut crate::memory::Memory,
        gs: &mut crate::gs::Graphics,
    ) -> Result<bool, String> {
        if self.ctrl & DMA_START == 0 {
            return Ok(false);
        }
        if self.count > 0 {
            if self.ctrl & 1 == 0 {
                if !self.reverse || !gs.busdir {
                    return Ok(false);
                }
                mem.write(self.addr, &gs.read_image()?)?;
            } else {
                let word = u128::from_le_bytes(mem.read(self.addr)?);
                if self.direct > 0 {
                    gs.push(word)?;
                    self.direct -= 1;
                } else {
                    for i in 0..4 {
                        let cmd = (word >> (32 * i)) as u32;
                        match cmd >> 24 {
                            0 | 0x10 | 0x11 | 0x13 => (),
                            0x50 | 0x51 if i == 3 => {
                                self.direct = match cmd & 65535 {
                                    0 => 65536,
                                    n => n,
                                };
                            }
                            _ => return Err(format!("unsupported VIF1 DMA command {cmd:#010x}")),
                        }
                    }
                }
            }
            self.addr = self.addr.wrapping_add(16);
            self.count -= 1;
        }
        if self.count != 0 {
            return Ok(false);
        }
        self.ctrl &= !DMA_START;
        Ok(true)
    }
}

// Channels 8 and 9 transfer one quadword per tick, with a wrapping
// 14-bit scratchpad address independent of the main memory address.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ScratchDma {
    ctrl: u32,
    addr: u32,
    count: u32,
    scratch: u32,
}
impl ScratchDma {
    fn tick(&mut self, mem: &mut crate::memory::Memory, to_spr: bool) -> Result<bool, String> {
        if self.ctrl & DMA_START == 0 {
            return Ok(false);
        }
        if self.count != 0 {
            let scratch = 0x7000_0000 | self.scratch;
            let (src, dst) = if to_spr {
                (self.addr, scratch)
            } else {
                (scratch, self.addr)
            };
            mem.write(dst, &mem.read::<16>(src)?)?;
            self.scratch = self.scratch.wrapping_add(16) & 0x3ff0;
            self.addr = self.addr.wrapping_add(16);
            self.count -= 1;
        }
        if self.count != 0 {
            return Ok(false);
        }
        self.ctrl &= !DMA_START;
        Ok(true)
    }
}

impl Io {
    pub fn new() -> Self {
        Self {
            dma_enable: 0x1201,
            ..Self::default()
        }
    }

    pub fn tick_sif(
        &mut self,
        mem: &mut crate::memory::Memory,
        enabled: u32,
    ) -> Result<u32, String> {
        let mut done = 0;
        if self.dma_ctrl & 1 != 0 && self.dma_enable & 0x10000 == 0 {
            for (i, link) in self.links.iter_mut().enumerate() {
                if enabled & (0x800 << (i * 4)) == 0 {
                    continue;
                }
                let (ee, iop) = if i == 0 {
                    link.send_to_ee(mem)?
                } else {
                    link.send_to_iop(mem)?
                };
                if ee {
                    self.dma_stat |= 1 << (5 + i);
                }
                if iop {
                    done |= 1 << (2 + i);
                }
            }
        }
        Ok(done)
    }

    fn gif_word(mem: &crate::memory::Memory, address: u32) -> Result<u128, String> {
        let addr = match address {
            0..=0x01ff_ffff => address,
            0x8000_0000..=0xffff_ffff => 0x7000_0000 | (address & 0x3fff),
            _ => return Err(format!("GIF DMA outside RAM at {address:#010x}")),
        };
        Ok(u128::from_le_bytes(mem.read(addr)?))
    }

    fn gif_chain(&mut self, mem: &crate::memory::Memory) -> Result<(), String> {
        let tag = Self::gif_word(mem, self.gif_tag)? as u64;
        let id = (tag >> 28) & 7;
        let addr = (tag >> 32) as u32 & !15;
        let inline = self.gif_tag.wrapping_add(16);
        self.gif_count = tag as u32 & 0xffff;
        self.gif_ctrl = (self.gif_ctrl & 0xffff) | (tag as u32 & 0xffff0000);
        self.gif_end = matches!(id, 0 | 7) || (tag & (1 << 31) != 0 && self.gif_ctrl & 0x80 != 0);
        (self.gif_addr, self.gif_tag) = match id {
            0 | 3 => (addr, inline),                                     // REFE, REF
            1 | 7 => (inline, inline.wrapping_add(16 * self.gif_count)), // CNT, END
            2 => (inline, addr),                                         // NEXT
            _ => return Err(format!("unsupported GIF DMA tag {id}")),
        };
        Ok(())
    }
    pub fn dma_condition(&self) -> bool {
        let selected = self.dma_config[0] & 0x3ff;
        self.dma_stat & selected == selected
    }
    pub fn pending(&self) -> (bool, bool) {
        (
            self.status & self.mask != 0,
            self.dma_stat & (self.dma_stat >> 16) & (D2_DONE | 2 | 0x60 | 0x300) != 0,
        )
    }

    // Model the two RDRAM devices queried during boot. No bus latency.
    fn rdram_reply(&mut self) -> u32 {
        if self.mch_command & 0x3c0 != 0 {
            return 0;
        }
        match (self.mch_command >> 16) & 0xfff {
            0x21 if self.devices < 2 => {
                self.devices += 1;
                0x1f
            }
            0x23 => 0x0d0d,
            0x24 => 0x90,
            0x40 => self.mch_command & 31,
            _ => 0,
        }
    }

    pub fn vif_fifo(&mut self, p: u32, q: u128) -> Result<(), String> {
        let vif = &mut self.vif[((p >> 12) & 1) as usize];
        for i in 0..4 {
            let cmd = (q >> (32 * i)) as u32;
            match cmd >> 24 {
                0 => (),
                1 => vif[0] = cmd & 0xffff,
                5 => vif[1] = cmd & 3,
                _ => return Err(format!("unsupported VIF command {cmd:#010x}")),
            }
        }
        Ok(())
    }

    pub fn read(&mut self, p: u32) -> Result<u32, String> {
        let bad = || format!("unsupported MMIO read at {p:#010x}");
        Ok(match p {
            0x1000_0000..=0x1000_1830 => self.timers[((p >> 11) & 3) as usize]
                .read(p & 0x7ff)
                .ok_or_else(bad)?,
            0x10003840 | 0x10003c40 => self.vif[((p >> 10) & 1) as usize][0],
            0x10003850 | 0x10003c50 => self.vif[((p >> 10) & 1) as usize][1],
            0x1000f200 | 0x1000f210 | 0x1000f220 | 0x1000f230 => self.sif[((p >> 4) & 3) as usize],
            0x1000_d000..=0x1000_d480 => {
                let channel = &self.spr[(p >> 10 & 1) as usize];
                match p & 0x3ff {
                    0 => channel.ctrl,
                    0x10 => channel.addr,
                    0x20 => channel.count,
                    0x80 => channel.scratch,
                    _ => return Err(bad()),
                }
            }
            0x1000_3020 => {
                if self.gif_ctrl & DMA_START != 0 {
                    3 << 10
                } else {
                    0
                }
            }
            0x1000_3c00 => (self.vif1.reverse as u32) << 23,
            0x1000_9000 => self.vif1.ctrl,
            0x1000_9010 => self.vif1.addr,
            0x1000_9020 => self.vif1.count,
            0x1000_a000 => self.gif_ctrl,
            0x1000_a010 => self.gif_addr,
            0x1000_a020 => self.gif_count,
            0x1000c000..=0x1000c030 | 0x1000c400..=0x1000c430 if p & 15 == 0 => {
                self.links[(p >> 10 & 1) as usize].ee[(p >> 4 & 3) as usize]
            }
            0x1000a030 => self.gif_tag,
            0x1000a040 | 0x1000a050 => self.gif_stack[(p >> 4 & 1) as usize],
            0x1000e020 | 0x1000e030 | 0x1000e040 | 0x1000e050 => {
                self.dma_config[((p - 0x1000e020) >> 4) as usize]
            }
            0x1000_e000 => self.dma_ctrl,
            0x1000_e010 => self.dma_stat,
            0x1000_f000 => self.status,
            0x1000_f010 => self.mask,
            0x1000_f430 => 0,
            0x1000_f440 => self.rdram_reply(),
            0x1000_f520 => self.dma_enable,
            _ => return Err(bad()),
        })
    }

    pub fn write(&mut self, p: u32, value: u32) -> Result<(), String> {
        match p {
            0x1000_0000..=0x1000_1830 => {
                self.timers[((p >> 11) & 3) as usize].write(p & 0x7ff, value as u16)?
            }
            0x10003810 | 0x10003c10 if value == 1 => {
                self.vif[((p >> 10) & 1) as usize] = [0; 2];
                if p == 0x10003c10 {
                    self.vif1.direct = 0;
                    self.vif1.reverse = false;
                }
            }
            0x1000f200 => self.sif[0] = value,
            0x1000f220 => self.sif[2] |= value,
            0x1000f230 => self.sif[3] &= !value,
            0x1000_d000..=0x1000_d480 => {
                let channel = &mut self.spr[(p >> 10 & 1) as usize];
                match p & 0x3ff {
                    0 if value & DMA_START == 0 || value & 0xc == 0 => channel.ctrl = value,
                    0x10 => channel.addr = value & 0x7fff_fff0,
                    0x20 => channel.count = value & 0xffff,
                    0x80 => channel.scratch = value & 0x3ff0,
                    _ => {
                        return Err(format!(
                            "unsupported scratchpad DMA write {p:#010x}={value:#x}"
                        ));
                    }
                }
            }
            0x1000_3c00 => self.vif1.reverse = value & (1 << 23) != 0,
            0x1000_9000 if value & DMA_START == 0 || value & 0xc == 0 => self.vif1.ctrl = value,
            0x1000_9010 => self.vif1.addr = value & !15,
            0x1000_9020 => self.vif1.count = value & 65535,
            0x1000_a000 => {
                if value & DMA_START != 0 && value & 0x48 != 0 {
                    return Err("unsupported GIF DMA mode".into());
                }
                self.gif_ctrl = value;
                self.gif_end = value & 4 == 0;
            }
            0x1000_a010 => self.gif_addr = value & !15,
            0x1000_a020 => self.gif_count = value & 0xffff,
            0x1000c000..=0x1000c030 | 0x1000c400..=0x1000c430 if p & 15 == 0 => {
                let index = (p >> 4 & 3) as usize;
                self.links[(p >> 10 & 1) as usize].ee[index] = match index {
                    0 => value,
                    2 => value & 65535,
                    _ => value & !15,
                };
            }
            0x1000a080 if value == 0 => (),
            0x1000a030 => self.gif_tag = value & !15,
            0x1000a040 | 0x1000a050 => self.gif_stack[(p >> 4 & 1) as usize] = value & !15,
            0x1000e020 | 0x1000e030 | 0x1000e040 | 0x1000e050 => {
                self.dma_config[((p - 0x1000e020) >> 4) as usize] = value
            }
            0x1000_e000 => self.dma_ctrl = value,
            0x1000_e010 => {
                self.dma_stat &= !(value & 0xffff);
                self.dma_stat ^= value & 0x63ff_0000;
            }
            0x1000_f000 => self.status &= !value,
            0x1000_f010 => self.mask ^= value & 0x7fff,
            0x1000_f180 => {
                if self.console.len() >= UART_LIMIT {
                    return Err("console capture limit reached".into());
                }
                self.console.push(value as u8);
            }
            0x1000_f430 => {
                if (value >> 16) & 0xfff == 0x21
                    && value & 0x3c0 == 0x40
                    && self.mch_data & 0x80 == 0
                {
                    self.devices = 0;
                }
                self.mch_command = value;
            }
            0x1000_f440 => self.mch_data = value,
            0x1000_f590 => self.dma_enable = value,
            _ => {
                return Err(format!(
                    "unsupported MMIO write at {p:#010x} value={value:#010x}"
                ));
            }
        }
        Ok(())
    }
}

impl Machine {
    pub(super) fn tick_devices(&mut self) -> Result<(), String> {
        self.cop0.tick();
        let io = &mut self.io;
        if self.gs.tick() {
            io.status |= 1 << 2;
            if let Some(iop) = &mut self.iop {
                iop.vblank(true);
            }
        } else if self.gs.blank_ended() {
            io.status |= 1 << 3;
            if let Some(iop) = &mut self.iop {
                iop.vblank(false);
            }
        }
        for (i, t) in io.timers.iter_mut().enumerate() {
            if t.tick() {
                io.status |= 1 << (9 + i);
            }
        }
        if io.dma_ctrl & 1 == 0 || io.dma_enable & 0x10000 != 0 {
            return Ok(());
        }
        if io.vif1.tick(&mut self.mem, &mut self.gs)? {
            io.dma_stat |= 2;
        }
        for (i, channel) in io.spr.iter_mut().enumerate() {
            if channel.tick(&mut self.mem, i == 1)? {
                io.dma_stat |= 1 << (8 + i);
            }
        }
        if io.gif_ctrl & DMA_START == 0 {
            return Ok(());
        }
        // Transfer at most one quadword per tick so a guest cannot bypass the budget.
        if io.gif_count > 0 {
            self.gs.push(Io::gif_word(&self.mem, io.gif_addr)?)?;
            io.gif_addr = io.gif_addr.wrapping_add(16);
            io.gif_count -= 1;
        } else if !io.gif_end {
            io.gif_chain(&self.mem)?;
        }
        if io.gif_count == 0 && io.gif_end {
            io.gif_ctrl &= !DMA_START;
            io.dma_stat |= D2_DONE;
        }
        Ok(())
    }
}
