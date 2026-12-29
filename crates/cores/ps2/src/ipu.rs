//! Image Processing Unit and DMA channels 3 and 4.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Ipu {
    dma: [[u32; 4]; 2],
    end: bool,
    idec: Option<u32>,
    #[serde(with = "crate::state::bytes")]
    output: Vec<u8>,
    offset: usize,
    ctrl: u32,
    vq: [u8; 32],
    thresholds: u32,
    bp: u32,
    result: u32,
    fifo: std::collections::VecDeque<u8>,
    iq: [[u8; 16]; 8],
}
impl Ipu {
    pub fn valid(&self) -> bool {
        self.bp < 128
            && self.fifo.len() <= 2 * 1024 * 1024
            && self.fifo.len().is_multiple_of(16)
            && self.output.len() <= 4 * 1024 * 1024
            && self.output.len().is_multiple_of(16)
            && self.offset <= self.output.len()
            && self.offset.is_multiple_of(16)
    }
    pub fn active(&self) -> bool {
        (self.dma[0][0] | self.dma[1][0]) & 256 != 0
    }
    fn peek(&self) -> u32 {
        let mut v = 0u64;
        for i in 0..5 {
            v = v << 8
                | u64::from(
                    self.fifo
                        .get((self.bp / 8) as usize + i)
                        .copied()
                        .unwrap_or(0),
                );
        }
        (v >> (8 - (self.bp & 7))) as u32
    }
    pub fn tick(&mut self, mem: &mut crate::memory::Memory) -> Result<u32, String> {
        let [ch, dest, count, _] = self.dma[0];
        if ch & 256 != 0 && self.offset < self.output.len() && count != 0 {
            mem.write(dest, &self.output[self.offset..self.offset + 16])?;
            self.offset += 16;
            self.dma[0][1] = dest.wrapping_add(16);
            self.dma[0][2] -= 1;
            if self.offset == self.output.len() {
                self.output.clear();
                self.offset = 0;
                self.ctrl = (self.ctrl & 0x7fffffff) | 0xbf00;
            }
            if count == 1 {
                self.dma[0][0] &= !256;
                return Ok(8);
            }
        }
        let [ctrl, a, n, tag] = self.dma[1];
        if ctrl & 256 == 0 || (self.idec.is_none() && self.fifo.len() >= 128) {
            return Ok(0);
        }
        if n == 0 && !self.end {
            let q = crate::io::Io::dma_word(mem, tag)?;
            let kind = (q >> 28) & 7;
            let size = q as u32 & 65535;
            let inline = tag.wrapping_add(16);
            let addr = (q >> 32) as u32 & !15;
            let (src, next) = match kind {
                0 | 3 => (addr, inline),
                1 | 7 => (inline, inline.wrapping_add(size * 16)),
                2 => (inline, addr),
                _ => return Err(format!("IPU DMA tag {kind}")),
            };
            self.end = matches!(kind, 0 | 7) || ctrl & 128 != 0 && q & (1 << 31) != 0;
            self.dma[1] = [ctrl & 65535 | q as u32 & 0xffff0000, src, size, next];
        } else if n != 0 {
            self.push(crate::io::Io::dma_word(mem, a)?)?;
            self.dma[1][1] = a.wrapping_add(16);
            self.dma[1][2] -= 1;
        }
        if self.end && self.dma[1][2] == 0 {
            self.dma[1][0] &= !256;
            self.decode()?;
            return Ok(16);
        }
        Ok(0)
    }
    fn decode(&mut self) -> Result<(), String> {
        if let Some(cmd) = self.idec.take() {
            let (pos, output) = crate::mpeg::intra(
                self.fifo.make_contiguous(),
                self.bp as usize,
                cmd,
                self.ctrl,
                &self.iq,
                self.thresholds,
            )?;
            self.bp = (pos % 128) as u32;
            self.fifo.drain(..pos / 128 * 16);
            self.output = output;
            self.offset = 0;
        }
        Ok(())
    }
    pub fn push(&mut self, q: u128) -> Result<(), String> {
        if self.idec.is_none() && self.fifo.len() >= 128 {
            return Err("IPU input FIFO full".into());
        }
        if self.fifo.len() >= 2 * 1024 * 1024 {
            return Err("IPU slice overflow".into());
        }
        self.fifo.extend(q.to_le_bytes());
        Ok(())
    }
    pub fn read(&self, p: u32) -> Result<u32, String> {
        Ok(match p {
            0x1000b000..=0x1000b030 | 0x1000b400..=0x1000b430 if p & 15 == 0 => {
                self.dma[(p >> 10 & 1) as usize][(p >> 4 & 3) as usize]
            }
            0x10002000 => self.result,
            0x10002010 => self.ctrl | ((self.fifo.len() / 16).min(8)) as u32,
            0x10002020 => self.bp | (((self.fifo.len() / 16).min(8)) as u32) << 8,
            0x10002004 | 0x10002014 | 0x10002024 => 0,
            0x10002030 => self.peek(),
            0x10002034 => u32::from(self.fifo.len() * 8 < self.bp as usize + 32) << 31,
            _ => return Err(format!("unsupported IPU read {p:#010x}")),
        })
    }
    pub fn write(&mut self, p: u32, v: u32) -> Result<(), String> {
        match p {
            0x1000b000..=0x1000b030 | 0x1000b400..=0x1000b430 if p & 15 == 0 => {
                self.dma[(p >> 10 & 1) as usize][(p >> 4 & 3) as usize] = v;
                if p == 0x1000b400 && v & 256 != 0 {
                    self.end = v & 4 == 0;
                }
            }
            0x10002010 => {
                self.ctrl = self.ctrl & 0x8000ffff | v & 0x07f30000;
                if v >> 30 & 1 != 0 {
                    self.ctrl = 0;
                    self.offset = 0;
                    self.output.clear();
                    self.idec = None;
                    self.bp = 0;
                    self.result = 0;
                    self.fifo.clear();
                }
            }
            0x10002000 if v >> 28 == 0 => {
                self.bp = v & 127;
                self.fifo.clear();
            }
            0x10002000 if v >> 28 == 1 => {
                self.ctrl = self.ctrl & 0x7fff0000 | 0x80000000;
                self.idec = Some(v);
                if self.dma[1][0] & 256 == 0 {
                    self.decode()?
                }
            }
            0x10002000 if v >> 28 == 5 && v & 63 == 0 && self.fifo.len() >= 64 => {
                let m = (v >> 27 & 1) as usize;
                for i in 0..64 {
                    self.iq[m * 4 + i / 16][i % 16] = self.fifo.pop_front().unwrap();
                }
            }
            0x10002000 if v >> 28 == 6 && self.fifo.len() >= 32 => {
                for b in &mut self.vq {
                    *b = self.fifo.pop_front().unwrap();
                }
            }
            0x10002000 if v >> 28 == 9 => self.thresholds = v & 0x01ff01ff,
            0x10002000 if v >> 28 == 4 => {
                self.bp += v & 63;
                if self.bp >= 128 {
                    if self.fifo.len() < 16 {
                        return Err("IPU FDEC short".into());
                    }
                    self.fifo.drain(..16);
                    self.bp -= 128;
                }
                self.result = self.peek();
            }
            _ => return Err(format!("unsupported IPU write {p:#010x} value {v:#010x}")),
        }
        Ok(())
    }
}
