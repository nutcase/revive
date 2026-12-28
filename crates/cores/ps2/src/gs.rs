//! GIF PATH3, PACKED A+D and a single RGB debug surface. No VRAM scanout.
pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 240;

pub(super) struct Graphics {
    pub pixels: Vec<u8>,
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
            remaining: 0,
            offset: (0, 0),
            scissor: [0, WIDTH as i32 - 1, 0, HEIGHT as i32 - 1],
            color: [0; 3],
            sprite: false,
            first: None,
        }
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
        let x1_px = ceil(x0.max(x1)).min(right + 1).min(WIDTH as i32);
        let y0_px = ceil(y0.min(y1)).max(top);
        let y1_px = ceil(y0.max(y1)).min(bottom + 1).min(HEIGHT as i32);
        if x0_px >= x1_px {
            return;
        }
        for y in y0_px..y1_px {
            let row = y as usize * WIDTH;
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
