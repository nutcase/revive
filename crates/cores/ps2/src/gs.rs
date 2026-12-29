//! GIF PATH3, PACKED, REGLIST, IMAGE and a single RGB debug surface. No VRAM scanout.
/// Initial dimensions before a guest configures DISPLAY1.
pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 240;
pub(super) const BLANK_END: u32 = 22 * 18743;
pub(super) const FIELD_TICKS: u32 = 4_920_115;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Graphics {
    state: GsState,
    #[serde(skip)]
    pub busdir: bool,
    #[serde(skip)]
    pub frame: [u64; 2],
    #[serde(skip)]
    pub strip: Vec<Vertex>,
    #[serde(with = "crate::state::bytes")]
    pub pixels: Vec<u8>,
    pub field_ticks: u32,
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

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct GsState {
    #[serde(skip)]
    blend: [u64; 2],
    imr: u64,
    format: u8,
    registers: u64,
    count: u8,
    index: u8,
    prim: u64,
    tex0: u64,
    alpha: u8,
    uv: (i32, i32),
    uv0: (i32, i32),
    upload: u64,
    extent: u64,
    cursor: usize,
    end: usize,
    #[serde(with = "crate::state::bytes")]
    vram: Vec<u8>,
}
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) struct Vertex {
    x: i32,
    y: i32,
    uv: (i32, i32),
    color: [u8; 4],
}

impl GsState {
    #[inline(always)]
    fn shade(&self, dst: &mut [u8], color: [u8; 4], u: i32, v: i32) {
        let tex = if self.prim & 16 != 0 {
            self.sample(u, v)
        } else {
            [128; 4]
        };
        let alpha = if self.prim & 0x40 != 0 {
            (tex[3] as i32 * color[3] as i32 / 128).min(255)
        } else {
            128
        };
        if alpha == 0 {
            return;
        }
        let blend = self.blend[((self.prim >> 9) & 1) as usize];
        if color[..3] == [128; 3] && (self.prim & 0x40 == 0 || (alpha == 128 && blend != 0x48)) {
            dst.copy_from_slice(&tex[..3]);
            return;
        }
        for c in 0..3 {
            let src = (tex[c] as i32 * color[c] as i32 / 128).min(255);
            let old = dst[c] as i32;
            dst[c] = if self.prim & 0x40 == 0 {
                src as u8
            } else if blend == 0x48 {
                (old + ((src * alpha) >> 7)).min(255) as u8
            } else {
                (old + (((src - old) * alpha) >> 7)).clamp(0, 255) as u8
            };
        }
    }
    // Linear RGB and indexed 4/8-bit textures with CSM1 palettes.
    #[inline(always)]
    fn sample(&self, u: i32, v: i32) -> [u8; 4] {
        let tex = self.tex0;
        let base = (tex & 0x3fff) as usize * 256;
        let stride = (((tex >> 14) & 63) as usize * 64).max(1 << ((tex >> 26) & 15).min(6));
        let u = (u as usize) & ((1 << ((tex >> 26) & 15)) - 1);
        let v = (v as usize) & ((1 << ((tex >> 30) & 15)) - 1);
        if matches!((tex >> 20) & 63, 0 | 1) {
            let offset = base + 4 * (v * stride + u);
            let mut color: [u8; 4] = self
                .vram
                .get(offset..offset + 4)
                .map_or([0; 4], |p| p.try_into().unwrap());
            if tex & (1 << 20) != 0 || tex & (1 << 34) == 0 {
                color[3] = 128;
            }
            return color;
        }
        let pos = v * stride + u;
        let index = match (tex >> 20) & 63 {
            0x14 | 0x24 | 0x2c => {
                let (offset, shift) = match (tex >> 20) & 63 {
                    0x14 => (pos / 2, (pos & 1) * 4),
                    0x24 => (pos * 4 + 3, 0),
                    _ => (pos * 4 + 3, 4),
                };
                let pixel = self.vram.get(base + offset).copied().unwrap_or(0);
                (((tex >> 56) & 15) as usize) * 16 + (((pixel >> shift) & 15) as usize)
            }
            _ => self.vram.get(base + pos).copied().unwrap_or(0) as usize,
        };
        // Approximate the CSM1 palette cache. An 8-bit load swaps entry
        // bits 3 and 4, including when CLD=0 reuses it for a 4-bit texture.
        let entry = if (tex >> 20) & 63 == 0x13 || (tex >> 61) == 0 {
            (index & !24) | ((index & 8) << 1) | ((index & 16) >> 1)
        } else {
            index
        };
        let offset = ((tex >> 37) & 0x3fff) as usize * 256 + 4 * entry;
        self.vram
            .get(offset..offset + 4)
            .map_or([0; 4], |p| p.try_into().unwrap())
    }
}
impl Graphics {
    pub fn blend(&self) -> [u64; 2] {
        self.state.blend
    }
    pub fn set_blend(&mut self, value: [u64; 2]) {
        self.state.blend = value;
    }
    pub fn valid(&self) -> bool {
        self.strip.len() <= 2
            && self.strip.iter().all(|v| {
                (-65535..=65535).contains(&v.x)
                    && (-65535..=65535).contains(&v.y)
                    && (0..16384).contains(&v.uv.0)
                    && (0..16384).contains(&v.uv.1)
            })
            && (1..=2048).contains(&self.width)
            && self.pixels.len().is_multiple_of(self.width * 3)
            && (1..=2048).contains(&(self.pixels.len() / self.width / 3))
            && self.field_ticks < FIELD_TICKS
            && self.state.index < 16
            && self.state.count <= 16
            && self.state.cursor <= self.state.end
            && self.state.end <= self.state.vram.len()
            && self.state.vram.len() <= 4 * 1024 * 1024
            && self.scissor.iter().all(|&v| (0..=2047).contains(&v))
    }

    pub fn new() -> Self {
        Self {
            state: GsState::default(),
            busdir: false,
            frame: [0; 2],
            strip: Vec::new(),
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
        if self.field_ticks < FIELD_TICKS {
            return false;
        }
        self.field_ticks = 0;
        self.csr ^= 1 << 13;
        self.csr |= 8;
        if self.dirty && self.remaining == 0 && self.display[0] & 3 != 0 {
            self.frames += 1;
            self.dirty = false;
        }
        true
    }

    pub fn blank_ended(&self) -> bool {
        self.field_ticks == BLANK_END
    }

    pub fn reset_fifo(&mut self) {
        self.remaining = 0;
    }
    pub fn read(&self, p: u32, size: usize) -> Result<u64, String> {
        match p {
            0x12001010 => Ok(self.state.imr),
            0x12001000 => Ok((0x551b4000 | self.csr) as u64),
            0x12001004 if size == 4 => Ok(0),
            _ => Err(format!("unsupported GS read {p:#010x}")),
        }
    }
    pub fn write(&mut self, p: u32, data: u64, size: usize) -> Result<(), String> {
        match p {
            0x12001040 => self.busdir = data & 1 != 0,
            0x12001004 if size == 4 => (),
            0x12001010 => self.state.imr = (data & 0x1f00) | 0x6000,
            0x12001000 => {
                self.csr &= !(data as u32 & 31);
                if data & 512 != 0 {
                    *self = Self::new();
                }
            }
            0x12000000..=0x120000e0 if p & 15 == 0 && size == 8 => {
                if matches!(p, 0x12000080 | 0x120000a0) {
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
    pub fn read_image(&mut self) -> Result<[u8; 16], String> {
        let st = &mut self.state;
        let n = (st.end - st.cursor).min(16);
        if n == 0 {
            return Err("excess GS readback".into());
        }
        let mut word = [0; 16];
        if (st.upload >> 24) & 63 == 1 {
            for byte in &mut word {
                if st.cursor >= st.end {
                    break;
                }
                *byte = st.vram[st.cursor];
                st.cursor += 1;
                if st.cursor & 3 == 3 && st.cursor < st.end {
                    st.cursor += 1;
                }
            }
            return Ok(word);
        }
        word[..n].copy_from_slice(&st.vram[st.cursor..st.cursor + n]);
        st.cursor += n;
        Ok(word)
    }

    pub fn push(&mut self, word: u128) -> Result<(), String> {
        if self.remaining == 0 {
            let loops = word as u16 & 0x7fff;
            if loops == 0 {
                return Ok(());
            }
            self.state.format = ((word >> 58) & 3) as u8;
            let regs = ((word >> 60) & 15) as u8;
            self.state.count = if regs == 0 { 16 } else { regs };
            self.state.index = 0;
            self.state.registers = (word >> 64) as u64;
            match self.state.format {
                0 => {
                    if word & (1 << 46) != 0 {
                        self.prim(((word >> 47) & 0x7ff) as u64)?;
                    }
                }
                1 if (0..self.state.count)
                    .all(|i| (self.state.registers >> (i * 4)) & 15 != 14) => {}
                2 if self.state.cursor < self.state.end => (),
                _ => return Err(format!("unsupported GIF tag {word:#034x}")),
            }
            self.remaining = loops;
            return Ok(());
        }
        match self.state.format {
            1 => {
                for data in [word as u64, (word >> 64) as u64] {
                    let reg = (self.state.registers >> (self.state.index * 4)) as u8 & 15;
                    if reg != 15 {
                        self.register(reg, data)?;
                    }
                    self.state.index += 1;
                    if self.state.index == self.state.count {
                        self.state.index = 0;
                        self.remaining -= 1;
                        if self.remaining == 0 {
                            break;
                        }
                    }
                }
            }
            2 => {
                let st = &mut self.state;
                let format = (st.upload >> 56) & 63;
                let packed = matches!(format, 0x24 | 0x2c);
                let n = (st.end - st.cursor).min(if packed { 128 } else { 16 });
                if n == 0 {
                    return Err("excess GS image data".into());
                }
                if format == 1 {
                    // PSMCT24 consumes RGB triples across qword boundaries, but
                    // the upper byte belongs to the independent high textures.
                    for byte in word.to_le_bytes() {
                        if st.cursor == st.end {
                            break;
                        }
                        st.vram[st.cursor] = byte;
                        st.cursor += 1;
                        if st.cursor & 3 == 3 && st.cursor < st.end {
                            st.cursor += 1;
                        }
                    }
                    self.remaining -= 1;
                    return Ok(());
                }
                if packed {
                    // PSMT4HL / PSMT4HH target one nibble of the alpha byte.
                    let shift = if format == 0x24 { 0 } else { 4 };
                    for (i, pixel) in st.vram[st.cursor..st.cursor + n]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .enumerate()
                    {
                        let nibble = ((word >> (i * 4)) as u8) & 15;
                        pixel[3] = (pixel[3] & !(15 << shift)) | (nibble << shift);
                    }
                } else {
                    st.vram[st.cursor..st.cursor + n].copy_from_slice(&word.to_le_bytes()[..n]);
                }
                st.cursor += n;
                self.remaining -= 1;
            }
            _ => {
                let reg = (self.state.registers >> (self.state.index * 4)) as u8 & 15;
                match reg {
                    0 => self.prim(word as u64 & 0x7ff)?,
                    1 => self.register(
                        1,
                        (0..4).fold(0, |v, i| v | (((word >> (32 * i)) as u64 & 255) << (8 * i))),
                    )?,
                    3 => {
                        self.register(3, word as u64 & 0x3fff | ((word >> 16) as u64 & 0x3fff0000))?
                    }
                    4 | 5 | 12 | 13 => {
                        let xyz = word as u64 & 65535 | ((word >> 16) as u64 & 0xffff0000);
                        self.register(
                            if reg >= 12 || word & (1 << 111) != 0 {
                                13
                            } else {
                                5
                            },
                            xyz,
                        )?;
                    }
                    14 => self.register((word >> 64) as u8, word as u64)?,
                    15 => (),
                    _ => return Err(format!("unsupported PACKED register {reg:x}")),
                }
                self.state.index += 1;
                if self.state.index == self.state.count {
                    self.state.index = 0;
                    self.remaining -= 1;
                }
            }
        }
        Ok(())
    }
    fn register(&mut self, reg: u8, data: u64) -> Result<(), String> {
        match reg {
            0 => self.prim(data & 0x7ff)?,
            1 => {
                self.color = [data as u8, (data >> 8) as u8, (data >> 16) as u8];
                self.state.alpha = (data >> 24) as u8;
            }
            3 => self.state.uv = ((data & 0x3fff) as i32, ((data >> 16) & 0x3fff) as i32),
            6 if matches!((data >> 20) & 63, 0 | 1)
                || matches!((data >> 20) & 63, 0x13 | 0x14 | 0x24 | 0x2c)
                    && (data >> 51) & 15 <= 1 =>
            {
                self.state.tex0 = data
            }
            4 | 5 | 12 | 13 if self.state.prim & 7 == 4 => self.vertex(data, reg < 12),
            4 | 5 | 12 | 13 if self.sprite => {
                let x = (data as u16 as i32) - self.offset.0;
                let y = ((data >> 16) as u16 as i32) - self.offset.1;
                if let Some((x0, y0)) = self.first.take() {
                    if reg < 12 {
                        self.rectangle(x0, y0, x, y);
                    }
                } else {
                    self.state.uv0 = self.state.uv;
                    self.first = Some((x, y));
                }
            }
            0x18 => self.offset = (data as u16 as i32, (data >> 32) as u16 as i32),
            0x40 => self.scissor = std::array::from_fn(|i| ((data >> (16 * i)) & 0x7ff) as i32),
            0x16 => {
                let mask = (63 << 20) | (0x7ffffffu64 << 37);
                self.state.tex0 = (self.state.tex0 & !mask) | (data & mask);
            }
            // The debug surface approximates one target. Context 2 setup,
            // depth, dithering and filter settings do not affect it.
            7
            | 0x17
            | 0x34..=0x37
            | 0x19
            | 0x41
            | 0x44
            | 0x46
            | 0x3b
            | 0x3f
            | 8
            | 9
            | 0x14
            | 0x15 => (),
            0x22 | 0x45 | 0x49..=0x4b if data == 0 => (),
            0x42 | 0x43 => self.state.blend[(reg & 1) as usize] = data,
            0x4c | 0x4d if (data >> 24) & 63 <= 1 => self.frame[(reg & 1) as usize] = data,
            0x4e | 0x4f if data >> 32 <= 1 && matches!((data >> 24) & 15, 0 | 1 | 2 | 10) => (),
            0x47 | 0x48 if data >> 19 == 0 => (),
            0x50 => self.state.upload = data,
            0x51 if data == 0 => (),
            0x52 => self.state.extent = data,
            0x53 if data == 2 => {
                let st = &mut self.state;
                let src = (st.upload as usize & 0x3fff) * 256;
                let dst = ((st.upload >> 32) as usize & 0x3fff) * 256;
                let n = 4 * (st.extent as usize & 4095) * ((st.extent >> 32) as usize & 4095);
                if (st.upload >> 24) & 0x3f != 0
                    || (st.upload >> 56) & 0x3f != 0
                    || src.max(dst) + n > 4194304
                {
                    return Err(format!(
                        "unsupported GS copy {:#x} {:#x}",
                        st.upload, st.extent
                    ));
                }
                st.vram.resize(st.vram.len().max(src.max(dst) + n), 0);
                st.vram.copy_within(src..src + n, dst);
            }
            0x53 if data <= 1 => {
                let st = &mut self.state;
                let buffer = if data == 0 {
                    st.upload >> 32
                } else {
                    st.upload
                };
                let size = match (buffer >> 24) & 63 {
                    0 => 4,
                    0x24 | 0x2c if data == 0 => 4,
                    0x14 => 0,
                    0x13 => 1,
                    2 | 10 => 2,
                    1 => 4,
                    format => {
                        return Err(format!(
                            "unsupported GS transfer {data} format {format:#x}, buffer {buffer:#x}, extent {:#x}",
                            st.extent
                        ));
                    }
                };
                st.cursor = (buffer & 0x3fff) as usize * 256;
                let pixels = (st.extent as usize & 4095) * ((st.extent >> 32) as usize & 4095);
                st.end = st.cursor
                    + if size == 0 {
                        pixels.div_ceil(2)
                    } else {
                        size * pixels
                    };
                if st.end > 4 * 1024 * 1024 {
                    return Err("GS upload exceeds VRAM".into());
                }
                if st.end > st.vram.len() {
                    st.vram.resize(st.end, 0);
                }
            }
            0x1a if data == 1 => (),
            0x61 => self.csr |= 2,
            0x7f => (), // NOP
            reg => return Err(format!("unsupported GS write {reg:#04x} ({data:#018x})")),
        }
        Ok(())
    }

    fn prim(&mut self, value: u64) -> Result<(), String> {
        if !matches!(value & !0x248, 0 | 6 | 0x116 | 4 | 0x114) {
            return Err(format!("unsupported GS PRIM {value:#x}"));
        }
        self.strip.clear();
        self.state.prim = value;
        self.sprite = value & 7 == 6;
        self.first = None;
        Ok(())
    }

    fn vertex(&mut self, data: u64, kick: bool) {
        let vertex = Vertex {
            x: data as u16 as i32 - self.offset.0,
            y: (data >> 16) as u16 as i32 - self.offset.1,
            uv: self.state.uv,
            color: [
                self.color[0],
                self.color[1],
                self.color[2],
                self.state.alpha,
            ],
        };
        if self.strip.len() == 2 {
            let a = self.strip[0];
            let b = self.strip[1];
            if kick {
                self.triangle(a, b, vertex);
            }
            self.strip.remove(0);
        }
        self.strip.push(vertex);
    }

    // Fixed-point edge tests with a top-left fill rule. The debug surface
    // has no Z buffer. FST uses affine interpolation of 12.4 UV coordinates.
    fn triangle(&mut self, a: Vertex, mut b: Vertex, mut c: Vertex) {
        let edge = |a: Vertex, b: Vertex, x: i32, y: i32| {
            i64::from(b.x - a.x) * i64::from(y - a.y) - i64::from(b.y - a.y) * i64::from(x - a.x)
        };
        if (self.frame[((self.state.prim >> 9) & 1) as usize] >> 32) & 0xffffff == 0xffffff {
            return;
        }
        let last = c.color;
        let mut area = edge(a, b, c.x, c.y);
        if area == 0 {
            return;
        }
        if area < 0 {
            std::mem::swap(&mut b, &mut c);
            area = -area;
        }
        let inclusive = |p: Vertex, q: Vertex| q.y < p.y || (p.y == q.y && q.x > p.x);
        let [left, right, top, bottom] = self.scissor;
        let x0 = (a.x.min(b.x).min(c.x) >> 4).max(left);
        let x1 = (a.x.max(b.x).max(c.x) >> 4)
            .min(right)
            .min(self.width as i32 - 1);
        let y0 = (a.y.min(b.y).min(c.y) >> 4).max(top);
        let y1 = (a.y.max(b.y).max(c.y) >> 4)
            .min(bottom)
            .min((self.pixels.len() / 3 / self.width) as i32 - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let px = x * 16 + 8;
                let py = y * 16 + 8;
                let w0 = edge(b, c, px, py);
                let w1 = edge(c, a, px, py);
                let w2 = edge(a, b, px, py);
                if w0 < i64::from(!inclusive(b, c))
                    || w1 < i64::from(!inclusive(c, a))
                    || w2 < i64::from(!inclusive(a, b))
                {
                    continue;
                }
                let interp = |s: i32, t: i32, u: i32| {
                    ((w0 * s as i64 + w1 * t as i64 + w2 * u as i64) / area) as i32
                };
                let color = if self.state.prim & 8 == 0 {
                    last
                } else {
                    std::array::from_fn(|i| {
                        interp(a.color[i] as i32, b.color[i] as i32, c.color[i] as i32) as u8
                    })
                };
                let u = interp(a.uv.0, b.uv.0, c.uv.0) >> 4;
                let v = interp(a.uv.1, b.uv.1, c.uv.1) >> 4;
                let pos = 3 * (y as usize * self.width + x as usize);
                self.state
                    .shade(&mut self.pixels[pos..pos + 3], color, u, v);
                self.dirty = true;
            }
        }
    }

    fn rectangle(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        // 12.4 fixed point. Exclude the right/bottom edges; SCISSOR is inclusive.
        let ceil = |v: i32| (v + 7) >> 4;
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
        // A fully transparent textured sprite cannot modify the RGB surface.
        if self.state.prim & 0x50 == 0x50 && self.state.alpha == 0 {
            return;
        }
        for y in y0_px..y1_px {
            let row = y as usize * self.width;
            let range = (row + x0_px as usize) * 3..(row + x1_px as usize) * 3;
            let pixels = self.pixels[range].as_chunks_mut::<3>().0;
            if self.state.prim & 0x10 == 0 {
                let mask = (self.frame[((self.state.prim >> 9) & 1) as usize] >> 32) as u32;
                if mask & 0xffffff == 0 {
                    pixels.fill(self.color);
                }
                // Mirror flat sprites to the active FRAME buffer for local
                // copies and reverse VIF1 transfers. GS memory is linear here.
                let frame = self.frame[((self.state.prim >> 9) & 1) as usize];
                let stride = ((frame >> 16) & 63) as usize * 64;
                if stride != 0 {
                    let base = (frame as usize & 511) * 8192 + y as usize * stride * 4;
                    let start = base + x0_px as usize * 4;
                    let end = base + x1_px as usize * 4;
                    if end <= 4 * 1024 * 1024 {
                        let st = &mut self.state;
                        if end > st.vram.len() {
                            st.vram.resize(end, 0);
                        }
                        let [r, g, b] = self.color;
                        for pixel in st.vram[start..end].as_chunks_mut::<4>().0 {
                            let keep = if frame & (1 << 24) != 0 {
                                mask | 0xff000000
                            } else {
                                mask
                            };
                            let rgba = u32::from_le_bytes([r, g, b, st.alpha]);
                            *pixel = ((u32::from_le_bytes(*pixel) & keep) | (rgba & !keep))
                                .to_le_bytes();
                        }
                    }
                }
                continue;
            }
            if (self.frame[((self.state.prim >> 9) & 1) as usize] >> 32) & 0xffffff == 0xffffff {
                continue;
            }
            let st = &self.state;
            let interp = |p: i32, a: i32, b: i32, u: i32, v: i32| {
                (u + (p * 16 + 8 - a) * (v - u) / (b - a)) >> 4
            };
            let v = interp(y, y0, y1, st.uv0.1, st.uv.1);
            for (x, dst) in (x0_px..x1_px).zip(pixels) {
                let u = interp(x, x0, x1, st.uv0.0, st.uv.0);
                st.shade(
                    dst,
                    [self.color[0], self.color[1], self.color[2], st.alpha],
                    u,
                    v,
                );
            }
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
    fn rgb24_crosses_qwords_preserving_high_texture_nibbles() {
        let mut gs = Graphics::new();
        let mut upload = |format: u64, data: &[u8]| {
            gs.register(0x50, format << 56).unwrap();
            gs.register(0x52, (1 << 32) | 16).unwrap();
            gs.register(0x53, 0).unwrap();
            gs.push((2u128 << 58) | data.len().div_ceil(16) as u128)
                .unwrap();
            for chunk in data.chunks(16) {
                let mut q = [0; 16];
                q[..chunk.len()].copy_from_slice(chunk);
                gs.push(u128::from_le_bytes(q)).unwrap();
            }
        };
        upload(0x24, &[0x21; 8]);
        upload(0x2c, &[0x43; 8]);
        upload(1, &(0..48).collect::<Vec<u8>>());
        assert_eq!(
            &gs.state.vram[20..28],
            &[15, 16, 17, 0x42, 18, 19, 20, 0x31]
        );
        assert_eq!(gs.state.cursor, 64);
        gs.register(0x50, 1 << 24).unwrap();
        gs.register(0x53, 1).unwrap();
        for i in 0..3u8 {
            assert_eq!(
                gs.read_image().unwrap(),
                std::array::from_fn(|j| i * 16 + j as u8)
            );
        }
        assert!(gs.read_image().is_err());
    }

    #[test]
    fn high_nibble_texture_reuses_banked_csm1_palette() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![0; 512];
        gs.state.vram[3] = 0x81;
        gs.state.vram[256 + 16 * 4..256 + 17 * 4].fill(123);
        gs.register(6, (1 << 37) | (1 << 14) | (0x13 << 20) | (1 << 61))
            .unwrap();
        gs.register(0x16, (1 << 37) | (0x2c << 20)).unwrap();
        assert_eq!(gs.state.sample(0, 0), [123; 4]);
        gs.register(0x16, (1 << 37) | (1 << 56) | (0x24 << 20))
            .unwrap();
        gs.state.vram[256 + 9 * 4..256 + 10 * 4].fill(91);
        assert_eq!(gs.state.sample(0, 0), [91; 4]);
    }

    #[test]
    fn packed_strip_shares_edge_without_double_blending() {
        let mut gs = Graphics::new();
        gs.register(0x42, 0x48).unwrap();
        gs.push((0x51 << 64) | (2 << 60) | (0x44 << 47) | (1 << 46) | 4)
            .unwrap();
        for (x, y) in [(0u128, 0u128), (32, 0), (0, 32), (32, 32)] {
            gs.push((64 << 96) | 128).unwrap();
            gs.push(x | (y << 32)).unwrap();
        }
        gs.finish().unwrap();
        assert_eq!(&gs.pixels[..9], &[64, 0, 0, 64, 0, 0, 0, 0, 0]);
        assert_eq!(&gs.pixels[WIDTH * 3..WIDTH * 3 + 6], &[64, 0, 0, 64, 0, 0]);
    }
    #[test]
    fn image_upload_and_reglist_draw_indexed_sprite_with_alpha() {
        let mut gs = Graphics::new();
        let image = (2u128 << 58) | 1;
        // One PSMT8 pixel selects CLUT index 8, stored at CSM1 entry 16.
        gs.register(0x50, 0x13 << 56).unwrap();
        gs.register(0x52, (1 << 32) | 1).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push(image).unwrap();
        gs.push(8).unwrap();
        gs.register(0x50, 1 << 32).unwrap();
        gs.register(0x52, (1 << 32) | 17).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push(image + 4).unwrap();
        for _ in 0..4 {
            gs.push(0).unwrap();
        }
        gs.push(0x40302010).unwrap();
        let tex = (1u128 << 37) | (1 << 34) | (0x13 << 20) | (1 << 14);
        for word in [
            (0x5353106 << 64) | (7 << 60) | (1 << 58) | 1,
            tex | (0x156 << 64),
            0x80808080,
            0,
            0x00100010,
        ] {
            gs.push(word).unwrap();
        }
        gs.finish().unwrap();
        assert_eq!(&gs.pixels[..6], &[8, 16, 24, 0, 0, 0]);
        gs.register(0x50, 0x3fff << 32).unwrap();
        gs.register(0x52, (16 << 32) | 16).unwrap();
        assert!(gs.register(0x53, 0).is_err());
    }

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
