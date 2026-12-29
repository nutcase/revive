//! GIF paths, linear GS memory and RGB scanout.
/// Initial dimensions before a guest configures DISPLAY1.
pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 240;
pub(super) const BLANK_END: u32 = 22 * 18743;
pub(super) const FIELD_TICKS: u32 = 4_920_115;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Graphics {
    pub state: GsState,
    #[serde(skip)]
    pub busdir: bool,
    #[serde(skip)]
    pub frame: [u64; 2],
    #[serde(skip)]
    pub strip: Vec<Vertex>,
    #[serde(skip)]
    pub trxpos: u64,
    #[serde(skip)]
    pub scan: bool,
    #[serde(skip)]
    pub stq: [u32; 3],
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
pub(super) struct GsState {
    #[serde(skip)]
    blend: [u64; 2],
    #[serde(skip)]
    pub pitches: std::collections::BTreeMap<u16, u16>,
    #[serde(skip)]
    pub tex1: u64,
    #[serde(skip)]
    pub depth: Depth,
    #[serde(skip)]
    pub clamp: [u64; 2],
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
    #[serde(skip)]
    pub stq: [u32; 3],
    #[serde(skip)]
    pub z: u32,
    color: [u8; 4],
}

// Z storage has a different page layout from color. Keep a separate
// linear address space until all GS formats share a tiled memory model.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Depth {
    test: [u32; 2],
    buffer: [u64; 2],
    #[serde(with = "crate::state::bytes")]
    data: Vec<u8>,
}
impl Depth {
    // None rejects the fragment. On a pass, defer the optional write
    // until after the alpha test.
    fn check(&self, ctx: usize, pos: usize, z: u32) -> Option<Option<(usize, u32)>> {
        let test = self.test[ctx];
        if test & (1 << 16) == 0 {
            return Some(None);
        }
        let buf = self.buffer[ctx];
        let z = z & match buf >> 24 & 15 {
            1 => 0xffffff,
            2 | 10 => 0xffff,
            _ => u32::MAX,
        };
        let at = (((buf as usize & 511) * 2048 + pos) & 0xfffff) * 4;
        let old = self
            .data
            .get(at..at + 4)
            .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
        match test >> 17 & 3 {
            0 => return None,
            2 if z < old => return None,
            3 if z <= old => return None,
            _ => (),
        }
        Some((buf >> 32 == 0).then_some((at, z)))
    }
    fn store(&mut self, write: Option<(usize, u32)>) {
        if let Some((at, z)) = write {
            if self.data.len() < at + 4 {
                self.data.resize((at + 4).next_multiple_of(8192), 0)
            }
            self.data[at..at + 4].copy_from_slice(&z.to_le_bytes());
        }
    }
}
// Resolve an indexed texel into the linear PSMCT32 upload that filled
// its page. The two formats share physical 256-byte blocks and columns.
// See GS User Manual section 8.3, page and column layouts.
fn indexed_word(x: usize, y: usize, pitch: usize, four: bool) -> (usize, usize) {
    let page = (y >> if four { 7 } else { 6 }) * (pitch / 128).max(1) + (x >> 7);
    let (bx, by) = if four {
        (y >> 4 & 7, x >> 5 & 3)
    } else {
        (x >> 4 & 7, y >> 4 & 3)
    };
    let col = (y >> 2) & 3;
    let word_x = (x & 7) ^ (((y >> 1 ^ col) & 1) << 2);
    let word_y = col * 2 + (y & 1);
    let page_stride = pitch.max(128) / 2;
    let at = (page / (page_stride / 64) * 32 + by * 8 + word_y) * page_stride
        + page % (page_stride / 64) * 64
        + bx * 8
        + word_x;
    let shift = if four {
        (x >> 3 & 3) * 8 + (y >> 1 & 1) * 4
    } else {
        (x >> 3 & 1) * 16 + (y >> 1 & 1) * 8
    };
    (at * 4 + shift / 8, shift % 8)
}
impl GsState {
    fn texture(&self) -> u64 {
        if self.prim & 512 != 0 {
            self.tex1
        } else {
            self.tex0
        }
    }
    #[inline(always)]
    fn draw(
        &mut self,
        target: Option<(usize, usize, u32)>,
        (x, y, z): (usize, usize, u32),
        dst: &mut [u8],
        color: [u8; 4],
        u: i32,
        v: i32,
    ) {
        if let Some((base, stride, mask)) = target {
            let ctx = (self.prim >> 9 & 1) as usize;
            let Some(write) = self.depth.check(ctx, y * stride + x, z) else {
                return;
            };
            let at = base + (y * stride + x) * 4;
            dst.copy_from_slice(&self.vram[at..at + 3]);
            let alpha = self.shade(dst, color, u, v);
            let m = (mask >> 24) as u8;
            if let Some(alpha) = alpha {
                self.depth.store(write);
                self.vram[at + 3] = self.vram[at + 3] & m | alpha & !m;
            }
            for (ch, c) in dst.iter().enumerate() {
                let old = &mut self.vram[at + ch];
                let m = (mask >> (ch * 8)) as u8;
                *old = (*old & m) | (*c & !m);
            }
        } else {
            self.shade(dst, color, u, v);
        }
    }
    #[inline(always)]
    fn shade(&self, dst: &mut [u8], color: [u8; 4], u: i32, v: i32) -> Option<u8> {
        let tex = if self.prim & 16 != 0 {
            self.sample(u, v)
        } else {
            [128; 4]
        };
        let out_alpha = (tex[3] as i32 * color[3] as i32 / 128).min(255);
        let test = self.depth.test[(self.prim >> 9 & 1) as usize];
        if test & 1 != 0 {
            let reference = (test >> 4 & 255) as i32;
            let pass = match test >> 1 & 7 {
                0 => false,
                1 => true,
                2 => out_alpha < reference,
                3 => out_alpha <= reference,
                4 => out_alpha == reference,
                5 => out_alpha >= reference,
                6 => out_alpha > reference,
                _ => out_alpha != reference,
            };
            if !pass && test >> 12 & 3 == 0 {
                return None;
            }
        }
        let alpha = if self.prim & 0x40 != 0 {
            out_alpha
        } else {
            128
        };
        if alpha == 0 {
            return None;
        }
        let blend = self.blend[((self.prim >> 9) & 1) as usize] & 255;
        if color[..3] == [128; 3] && (self.prim & 0x40 == 0 || (alpha == 128 && blend != 0x48)) {
            dst.copy_from_slice(&tex[..3]);
            return Some(out_alpha as u8);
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
        Some(out_alpha as u8)
    }
    // Linear RGB and indexed 4/8-bit textures with CSM1 palettes.
    #[inline(always)]
    fn sample(&self, u: i32, v: i32) -> [u8; 4] {
        let tex = self.texture();
        let base = (tex & 0x3fff) as usize * 256;
        let stride = (((tex >> 14) & 63) as usize * 64).max(1 << ((tex >> 26) & 15).min(6));
        let clamp = self.clamp[(self.prim >> 9 & 1) as usize];
        let coord = |value: i32, axis: u32| {
            let size = 1 << ((tex >> (26 + axis * 4)) & 15);
            let min = (clamp >> (4 + axis * 20) & 1023) as i32;
            let max = (clamp >> (14 + axis * 20) & 1023) as i32;
            match clamp >> (axis * 2) & 3 {
                0 => (value & (size - 1)) as usize,
                1 => value.clamp(0, size - 1) as usize,
                2 => value.max(min).min(max) as usize,
                _ => ((value & min) | max) as usize,
            }
        };
        let u = coord(u, 0);
        let v = coord(v, 1);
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
        let layout = self
            .pitches
            .get(&(tex as u16 & 0x3fff))
            .copied()
            .unwrap_or(0);
        let pos = v * if layout != 0 && layout < 4096 {
            layout as usize
        } else {
            stride
        } + u;
        let format = (tex >> 20) & 63;
        let index = match format {
            0x13 | 0x14 if layout & 0x8000 != 0 => {
                let (offset, shift) = indexed_word(u, v, stride, format == 0x14);
                let pixel = self.vram.get(base + offset).copied().unwrap_or(0);
                if format == 0x14 {
                    ((tex >> 56 & 15) as usize) * 16 + ((pixel >> shift) & 15) as usize
                } else {
                    pixel as usize
                }
            }
            0x14 | 0x24 | 0x2c => {
                let (offset, shift) = match (tex >> 20) & 63 {
                    0x14 => (pos / 2, (pos & 1) * 4),
                    0x24 => (pos * 4 + 3, 0),
                    _ => (pos * 4 + 3, 4),
                };
                let pixel = self.vram.get(base + offset).copied().unwrap_or(0);
                (((tex >> 56) & 15) as usize) * 16 + (((pixel >> shift) & 15) as usize)
            }
            0x1b => self.vram.get(base + pos * 4 + 3).copied().unwrap_or(0) as usize,
            _ => self.vram.get(base + pos).copied().unwrap_or(0) as usize,
        };
        // Approximate the CSM1 palette cache. An 8-bit load swaps entry
        // bits 3 and 4, including when CLD=0 reuses it for a 4-bit texture.
        let entry = if matches!((tex >> 20) & 63, 0x13 | 0x1b) || (tex >> 61) == 0 {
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
            && self.state.depth.data.len() <= 4 * 1024 * 1024
            && self.state.depth.data.len().is_multiple_of(4)
            && self.state.pitches.len() <= 16384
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
            scan: false,
            trxpos: 0,
            stq: [0, 0, 1f32.to_bits()],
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
            if self.scan {
                self.scanout();
            }
            self.scan = false;
            self.frames += 1;
            self.dirty = false;
        }
        true
    }

    fn scanout(&mut self) {
        let display = self.display[if self.display[0] & 1 != 0 { 7 } else { 9 }];
        let stride = (display as usize >> 9 & 63) * 64;
        if stride < self.width || display >> 15 & 31 > 1 {
            return;
        }
        let start = (display as usize & 511) * 8192
            + 4 * ((display >> 32 & 2047) as usize + stride * (display >> 43 & 2047) as usize);
        let h = self.pixels.len() / 3 / self.width;
        if start + ((h - 1) * stride + self.width) * 4 > self.state.vram.len() {
            return;
        }
        for (y, row) in self.pixels.chunks_exact_mut(self.width * 3).enumerate() {
            let a = start + y * stride * 4;
            for (dst, src) in row
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(self.state.vram[a..].as_chunks::<4>().0)
            {
                dst.copy_from_slice(&src[..3]);
            }
        }
    }

    fn target(&mut self) -> Option<(usize, usize, u32)> {
        let frame = self.frame[((self.state.prim >> 9) & 1) as usize];
        let base = (frame as usize & 511) * 8192;
        let stride = (frame as usize >> 16 & 63) * 64;
        if stride == 0 {
            return None;
        }
        let disp = self.display[if self.display[0] & 1 != 0 { 7 } else { 9 }];
        if disp & 511 == frame & 511 && (disp >> 9 & 63) == (frame >> 16 & 63) {
            self.scan = true;
        }
        let h = (self.scissor[3] as usize + 1).min(self.pixels.len() / 3 / self.width);
        let end = base + 4 * (stride * (h - 1) + self.width.min(self.scissor[1] as usize + 1));
        if end > 4194304 {
            return None;
        }
        if end > self.state.vram.len() {
            self.state.vram.resize(end, 0);
        }
        Some((
            base,
            stride,
            (frame >> 32) as u32
                | if frame & (1 << 24) != 0 {
                    0xff000000
                } else {
                    0
                },
        ))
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
                let n = (st.end - st.cursor).min(if packed {
                    128
                } else if format == 0x1b {
                    64
                } else {
                    16
                });
                if n == 0 {
                    // The programmed rectangle can finish before the IMAGE tag does.
                    self.remaining -= 1;
                    return Ok(());
                }
                if format == 1 {
                    // PSMCT24 consumes RGB triples across qword boundaries, but
                    // the upper byte belongs to the independent high textures.
                    for byte in word.to_le_bytes() {
                        if st.cursor == st.end {
                            break;
                        }
                        let width = (st.extent as usize & 4095) * 4;
                        let stride = ((st.upload >> 48) & 63) as usize * 256;
                        if width == 0 {
                            return Err("empty GS transfer".into());
                        }
                        let row = (st.end - st.cursor - 1) / width;
                        let height = (st.extent >> 32) as usize & 4095;
                        if row >= height {
                            return Err("invalid GS transfer row".into());
                        }
                        let off = st.cursor + (height - 1 - row) * stride.saturating_sub(width);
                        *st.vram.get_mut(off).ok_or("GS transfer outside VRAM")? = byte;
                        st.cursor += 1;
                        if st.cursor & 3 == 3 && st.cursor < st.end {
                            st.cursor += 1;
                        }
                    }
                    self.remaining -= 1;
                    return Ok(());
                }
                if format == 0x1b {
                    for (pixel, alpha) in st.vram[st.cursor..st.cursor + n]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(word.to_le_bytes())
                    {
                        pixel[3] = alpha;
                    }
                } else if packed {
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
                    2 => self.stq = [word as u32, (word >> 32) as u32, (word >> 64) as u32],
                    6..=9 => self.register(reg, word as u64)?,
                    3 => {
                        self.register(3, word as u64 & 0x3fff | ((word >> 16) as u64 & 0x3fff0000))?
                    }
                    4 | 5 | 12 | 13 => {
                        let z = if reg & 1 == 0 {
                            word >> 68 & 0xffffff
                        } else {
                            word >> 64 & 0xffffffff
                        };
                        let xyz = word as u64 & 65535
                            | ((word >> 16) as u64 & 0xffff0000)
                            | ((z as u64) << 32);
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
            2 => {
                self.stq[0] = data as u32;
                self.stq[1] = (data >> 32) as u32;
            }
            3 => self.state.uv = ((data & 0x3fff) as i32, ((data >> 16) & 0x3fff) as i32),
            6 | 7
                if matches!((data >> 20) & 63, 0 | 1)
                    || matches!((data >> 20) & 63, 0x13 | 0x14 | 0x1b | 0x24 | 0x2c)
                        && (data >> 51) & 15 <= 1 =>
            {
                if reg == 6 {
                    self.state.tex0 = data
                } else {
                    self.state.tex1 = data
                }
            }
            4 | 5 | 12 | 13 if matches!(self.state.prim & 7, 3..=5) => self.vertex(data, reg < 12),
            4 | 5 | 12 | 13 if self.sprite => {
                let x = (data as u16 as i32) - self.offset.0;
                let y = ((data >> 16) as u16 as i32) - self.offset.1;
                if let Some((x0, y0)) = self.first.take() {
                    if reg < 12 {
                        self.rectangle(x0, y0, x, y, (data >> 32) as u32);
                    }
                } else {
                    self.state.uv0 = self.state.uv;
                    self.first = Some((x, y));
                }
            }
            0x18 => self.offset = (data as u16 as i32, (data >> 32) as u16 as i32),
            0x40 => self.scissor = std::array::from_fn(|i| ((data >> (16 * i)) & 0x7ff) as i32),
            0x16 | 0x17 => {
                let mask = (63 << 20) | (0x7ffffffu64 << 37);
                let tex = if reg == 0x16 {
                    &mut self.state.tex0
                } else {
                    &mut self.state.tex1
                };
                *tex = (*tex & !mask) | (data & mask);
            }
            // Scissor and XY offset currently use context 1 for both contexts.
            8 | 9 => self.state.clamp[(reg - 8) as usize] = data,
            0x34..=0x37 | 0x19 | 0x41 | 0x44 | 0x46 | 0x3b | 0x3f | 0x14 | 0x15 => {}
            0x3d | 0x22 | 0x45 | 0x49..=0x4b if data == 0 => (),
            0x42 | 0x43 => self.state.blend[(reg & 1) as usize] = data,
            0x4c | 0x4d if (data >> 24) & 63 <= 1 => self.frame[(reg & 1) as usize] = data,
            0x4e | 0x4f if data >> 32 <= 1 && matches!((data >> 24) & 15, 0 | 1 | 2 | 10) => {
                self.state.depth.buffer[(reg & 1) as usize] = data
            }
            0x47 | 0x48 if data >> 19 == 0 => {
                self.state.depth.test[(reg - 0x47) as usize] = data as u32
            }
            0x50 => self.state.upload = data,
            0x51 => self.trxpos = data,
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
                    0x1b | 0x24 | 0x2c if data == 0 => 4,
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
                let xy = if data == 0 {
                    self.trxpos >> 32
                } else {
                    self.trxpos
                };
                let stride = ((buffer >> 16) & 63) as usize * 64;
                let skip = (xy as usize & 2047) + ((xy >> 16) as usize & 2047) * stride;
                st.cursor += if size == 0 { skip / 2 } else { skip * size };
                if data == 0 {
                    let base = buffer as u16 & 0x3fff;
                    if buffer >> 24 & 63 == 0 && stride != 0 && st.extent & 4095 >= 64 {
                        st.pitches.insert(base, 0x8000);
                    } else if (size == 0 || size == 1) && skip == 0 {
                        st.pitches.insert(base, st.extent as u16 & 4095);
                    } else {
                        st.pitches.remove(&base);
                    }
                }
                let pixels = (st.extent as usize & 4095) * ((st.extent >> 32) as usize & 4095);
                st.end = st.cursor
                    + if size == 0 {
                        pixels.div_ceil(2)
                    } else {
                        size * pixels
                    };
                let span = st.end
                    + if data == 0 && size == 4 && (buffer >> 24) & 63 == 1 {
                        4 * stride.saturating_sub(st.extent as usize & 4095)
                            * ((st.extent >> 32) as usize & 4095).saturating_sub(1)
                    } else {
                        0
                    };
                if span > 4 * 1024 * 1024 {
                    return Err("GS upload exceeds VRAM".into());
                }
                if span > st.vram.len() {
                    st.vram.resize(span, 0);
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
        if !matches!(value & !0x2e8, 0 | 3..=6 | 0x13..=0x16 | 0x103..=0x106 | 0x113..=0x116) {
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
            z: (data >> 32) as u32,
            stq: self.stq,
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
            match self.state.prim & 7 {
                3 => self.strip.clear(),
                5 => {
                    self.strip.pop();
                }
                _ => {
                    self.strip.remove(0);
                }
            }
            if self.state.prim & 7 == 3 {
                return;
            }
        }
        self.strip.push(vertex);
    }

    // Top-left fill rule. FST selects affine 12.4 UV coordinates.
    // Otherwise interpolate S, T and Q before dividing by Q.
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
        let target = self.target();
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
                let (u, v) = if self.state.prim & 0x110 == 16 {
                    let mix = |lane: usize| {
                        w0 as f32 * f32::from_bits(a.stq[lane])
                            + w1 as f32 * f32::from_bits(b.stq[lane])
                            + w2 as f32 * f32::from_bits(c.stq[lane])
                    };
                    let q = mix(2);
                    if q == 0.0 {
                        continue;
                    }
                    let tex = self.state.texture();
                    let coord = |idx: usize| {
                        ((mix(idx) / q) * (1u32 << ((tex >> (26 + idx * 4)) & 15)) as f32).floor()
                            as i32
                    };
                    (coord(0), coord(1))
                } else {
                    (
                        interp(a.uv.0, b.uv.0, c.uv.0) >> 4,
                        interp(a.uv.1, b.uv.1, c.uv.1) >> 4,
                    )
                };
                let z = ((w0 as f64 * a.z as f64 + w1 as f64 * b.z as f64 + w2 as f64 * c.z as f64)
                    / area as f64) as u32;
                let pos = 3 * (y as usize * self.width + x as usize);
                self.state.draw(
                    target,
                    (x as usize, y as usize, z),
                    &mut self.pixels[pos..pos + 3],
                    color,
                    u,
                    v,
                );
                self.dirty = true;
            }
        }
    }

    fn rectangle(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, z: u32) {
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
        let target = self.target();
        self.dirty |= y0_px < y1_px;
        // A fully transparent textured sprite cannot modify the RGB surface.
        if self.state.prim & 0x50 == 0x50 && self.state.alpha == 0 {
            return;
        }
        for y in y0_px..y1_px {
            let row = y as usize * self.width;
            let range = (row + x0_px as usize) * 3..(row + x1_px as usize) * 3;
            let pixels = self.pixels[range].as_chunks_mut::<3>().0;
            let ctx = (self.state.prim >> 9 & 1) as usize;
            let test = self.state.depth.test[ctx];
            if self.state.prim & 0x10 == 0 {
                // Keep plain fills fast. For conditional writes, test each
                // fragment against the existing Z buffer just like triangles.
                if test & 1 != 0 || (test & (1 << 16) != 0 && (test >> 17) & 3 != 1) {
                    let color = [
                        self.color[0],
                        self.color[1],
                        self.color[2],
                        self.state.alpha,
                    ];
                    for (x, dst) in (x0_px..x1_px).zip(pixels) {
                        self.state
                            .draw(target, (x as usize, y as usize, z), dst, color, 0, 0);
                    }
                    continue;
                }
                if test & (1 << 16) != 0
                    && self.state.depth.buffer[ctx] >> 32 == 0
                    && let Some((_, stride, _)) = target
                {
                    for x in x0_px..x1_px {
                        if let Some(write) =
                            self.state
                                .depth
                                .check(ctx, y as usize * stride + x as usize, z)
                        {
                            self.state.depth.store(write);
                        }
                    }
                }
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
            let st = &mut self.state;
            let interp = |p: i32, a: i32, b: i32, u: i32, v: i32| {
                (u + (p * 16 + 8 - a) * (v - u) / (b - a)) >> 4
            };
            let v = interp(y, y0, y1, st.uv0.1, st.uv.1);
            for (x, dst) in (x0_px..x1_px).zip(pixels) {
                let u = interp(x, x0, x1, st.uv0.0, st.uv.0);
                st.draw(
                    target,
                    (x as usize, y as usize, z),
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
    fn indexed_views_resolve_words_and_nibbles_in_uploaded_pages() {
        assert_eq!(indexed_word(0, 0, 512, true), (0, 0));
        assert_eq!(indexed_word(8, 0, 512, true), (1, 0));
        assert_eq!(indexed_word(0, 2, 512, true), (16, 4));
        assert_eq!(indexed_word(0, 4, 512, true), ((2 * 256 + 4) * 4, 0));
        assert_eq!(indexed_word(8, 0, 256, false), (2, 0));
        assert_eq!(indexed_word(128, 0, 256, false), (64 * 4, 0));
    }
    #[test]
    fn sprite_depth_test_respects_mask_and_rejects_occluded_color() {
        let mut gs = Graphics::new();
        gs.frame[0] = 1 << 16;
        gs.state.prim = 6;
        gs.state.depth.test[0] = 5 << 16; // ZTE, GEQUAL
        for (z, r, mask, expected) in [(10, 1, 0, 1), (9, 2, 0, 1), (12, 3, 1, 3), (10, 4, 0, 4)] {
            gs.state.depth.buffer[0] = mask << 32;
            gs.color = [r, 0, 0];
            gs.rectangle(0, 0, 16, 16, z);
            assert_eq!(gs.state.vram[0], expected);
        }
    }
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
        gs.rectangle(639 * 16, 447 * 16, 641 * 16, 449 * 16, 0);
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

    #[test]
    fn transfer_position_and_display_select_the_visible_buffer() {
        let mut gs = Graphics::new();
        gs.register(0x50, (1 << 56) | (1 << 48)).unwrap();
        gs.register(0x51, (1 << 48) | (2 << 32)).unwrap();
        gs.register(0x52, (2 << 32) | 2).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 2).unwrap();
        gs.push(u128::from_le_bytes([
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0, 0, 0, 0,
        ]))
        .unwrap();
        gs.push(0).unwrap();
        assert_eq!(
            &gs.state.vram[4 * 130..4 * 132],
            &[7, 8, 9, 0, 10, 11, 12, 0]
        );
        gs.write(0x12000000, 2, 8).unwrap();
        gs.write(0x12000090, (1 << 9) | (2 << 32) | (1 << 43), 8)
            .unwrap();
        gs.write(0x120000a0, (1 << 32) | (1 << 44), 8).unwrap();
        gs.scanout();
        assert_eq!(gs.pixels, (1..=12).collect::<Vec<_>>());
    }
    #[test]
    fn packed_subpage_texture_uses_upload_pitch() {
        let mut gs = Graphics::new();
        gs.register(0x50, 0x14 << 56).unwrap();
        gs.register(0x52, (2 << 32) | 16).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 1).unwrap();
        gs.push(1 << 64).unwrap();
        gs.state.vram.resize(264, 0);
        gs.state.vram[260..].copy_from_slice(&[11, 22, 33, 128]);
        gs.register(
            6,
            (1 << 61) | (1 << 37) | (4 << 30) | (4 << 26) | (0x14 << 20) | (1 << 14),
        )
        .unwrap();
        assert_eq!(gs.state.sample(0, 1), [11, 22, 33, 128]);
    }
}
