//! SPU2 voices and stereo AutoDMA inputs. Each 1 KiB block holds 256 left samples
//! followed by 256 right samples. DMA7 completion drives LIBSD's refill IRQ.
use crate::memory::Memory;
mod reverb;
mod voice;
use voice::Voices;

const START: u32 = 1 << 24;
const RAM_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Spu {
    bus: [u32; 5],
    dma4: [u32; 3],
    // Little-endian 16-bit SPU2 registers and shared sample RAM.
    #[serde(with = "crate::state::bytes")]
    regs: Vec<u8>,
    #[serde(with = "crate::state::bytes")]
    ram: Vec<u8>,
}

impl Spu {
    fn get(&self, off: usize) -> u16 {
        if self.regs.is_empty() {
            return 0;
        }
        u16::from_le_bytes([self.regs[off], self.regs[off + 1]])
    }
    fn set(&mut self, off: usize, v: u16) {
        if self.regs.is_empty() {
            self.regs.resize(2048, 0);
        }
        self.regs[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    // TSA is a 20-bit address in halfwords, high register first.
    fn transfer(&mut self, core: usize, data: &mut [u8], write: bool) {
        let tsa = 0x1a8 + core * 0x400;
        let mut at = (((self.get(tsa) as usize & 15) << 16) | self.get(tsa + 2) as usize) * 2;
        if self.ram.is_empty() {
            self.ram.resize(RAM_BYTES, 0);
        }
        for slice in data.chunks_mut(RAM_BYTES - at) {
            let block = &mut self.ram[at..at + slice.len()];
            if write {
                block.copy_from_slice(slice);
            } else {
                slice.copy_from_slice(block);
            }
            at = (at + slice.len()) % RAM_BYTES;
        }
        self.set(tsa, (at >> 17) as u16);
        self.set(tsa + 2, (at >> 1) as u16);
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Sound {
    #[serde(skip)]
    pub spu: Spu,
    #[serde(skip)]
    pub voices: Voices,
    #[serde(skip)]
    pub stream0: [u32; 2],
    dma: [u32; 3],
    volumes: [u16; 8],
    admas: u16,
    phase: u16,
    position: u32,
    length: u32,
    #[serde(skip)]
    samples: Vec<i16>,
    #[serde(skip)]
    muted: bool,
}

impl Sound {
    pub fn valid(&self) -> bool {
        self.voices.valid()
            && (self.spu.regs.is_empty() || self.spu.regs.len() == 2048)
            && (self.spu.ram.is_empty() || self.spu.ram.len() == RAM_BYTES)
            && self.stream0[0] <= self.stream0[1]
            && self.stream0[1] <= 0x80000
            && (self.stream0 == [0, 0]
                || (self.stream0[0] < self.stream0[1]
                    && self.stream0[1].is_multiple_of(256)
                    && self.spu.dma4[0] <= 0x200000 - self.stream0[1] * 4))
            && self.phase < 768
            && self.position <= self.length
            && self.length <= 0x80000
            && (self.position == self.length || self.dma[0] <= 0x200000 - self.length * 4)
    }

    pub fn read(&mut self, p: u32) -> u32 {
        match p {
            0x1f801500..=0x1f801508 => self.dma[(p as usize >> 2) & 3],
            0x1f9005b0 => self.admas.into(),
            0x1f900788..=0x1f900796 => self.volumes[((p - 0x1f900788) / 2) as usize].into(),
            0x1f80140c => self.spu.bus[3],
            0x1f80141c => self.spu.bus[4],
            0x1f801404 => self.spu.bus[0],
            0x1f801414 => self.spu.bus[1],
            0x1f801014 => self.spu.bus[2],
            0x1f8010c0..=0x1f8010c8 => self.spu.dma4[(p as usize >> 2) & 3],
            0x1f9001ac | 0x1f9005ac => {
                let mut bytes = [0; 2];
                self.spu
                    .transfer(((p >> 10) & 1) as usize, &mut bytes, false);
                u16::from_le_bytes(bytes).into()
            }
            0x1f900344 | 0x1f900744 => 0x80, // transfer ready
            0x1f900000..=0x1f9007ff => self.spu.get((p & 2046) as usize).into(),
            _ => 0,
        }
    }
    pub fn write(&mut self, p: u32, value: u32) -> Result<(), String> {
        match p {
            0x1f801500..=0x1f801508 => {
                if p == 0x1f801500 && self.position < self.length {
                    return Err("SPU2 DMA address changed during transfer".into());
                }
                self.dma[(p as usize >> 2) & 3] = value;
                if p == 0x1f801508 {
                    self.position = 0;
                    self.length = 0;
                    if value & START != 0 && self.admas & 2 != 0 {
                        let bcr = self.dma[1];
                        let n = (bcr >> 16) * (bcr & 65535);
                        if value & 1 == 0
                            || n == 0
                            || n > 0x80000
                            || !n.is_multiple_of(256)
                            || self.dma[0] > 0x200000 - n * 4
                        {
                            return Err("unsupported SPU2 AutoDMA transfer".into());
                        }
                        self.length = n;
                    }
                }
            }
            0x1f9005b0 => self.admas = value as u16,
            0x1f900788..=0x1f900796 => self.volumes[((p - 0x1f900788) / 2) as usize] = value as u16,
            0x1f80140c => self.spu.bus[3] = value,
            0x1f80141c => self.spu.bus[4] = value,
            0x1f801404 => self.spu.bus[0] = value,
            0x1f801414 => self.spu.bus[1] = value,
            0x1f801014 => self.spu.bus[2] = value,
            0x1f8010c0..=0x1f8010c8 => {
                if p == 0x1f8010c0 && self.stream0[0] < self.stream0[1] {
                    return Err("active SPU2 DMA4 address changed".into());
                }
                self.spu.dma4[(p as usize >> 2) & 3] = value;
                if p == 0x1f8010c8 {
                    self.stream0 = [0; 2];
                    if value & START != 0 && self.spu.get(0x1b0) & 1 != 0 {
                        let [a, b, _] = self.spu.dma4;
                        let n = (b >> 16) * (b & 65535);
                        if value & 1 == 0
                            || n == 0
                            || n > 0x80000
                            || !n.is_multiple_of(256)
                            || a > 0x200000 - n * 4
                        {
                            return Err("invalid SPU2 DMA4 stream".into());
                        }
                        self.stream0[1] = n;
                    }
                }
            }
            0x1f9001ac | 0x1f9005ac => self.spu.transfer(
                ((p >> 10) & 1) as usize,
                &mut (value as u16).to_le_bytes(),
                true,
            ),
            0x1f9001a0..=0x1f9001a7 | 0x1f9005a0..=0x1f9005a7 => {
                self.voices
                    .key(&mut self.spu, (p & 2046) as usize, value as u16);
            }
            0x1f9002e0 | 0x1f9002e2 | 0x1f9006e0 | 0x1f9006e2 => {
                self.voices.effects.reverb[((p >> 10) & 1) as usize] = Default::default();
                self.spu.set((p & 2046) as usize, value as u16);
            }
            0x1f900340..=0x1f900343 | 0x1f900740..=0x1f900743 => {
                self.spu.set((p & 2046) as usize, 0)
            }
            0x1f900000..=0x1f9007ff => self.spu.set((p & 2046) as usize, value as u16),
            _ => (),
        }
        Ok(())
    }
    // DMA4 and non-streaming DMA7 transfer linear words. Complete on the
    // following IOP tick, separately from the sample-clocked AutoDMA path.
    pub fn transfer_dma(&mut self, mem: &mut Memory) -> Result<u8, String> {
        let mut done = 0;
        for core in 0..2 {
            let dma = if core == 0 {
                if self.stream0[0] < self.stream0[1] {
                    continue;
                }
                &mut self.spu.dma4
            } else if self.position < self.length {
                continue;
            } else {
                &mut self.dma
            };
            let [addr, count, ctrl] = *dma;
            if ctrl & START == 0 {
                continue;
            }
            let words = (count & 0xffff) as usize
                * if ctrl & 0x200 != 0 {
                    (count >> 16) as usize
                } else {
                    1
                };
            let start = (addr & 0x1f_fffc) as usize;
            if words == 0 || words > (mem.iop_ram.len() - start) / 4 || ctrl & 0x400 != 0 {
                return Err(format!(
                    "unsupported SPU2 DMA {addr:#x} {count:#x} {ctrl:#x}"
                ));
            }
            let end = start + words * 4;
            dma[0] = end as u32;
            dma[2] &= !START;
            self.spu
                .transfer(core, &mut mem.iop_ram[start..end], ctrl & 1 != 0);
            done |= 1 << core;
        }
        Ok(done)
    }
    pub fn quiet_ticks(&self) -> u32 {
        if self.spu.dma4[2] & START != 0 && self.stream0[0] == self.stream0[1]
            || (self.dma[2] & START != 0 && self.position == self.length)
        {
            return 0;
        }
        u32::from(767 - self.phase)
    }

    pub fn advance_idle(&mut self, ticks: u32) {
        self.phase += ticks as u16;
    }

    pub fn tick(&mut self, mem: &Memory) -> Result<bool, String> {
        self.phase += 1;
        if self.phase != 768 {
            return Ok(false);
        }
        self.phase = 0;
        let voices = self.voices.mix(&mut self.spu, &self.volumes);
        let mut pair = [0i16; 2];
        if self.stream0[0] < self.stream0[1] && self.spu.get(0x1b0) & 1 != 0 {
            let pos = self.stream0[0];
            let base = 0x1c000000 + self.spu.dma4[0] + (pos / 256) * 1024 + (pos % 256) * 2;
            for (ch, dst) in pair.iter_mut().enumerate() {
                let sample = i16::from_le_bytes(mem.read(base + ch as u32 * 512)?) as i64;
                let master = i64::from(self.spu.get(0x760 + ch * 2).min(0x3fff));
                let input = i64::from(self.spu.get(0x76c + ch * 2) as i16);
                *dst = ((sample * master * input) >> 29) as i16;
            }
            self.stream0[0] += 1;
        }
        let active = self.position < self.length && self.admas & 2 != 0;
        if active && !self.muted {
            let base =
                0x1c000000 + self.dma[0] + (self.position / 256) * 1024 + (self.position % 256) * 2;
            for (ch, dst) in pair.iter_mut().enumerate() {
                let sample = i16::from_le_bytes(mem.read(base + ch as u32 * 512)?) as i64;
                let master = i64::from(self.volumes[ch].min(0x3fff));
                let input = i64::from(self.volumes[6 + ch] as i16);
                *dst = dst.saturating_add(((sample * master * input) >> 29) as i16);
            }
        }
        if active {
            self.position += 1;
        }
        if !self.muted && self.samples.len() < 96000 {
            for (pcm, sample) in pair.into_iter().zip(voices) {
                self.samples
                    .push((i32::from(pcm) + sample).clamp(-32768, 32767) as i16);
            }
        }
        if active && self.position == self.length {
            self.dma[0] += self.length * 4;
            self.dma[2] &= !START;
            return Ok(true);
        }
        Ok(false)
    }
    pub fn finish_stream0(&mut self) -> bool {
        if self.stream0[1] != 0 && self.stream0[0] == self.stream0[1] {
            self.spu.dma4[0] += self.stream0[1] * 4;
            self.spu.dma4[2] &= !START;
            self.stream0 = [0; 2];
            true
        } else {
            false
        }
    }
    pub fn muted(&self) -> bool {
        self.muted
    }
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.samples.clear();
        }
    }
    pub fn drain(&mut self, out: &mut Vec<i16>) {
        out.clear();
        std::mem::swap(out, &mut self.samples);
    }
}
