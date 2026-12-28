//! GIF PATH3, PACKED A+D and a single RGB debug surface. No VRAM scanout.
/// Initial dimensions before a guest configures DISPLAY1.
pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 240;

pub(super) struct Graphics {
    pub pixels: Vec<u8>,
    field_ticks: u32,
    csr: u32,
    dirty: bool,
    pub frames: u64,
    display: [u64; 15],
    pub width: usize,
    remaining: u16,
    offset: (i32, i32),
    scissor: [i32; 4],
    color: [u8; 3],
    sprite: bool,
    first: Option<(i32, i32)>,
}

impl Graphics {
    pub fn new() -> Self {
        Self {
            pixels: vec![0; WIDTH * HEIGHT * 3],
            field_ticks: 0,
            csr: 0,
            dirty: false,
            frames: 0,
            display: [0; 15],
            width: WIDTH,
            remaining: 0,
            offset: (0, 0),
            scissor: [0, WIDTH as i32 - 1, 0, HEIGHT as i32 - 1],
            color: [0; 3],
            sprite: false,
            first: None,
        }
    }

    // Approximate NTSC fields using one EE clock per interpreted step.
    pub fn tick(&mut self) -> bool {
        self.field_ticks += 1;
        if self.field_ticks < 4_920_115 {
            return false;
        }
        self.field_ticks = 0;
        self.csr ^= 1 << 13;
        self.csr |= 8;
        if self.dirty && self.remaining == 0 && self.display[0] & 1 != 0 {
            self.frames += 1;
            self.dirty = false;
        }
        true
    }

    pub fn reset_fifo(&mut self) {
        self.remaining = 0;
    }
    pub fn read(&self, p: u32, size: usize) -> Result<u64, String> {
        match p {
            0x12001000 => Ok((0x551b4000 | self.csr) as u64),
            0x12001004 if size == 4 => Ok(0),
            _ => Err(format!("unsupported GS read {p:#010x}")),
        }
    }
    pub fn write(&mut self, p: u32, data: u64, size: usize) -> Result<(), String> {
        match p {
            0x12001004 if size == 4 => (),
            0x12001000 => {
                self.csr &= !(data as u32 & 31);
                if data & 512 != 0 {
                    *self = Self::new();
                }
            }
            0x12000000..=0x120000e0 if p & 15 == 0 && size == 8 => {
                if p == 0x12000080 {
                    let w = (((data >> 32) & 4095) + 1) / (((data >> 23) & 15) + 1);
                    let h = (((data >> 44) & 2047) + 1) / (((data >> 27) & 3) + 1);
                    if w == 0 || h == 0 || w > 2048 {
                        return Err(format!("invalid display size {w}x{h}"));
                    }
                    self.width = w as usize;
                    self.pixels.resize(self.width * h as usize * 3, 0);
                }
                self.display[((p & 255) >> 4) as usize] = data;
            }
            _ => return Err(format!("unsupported GS write {p:#010x}={data:#x}")),
        }
        Ok(())
    }
    pub fn push(&mut self, word: u128) -> Result<(), String> {
        if self.remaining == 0 {
            let loops = word as u16 & 0x7fff;
            if loops == 0 {
                return Ok(());
            }
            // FLG=PACKED, NREG=1, REGS[0]=A+D.
            let format = (word >> 58) & 3;
            let registers = (word >> 60) & 15;
            let first = (word >> 64) & 15;
            if format != 0 || registers != 1 || first != 0xe {
                return Err(format!("unsupported GIF tag {word:#034x}"));
            }
            if word & (1 << 46) != 0 {
                self.prim(((word >> 47) & 0x7ff) as u64)?;
            }
            self.remaining = loops;
            return Ok(());
        }
        self.remaining -= 1;
        let data = word as u64;
        match (word >> 64) as u8 {
            0 => self.prim(data & 0x7ff)?,
            1 => self.color = [data as u8, (data >> 8) as u8, (data >> 16) as u8],
            5 if self.sprite => {
                let x = (data as u16 as i32) - self.offset.0;
                let y = ((data >> 16) as u16 as i32) - self.offset.1;
                if let Some((x0, y0)) = self.first.take() {
                    self.rectangle(x0, y0, x, y);
                } else {
                    self.first = Some((x, y));
                }
            }
            0x18 => self.offset = (data as u16 as i32, (data >> 32) as u16 as i32),
            0x40 => self.scissor = std::array::from_fn(|i| ((data >> (16 * i)) & 0x7ff) as i32),
            // Single PSMCT32 target, depth writes masked, always pass, use PRIM.
            0x4c if data == ((self.width as u64 / 64) << 16) => (),
            0x4e if data >> 32 == 1 => (),
            0x47 if matches!(data, 0 | 0x30000) => (),
            0x1a if data == 1 => (),
            0x7f => (), // NOP
            reg => return Err(format!("unsupported GS write {reg:#04x} ({data:#018x})")),
        }
        Ok(())
    }

    fn prim(&mut self, value: u64) -> Result<(), String> {
        if value != 6 {
            return Err(format!("unsupported GS PRIM {value:#x}"));
        }
        self.sprite = true;
        self.first = None;
        Ok(())
    }

    fn rectangle(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        // 12.4 fixed point. Exclude the right/bottom edges; SCISSOR is inclusive.
        let ceil = |v: i32| (v + 15) >> 4;
        let [left, right, top, bottom] = self.scissor;
        let x0_px = ceil(x0.min(x1)).max(left);
        let x1_px = ceil(x0.max(x1)).min(right + 1).min(self.width as i32);
        let y0_px = ceil(y0.min(y1)).max(top);
        let y1_px = ceil(y0.max(y1))
            .min(bottom + 1)
            .min((self.pixels.len() / 3 / self.width) as i32);
        if x0_px >= x1_px {
            return;
        }
        self.dirty |= y0_px < y1_px;
        for y in y0_px..y1_px {
            let row = y as usize * self.width;
            let range = (row + x0_px as usize) * 3..(row + x1_px as usize) * 3;
            self.pixels[range].as_chunks_mut::<3>().0.fill(self.color);
        }
    }

    pub fn finish(&self) -> Result<(), String> {
        if self.remaining != 0 {
            return Err("incomplete GIF packet at BREAK".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_dimensions_and_field_acknowledgement() {
        let mut gs = Graphics::new();
        let display = (3 << 23) | (2559 << 32) | (447 << 44);
        gs.write(0x12000080, display, 8).unwrap();
        assert_eq!(gs.width, 640);
        assert_eq!(gs.pixels.len(), 640 * 448 * 3);
        assert!(gs.write(0x12000080, 3 << 23, 8).is_err());
        gs.scissor = [0, 639, 0, 447];
        gs.color = [9, 8, 7];
        gs.rectangle(639 * 16, 447 * 16, 641 * 16, 449 * 16);
        assert_eq!(&gs.pixels[gs.pixels.len() - 3..], &[9, 8, 7]);
        gs.field_ticks = 4_920_114;
        assert!(gs.tick());
        assert_eq!(gs.frames, 0);
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 8, 8);
        gs.write(0x12001000, 8, 4).unwrap();
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 8, 0);
        gs.write(0x12000000, 1, 8).unwrap();
        gs.field_ticks = 4_920_114;
        assert!(gs.tick());
        assert_eq!(gs.frames, 1);
    }
}
