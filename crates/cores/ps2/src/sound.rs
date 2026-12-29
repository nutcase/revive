//! SPU2 core 1 AutoDMA input. Each 1 KiB block holds 256 left samples
//! followed by 256 right samples. DMA7 completion drives LIBSD's refill IRQ.
use crate::memory::Memory;

const START: u32 = 1 << 24;
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Sound {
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
        self.phase < 768
            && self.position <= self.length
            && self.length <= 0x80000
            && (self.position == self.length || self.dma[0] <= 0x200000 - self.length * 4)
    }

    pub fn read(&self, p: u32) -> u32 {
        match p {
            0x1f801500..=0x1f801508 => self.dma[(p as usize >> 2) & 3],
            0x1f9005b0 => self.admas.into(),
            0x1f900788..=0x1f900796 => self.volumes[((p - 0x1f900788) / 2) as usize].into(),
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
                    if value & START != 0 {
                        let bcr = self.dma[1];
                        let n = (bcr >> 16) * (bcr & 65535);
                        if self.admas & 2 == 0
                            || value & 1 == 0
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
            _ => (),
        }
        Ok(())
    }
    pub fn tick(&mut self, mem: &Memory) -> Result<bool, String> {
        self.phase += 1;
        if self.phase != 768 {
            return Ok(false);
        }
        self.phase = 0;
        let mut pair = [0; 2];
        let active = self.position < self.length && self.admas & 2 != 0;
        if active && !self.muted {
            let base =
                0x1c000000 + self.dma[0] + (self.position / 256) * 1024 + (self.position % 256) * 2;
            for (ch, dst) in pair.iter_mut().enumerate() {
                let sample = i16::from_le_bytes(mem.read(base + ch as u32 * 512)?) as i64;
                let master = i64::from(self.volumes[ch].min(0x3fff));
                let input = i64::from(self.volumes[6 + ch] as i16);
                *dst = ((sample * master * input) >> 29) as i16;
            }
        }
        if active {
            self.position += 1;
        }
        if !self.muted && self.samples.len() < 96000 {
            self.samples.extend(pair);
        }
        if active && self.position == self.length {
            self.dma[0] += self.length * 4;
            self.dma[2] &= !START;
            return Ok(true);
        }
        Ok(false)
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
