//! GIF paths, linear GS memory and RGB scanout.
mod bands;
mod hires;
mod line;
mod spans;
mod storage;
use storage::Storage;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod metal;
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
mod neon;
use hires::Op;
pub(super) use hires::{Display2x, Feed, NativeScanout};

/// Initial dimensions before a guest configures DISPLAY1.
pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 240;
// A compact PSMCT32 upload stores the second row of a 16-color
// CSM1 palette at word 8. A full 16x16 palette stores it at word 16.
// Keep the marker outside the pitch range and distinct from tiled pages.
const CLUT_8X2: u16 = 0x4000;
const FGE: u64 = 1 << 5;
const SCALED_DIFFERENCE: u64 = 0x81; // (Cd - Cs) * As / 128
const SUBTRACT_SOURCE: u64 = 0x42; // (0 - Cs) * As / 128 + Cd
pub(super) const BLANK_END: u32 = 22 * 18743;
pub(super) const FIELD_TICKS: u32 = 4_920_115;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Graphics {
    #[serde(skip)]
    pub(super) feed: Option<Feed>,
    #[serde(skip)]
    pub(super) samples: Option<Box<hires::Samples>>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    metal_worker: bool,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    metal_fault: bool,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    metal_batch: Option<Box<metal::Batch>>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    // The worker uses a single ordered queue. The backend is fixed at startup.
    worker_draws: Vec<Deferred>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    // Only one of worker_draws and worker_blits can be nonempty.
    worker_blits: Vec<Sprite>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    metal_pending: bool,
    #[serde(skip)]
    sample_offset: (i32, i32),
    #[serde(skip)]
    // One bit per 8 KiB FRAME base in the 4 MiB GS address space.
    rendered: [u64; 8],
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    #[serde(skip)]
    texture: neon::Repeat8,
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
    pub stq: [u32; 3],
    pub pixels: Storage,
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

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct GsState {
    #[serde(skip)]
    blend: [u64; 2],
    #[serde(skip)]
    pub pitches: std::collections::BTreeMap<u16, u16>,
    #[serde(skip)]
    pub tex1: u64,
    // TEX1_1 and TEX1_2 filter fields. tex0/tex1 above are TEX0_1/2.
    #[serde(skip)]
    pub filter: [u64; 2],
    #[serde(skip)]
    pub fog_color: [u8; 3],
    #[serde(skip)]
    pub fog: u8,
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
    // First sprite corner, either fixed UV or the raw ST float bits.
    uv0: (i32, i32),
    upload: u64,
    extent: u64,
    cursor: usize,
    end: usize,
    vram: Storage,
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
    #[serde(skip)]
    pub fog: u8,
    color: [u8; 4],
}

// Z storage has a different page layout from color. Keep a separate
// linear address space until all GS formats share a tiled memory model.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Depth {
    test: [u32; 2],
    buffer: [u64; 2],
    data: Storage,
}
impl Depth {
    // With ATST=NEVER and AFAIL=FB_ONLY, every fragment still tests
    // against Z, but only the framebuffer can be updated.
    #[inline]
    fn write_masked(test: u32, zbuf: u64) -> bool {
        zbuf >> 32 != 0 || test & 0x300f == 0x1001
    }

    #[inline]
    fn address(&self, ctx: usize, pos: usize, z: u32) -> (usize, u32) {
        Self::address_in(self.buffer[ctx], pos, z)
    }

    #[inline]
    fn address_in(buf: u64, pos: usize, z: u32) -> (usize, u32) {
        let z = z & match buf >> 24 & 15 {
            1 => 0xffffff,
            2 | 10 => 0xffff,
            _ => u32::MAX,
        };
        let at = (((buf as usize & 511) * 2048 + pos) & 0xfffff) * 4;
        (at, z)
    }

    // Flat clears with ZTST=ALWAYS can overwrite the entire span at once.
    fn fill(&mut self, ctx: usize, pos: usize, z: u32, mut count: usize) {
        let (mut start, z) = self.address(ctx, pos, z);
        while count != 0 {
            let len = count.min((4194304 - start) / 4);
            let end = start + len * 4;
            if self.data.len() < end {
                self.data.resize(end.next_multiple_of(8192), 0);
            }
            self.data[start..end]
                .as_chunks_mut::<4>()
                .0
                .fill(z.to_le_bytes());
            count -= len;
            start = 0;
        }
    }

    // None rejects the fragment. On a pass, defer the optional write
    // until after the alpha test.
    #[inline(always)]
    fn check(&self, ctx: usize, pos: usize, z: u32) -> Option<Option<(usize, u32)>> {
        let test = self.test[ctx];
        if test & (1 << 16) == 0 {
            return Some(None);
        }
        let buf = self.buffer[ctx];
        let (at, z) = self.address(ctx, pos, z);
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
        Some((!Self::write_masked(test, buf)).then_some((at, z)))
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
#[inline(always)]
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

// For a complete row of PSMT8 pages the page and block terms collapse
// into the word coordinates. Keep the general mapping for row overflow.
#[inline(always)]
fn indexed8_offset(u: usize, v: usize, stride: usize) -> usize {
    if u >= stride || !stride.is_multiple_of(128) {
        return indexed_word(u, v, stride, false).0;
    }
    indexed8_combine(indexed8_column(u), indexed8_row(v, stride))
}

// Bit 4 of the row toggles the corresponding column bit. Higher
// address bits must add because the pitch need not be a power of two.
#[inline(always)]
fn indexed8_combine(column: usize, row: usize) -> usize {
    (row & !16) + (column ^ (row & 16))
}

#[inline(always)]
fn indexed8_column(u: usize) -> usize {
    (u >> 4) * 32 + (u & 7) * 4 + (u >> 3 & 1) * 2
}

#[inline(always)]
fn indexed8_row(v: usize, stride: usize) -> usize {
    ((v >> 2) * 2 + (v & 1)) * (stride * 2) + (((v >> 1 ^ v >> 2) & 1) << 4) + (v >> 1 & 1)
}

impl GsState {
    // PSMCT24 and PSMZ24 both pack triples on the bus. Keep cursor in
    // 32-bit storage coordinates, excluding row padding, in both directions.
    fn transfer_24<const UPLOAD: bool>(&mut self, bytes: &mut [u8]) -> Result<(), String> {
        let buffer = if UPLOAD {
            self.upload >> 32
        } else {
            self.upload
        };
        let width = (self.extent as usize & 4095) * 4;
        let height = (self.extent >> 32) as usize & 4095;
        let pitch = ((buffer >> 16) & 63) as usize * 256;
        let storage = if buffer >> 24 & 63 == 0x31 {
            &mut self.depth.data
        } else {
            &mut self.vram
        };
        for byte in bytes {
            if self.cursor == self.end {
                break;
            }
            if width == 0 {
                return Err("empty GS transfer".into());
            }
            let row = (self.end - self.cursor - 1) / width;
            if row >= height {
                return Err("invalid GS transfer row".into());
            }
            let off = self.cursor + (height - 1 - row) * pitch.saturating_sub(width);
            if UPLOAD {
                *storage.get_mut(off).ok_or("GS transfer outside VRAM")? = *byte;
            } else {
                *byte = storage.get(off).copied().unwrap_or(0);
            }
            self.cursor += 1;
            if self.cursor & 3 == 3 && self.cursor < self.end {
                self.cursor += 1;
            }
        }
        Ok(())
    }

    // PSMT8 IMAGE data is packed in both directions. The VRAM side
    // uses DBW for uploads and SBW for reads. cursor/end count payload
    // bytes, so a qword can straddle rows or end partway through one.
    fn transfer_indexed<const UPLOAD: bool>(
        &mut self,
        len: usize,
        mut copy: impl FnMut(&mut [u8], std::ops::Range<usize>),
    ) -> Result<(), String> {
        let buffer = if UPLOAD {
            self.upload >> 32
        } else {
            self.upload
        };
        let stride = ((buffer >> 16) & 63) as usize * 64;
        let width = (self.extent & 4095) as usize;
        let padding = stride.saturating_sub(width);
        let mut at = self.cursor;
        let mut available = len;
        if padding != 0 && width != 0 {
            // Only the first row may start partway through a scanline.
            let height = (self.extent >> 32 & 4095) as usize;
            let sent = (width * height)
                .checked_sub(self.end - self.cursor)
                .ok_or("invalid GS indexed transfer")?;
            at += (sent / width) * padding;
            available = width - sent % width;
        }
        let mut pos = 0;
        while pos < len {
            let count = available.min(len - pos);
            let row = self
                .vram
                .get_mut(at..at + count)
                .ok_or("GS indexed transfer outside VRAM")?;
            copy(row, pos..pos + count);
            at += count + padding;
            available = width;
            pos += count;
            self.cursor += count;
        }
        Ok(())
    }

    fn upload_indexed(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.transfer_indexed::<true>(bytes.len(), |row, range| row.copy_from_slice(&bytes[range]))
    }

    fn drawable(&self) -> bool {
        if self.prim & 16 == 0 {
            return true;
        }
        let tex = self.texture();
        match tex >> 20 & 63 {
            0 | 1 => true,
            0x13 | 0x14 | 0x1b | 0x24 | 0x2c => (tex >> 51) & 15 <= 1,
            // Do not misinterpret unsupported formats as indexed pixels.
            _ => false,
        }
    }

    fn texture(&self) -> u64 {
        if self.prim & 512 != 0 {
            self.tex1
        } else {
            self.tex0
        }
    }
    #[inline(always)]
    fn draw<const LINEAR: bool>(
        &mut self,
        raster: &Raster,
        (x, y, z, fog): (usize, usize, u32, u8),
        dst: &mut [u8],
        color: [u8; 4],
        u: i32,
        v: i32,
    ) {
        if let Some((base, stride, mask)) = raster.target {
            let ctx = raster.ctx;
            let Some(write) = self.depth.check(ctx, y * stride + x, z) else {
                return;
            };
            let at = base + (y * stride + x) * 4;
            let old = u32::from_le_bytes(self.vram[at..at + 4].try_into().unwrap());
            dst.copy_from_slice(&old.to_le_bytes()[..3]);
            // Transparent flat sprites keep RGB but can clear alpha and
            // write depth independently, depending on TEST.AFAIL.
            if color[3] == 0 && raster.prim & 0x57 == 0x46 && raster.blend != SCALED_DIFFERENCE {
                let pass = raster.alpha_passes(0);
                let fail = raster.test >> 12 & 3;
                if pass || fail == 2 {
                    // ZB_ONLY
                    self.depth.store(write);
                }
                if pass || fail == 1 {
                    // FB_ONLY
                    self.vram[at + 3] &= (mask >> 24) as u8;
                }
                return;
            }
            if let Some(alpha) = raster.shade::<LINEAR>(&self.vram, dst, color, u, v, fog) {
                self.depth.store(write);
                let rgba = u32::from_le_bytes([dst[0], dst[1], dst[2], alpha]);
                let masked = (old & mask) | (rgba & !mask);
                self.vram[at..at + 4].copy_from_slice(&masked.to_le_bytes());
            }
        } else {
            raster.shade::<LINEAR>(&self.vram, dst, color, u, v, fog);
        }
    }

    #[inline(always)]
    fn textured_fragment<const MODE: u8>(
        &mut self,
        raster: &Raster,
        at: usize,
        write: Option<(usize, u32)>,
        pixel: &mut [u8],
        color: [u8; 4],
        (u, v, fog): (i32, i32, u8),
    ) {
        let vram = &mut self.vram;
        let mut dst = vram.as_chunks::<4>().0[at];
        let tex = raster.texel::<MODE>(vram, u, v);
        let alpha = if MODE != RGBA_OVER {
            ((tex[3] as u32 * color[3] as u32) >> 7).min(255)
        } else {
            u32::from(tex[3])
        };
        if alpha > u32::from(raster.alpha_threshold::<MODE>()) {
            if MODE != RGBA_OVER {
                let mut src = std::array::from_fn(|k| {
                    ((tex[k] as u32 * color[k] as u32) >> 7).min(255) as u8
                });
                src[3] = alpha as u8;
                if MODE == INDEXED_OPAQUE {
                    if raster.prim & FGE != 0 {
                        for (c, channel) in src[..3].iter_mut().enumerate() {
                            *channel = raster.fog_channel(c, i32::from(*channel), fog) as u8;
                        }
                    }
                    dst = src;
                } else if matches!(MODE, INDEXED_ADD | INDEXED_SUBTRACT) {
                    for k in 0..3 {
                        let product = u32::from(src[k]) * alpha;
                        dst[k] = if MODE == INDEXED_SUBTRACT {
                            u32::from(dst[k]).saturating_sub(product.div_ceil(128)) as u8
                        } else {
                            (u32::from(dst[k]) + (product >> 7)).min(255) as u8
                        };
                    }
                    dst[3] = alpha as u8;
                } else {
                    blend_pixel(&mut dst, src);
                }
            } else {
                blend_pixel(&mut dst, tex);
            }
            self.depth.store(write);
            vram.as_chunks_mut::<4>().0[at] = dst;
        }
        pixel.copy_from_slice(&dst[..3]);
    }

    #[cfg(test)]
    fn sample(&self, u: i32, v: i32) -> [u8; 4] {
        Raster::new(self, None).sample(&self.vram, u, v)
    }
}

// The decoder may run ahead while the GPU owns the shared buffers. No
// deferred command reads VRAM until the preceding result is published.
#[derive(Clone)]
struct Deferred {
    #[cfg_attr(
        not(all(
            target_os = "macos",
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        )),
        allow(dead_code)
    )]
    mode: u8,
    draw: fn(&mut Graphics, Triangle, &Raster),
    tri: Triangle,
    raster: Raster,
    scissor: [i32; 4],
    zbuf: u64,
}

#[derive(Clone, Copy)]
struct Sprite {
    raster: Raster,
    rect: [i32; 4],
    bounds: [i32; 4],
    uv: [(i32, i32); 2],
    frame: u64,
    zbuf: u64,
    z: u32,
    color: [u8; 4],
    fog: u8,
    linear: bool,
    rendered: bool,
}

impl Sprite {
    // Keep four fractional bits until sampling. Linear filtering measures
    // from texel centers. Projected ST/Q can be negative or far outside UV.
    #[inline]
    fn coord(&self, p: i32, a: i32, b: i32, u: i32, v: i32) -> i32 {
        let delta = i64::from(v) - i64::from(u);
        let step = i64::from(p - a) * delta / i64::from(b - a);
        (i64::from(u) + step - if self.linear { 8 } else { 0 }) as i32
    }

    #[inline]
    fn u_at(&self, x: i32, dx: i32) -> i32 {
        self.coord(
            x * 16 + dx,
            self.rect[0],
            self.rect[2],
            self.uv[0].0,
            self.uv[1].0,
        )
    }

    #[inline]
    fn v_at(&self, y: i32, dy: i32) -> i32 {
        self.coord(
            y * 16 + dy,
            self.rect[1],
            self.rect[3],
            self.uv[0].1,
            self.uv[1].1,
        )
    }
}

// Capture registers once per primitive. Pixel and palette data stay live
// because a draw may sample from its own render target.
#[derive(Clone, Copy, PartialEq)]
struct Raster {
    fog_color: [u8; 3],
    target: Option<(usize, usize, u32)>,
    ctx: usize,
    prim: u64,
    test: u32,
    blend: u64,
    tex: u64,
    clamp: u64,
    base: usize,
    stride: usize,
    layout: u16,
    swap_palette: bool,
    linear: bool,
}
impl Raster {
    // Apply fog after modulation, before blending. Truncate each product
    // separately and keep both endpoints exact, as in neon::apply_fog.
    #[inline]
    fn fog_channel(&self, c: usize, src: i32, fog: u8) -> i32 {
        let distant = i32::from(self.fog_color[c]);
        match fog {
            0 => distant,
            255 => src,
            _ => {
                let f = i32::from(fog);
                ((src * f) >> 8) + ((distant * (255 - f)) >> 8)
            }
        }
    }

    fn indexed_opaque(&self) -> bool {
        matches!(self.target, Some((_, _, 0)))
            && self.prim & 0x150 == 0x10
            && self.test & 0x300f == 0xd
            && matches!(self.tex >> 20 & 63, 0x13 | 0x14 | 0x1b)
            && self.layout & 0x8000 == 0
    }

    // Keep fast paths in sync with the fallback blend equation in shade().
    #[inline]
    fn alpha_threshold<const MODE: u8>(&self) -> u8 {
        let reference = (self.test >> 4) as u8;
        if MODE == INDEXED_OPAQUE {
            reference
        } else if MODE == LINEAR_OVER {
            // Source-over already skips zero alpha. Express GEQUAL as
            // GREATER for the shared scalar and vector comparison.
            match self.test & 0x300f {
                0xb => reference.saturating_sub(1),
                0xd => reference,
                _ => 0,
            }
        } else {
            0
        }
    }

    #[inline]
    fn uses_source_over(&self) -> bool {
        !matches!(self.blend, 0x48 | SUBTRACT_SOURCE | SCALED_DIFFERENCE)
    }

    fn new(st: &GsState, target: Option<(usize, usize, u32)>) -> Self {
        let ctx = (st.prim >> 9 & 1) as usize;
        let tex = st.texture();
        let base = (tex & 0x3fff) as usize * 256;
        // PSMT8H samples the alpha byte of a 32-bit surface, just as in
        // copy_indexed. A previous indexed upload may have a different pitch.
        let layout = if !matches!((tex >> 20) & 63, 0 | 1 | 0x1b) {
            st.pitches.get(&(tex as u16 & 0x3fff)).copied().unwrap_or(0)
        } else {
            0
        };
        // CLD=0 reuses the palette. A TEX2 PSMT8 load followed by PSMT4
        // can still reference a compact 8x2 upload for the first bank.
        let swap_palette = match tex >> 20 & 63 {
            0x13 | 0x1b => true,
            0x14 | 0x24 | 0x2c if tex >> 61 == 0 => {
                let cbp = (tex >> 37 & 0x3fff) as u16;
                tex >> 56 & 15 != 0 || st.pitches.get(&cbp) != Some(&CLUT_8X2)
            }
            _ => false,
        };
        let stride = if layout != 0 && layout < 4096 {
            layout as usize
        } else {
            (((tex >> 14) & 63) as usize * 64).max(1 << ((tex >> 26) & 15).min(6))
        };
        Self {
            target,
            ctx,
            prim: st.prim,
            fog_color: st.fog_color,
            test: st.depth.test[ctx],
            blend: st.blend[ctx] & 255,
            tex,
            clamp: st.clamp[ctx],
            base,
            stride,
            layout,
            swap_palette,
            linear: st.prim & 16 != 0 && Self::linear_filter(st.filter[ctx]),
        }
    }

    // Base mip level only. For fixed LOD, positive signed 7.4 K selects
    // MMIN. Without a per-pixel LOD estimate use MMAG for ST/Q.
    fn linear_filter(tex1: u64) -> bool {
        let k = (tex1 << 20) as i64 >> 52;
        if tex1 & 1 != 0 && k > 0 {
            matches!(tex1 >> 6 & 7, 1 | 4 | 5)
        } else {
            tex1 & 32 != 0
        }
    }

    fn st_scale(&self) -> [f32; 2] {
        let scale = if self.linear { 16.0 } else { 1.0 };
        [26, 30].map(|shift: u32| (1u32 << ((self.tex >> shift) & 15)) as f32 * scale)
    }

    // R, B, G, A occupy independent 16-bit lanes. Keeping all four
    // fractional bits per axis gives a maximum lane sum of 255 * 256.
    #[inline(always)]
    fn expand(rgba: [u8; 4]) -> u64 {
        let c = u64::from(u32::from_le_bytes(rgba));
        (c & 0x00ff_00ff) | ((c & 0xff00_ff00) << 24)
    }

    #[inline(always)]
    fn column(top: [u8; 4], bottom: [u8; 4], fy: u64) -> u64 {
        Self::expand(top) * (16 - fy) + Self::expand(bottom) * fy
    }

    #[inline(always)]
    fn mix_columns(left: u64, right: u64, fx: u64) -> u32 {
        let sum = left * (16 - fx) + right * fx;
        ((sum >> 8) as u32 & 0x00ff_00ff) | ((sum >> 32) as u32 & 0xff00_ff00)
    }

    #[inline(always)]
    fn mix4(u: i32, v: i32, [a, b, c, d]: [[u8; 4]; 4]) -> [u8; 4] {
        let fy = (v & 15) as u64;
        Self::mix_columns(
            Self::column(a, c, fy),
            Self::column(b, d, fy),
            (u & 15) as u64,
        )
        .to_le_bytes()
    }

    #[inline(always)]
    fn texel<const MODE: u8>(&self, vram: &[u8], u: i32, v: i32) -> [u8; 4] {
        if self.linear {
            self.bilinear::<MODE>(vram, u, v)
        } else {
            self.fetch::<MODE>(
                vram,
                self.texture_coord::<MODE>(u, 0),
                self.texture_coord::<MODE>(v, 1),
            )
        }
    }

    // Map each neighbor separately across clamp and repeat boundaries.
    // Expand palette indices before blending the four RGBA values.
    #[inline(always)]
    fn bilinear<const MODE: u8>(&self, vram: &[u8], u: i32, v: i32) -> [u8; 4] {
        let (x, y) = (u >> 4, v >> 4);
        let x0 = self.texture_coord::<MODE>(x, 0);
        let y0 = self.texture_coord::<MODE>(y, 1);
        let a = self.fetch::<MODE>(vram, x0, y0);
        if (u | v) & 15 == 0 {
            return a;
        }
        let x1 = self.texture_coord::<MODE>(x + 1, 0);
        let y1 = self.texture_coord::<MODE>(y + 1, 1);
        Self::mix4(
            u,
            v,
            [
                a,
                self.fetch::<MODE>(vram, x1, y0),
                self.fetch::<MODE>(vram, x0, y1),
                self.fetch::<MODE>(vram, x1, y1),
            ],
        )
    }

    #[inline(always)]
    fn linear_entry(&self, vram: &[u8], pos: usize) -> usize {
        let (at, shift) = match self.tex >> 20 & 63 {
            0x14 => (pos / 2, (pos & 1) * 4),
            0x1b => (pos * 4 + 3, 0),
            _ => (pos, 0),
        };
        let byte = vram.get(self.base + at).copied().unwrap_or(0) as usize;
        if self.tex >> 20 & 63 == 0x14 {
            palette_entry(
                ((self.tex >> 56 & 15) as usize) * 16 + ((byte >> shift) & 15),
                self.swap_palette,
            )
        } else {
            palette_entry(byte, true)
        }
    }

    #[inline(always)]
    fn fetch<const MODE: u8>(&self, vram: &[u8], u: usize, v: usize) -> [u8; 4] {
        if MODE == GENERAL {
            return self.sample_at(vram, u, v);
        }
        if MODE == RGBA_OVER {
            return vram
                .as_chunks::<4>()
                .0
                .get(self.base / 4 + v * self.stride + u)
                .copied()
                .unwrap_or_default();
        }
        let offset = if matches!(
            MODE,
            INDEXED_OPAQUE | LINEAR_OVER | INDEXED_ADD | INDEXED_SUBTRACT
        ) {
            v * self.stride + u
        } else {
            indexed8_offset(u, v, self.stride)
        };
        self.fetch_indexed::<MODE>(vram, offset)
    }

    #[inline(always)]
    fn fetch_indexed<const MODE: u8>(&self, vram: &[u8], offset: usize) -> [u8; 4] {
        let entry = if MODE == INDEXED_OPAQUE || MODE == LINEAR_OVER {
            self.linear_entry(vram, offset)
        } else {
            palette_entry(
                vram.get(self.base + offset).copied().unwrap_or(0) as usize,
                true,
            )
        };
        self.palette_color(vram, entry)
    }

    #[inline(always)]
    fn palette_color(&self, vram: &[u8], entry: usize) -> [u8; 4] {
        let addr = ((self.tex >> 37) & 0x3fff) as usize * 64 + entry;
        vram.as_chunks::<4>()
            .0
            .get(addr)
            .copied()
            .unwrap_or_default()
    }

    #[inline]
    fn alpha_passes(&self, out_alpha: i32) -> bool {
        let test = self.test;
        if test & 1 == 0 {
            return true;
        }
        let reference = (test >> 4 & 255) as i32;
        match test >> 1 & 7 {
            0 => false,
            1 => true,
            2 => out_alpha < reference,
            3 => out_alpha <= reference,
            4 => out_alpha == reference,
            5 => out_alpha >= reference,
            6 => out_alpha > reference,
            _ => out_alpha != reference,
        }
    }

    #[inline(always)]
    fn shade<const LINEAR: bool>(
        &self,
        vram: &[u8],
        dst: &mut [u8],
        color: [u8; 4],
        u: i32,
        v: i32,
        fog: u8,
    ) -> Option<u8> {
        let tex = if LINEAR {
            self.bilinear::<GENERAL>(vram, u, v)
        } else if self.prim & 16 != 0 {
            self.sample(vram, u, v)
        } else {
            [128; 4]
        };
        let out_alpha = (tex[3] as i32 * color[3] as i32 / 128).min(255);
        if self.test & 0x3000 == 0 && !self.alpha_passes(out_alpha) {
            return None;
        }
        let alpha = if self.prim & 0x40 != 0 {
            out_alpha
        } else {
            128
        };
        let blend = self.blend;
        // With D=zero an alpha of zero writes black instead of preserving Cd.
        if alpha == 0 && blend != SCALED_DIFFERENCE {
            return None;
        }
        if self.prim & FGE == 0
            && color[..3] == [128; 3]
            && (self.prim & 0x40 == 0 || (alpha == 128 && self.uses_source_over()))
        {
            dst.copy_from_slice(&tex[..3]);
            return Some(out_alpha as u8);
        }
        for c in 0..3 {
            let mut src = (tex[c] as i32 * color[c] as i32 / 128).min(255);
            if self.prim & FGE != 0 {
                src = self.fog_channel(c, src, fog);
            }
            let old = dst[c] as i32;
            dst[c] = if self.prim & 0x40 == 0 {
                src as u8
            } else if blend == SCALED_DIFFERENCE {
                (((old - src) * alpha) >> 7).clamp(0, 255) as u8
            } else if blend == SUBTRACT_SOURCE {
                (old + ((-src * alpha) >> 7)).max(0) as u8
            } else if blend == 0x48 {
                (old + ((src * alpha) >> 7)).min(255) as u8
            } else {
                (old + (((src - old) * alpha) >> 7)).clamp(0, 255) as u8
            };
        }
        Some(out_alpha as u8)
    }
    #[inline(always)]
    fn coord(&self, value: i32, axis: u32) -> usize {
        self.texture_coord::<GENERAL>(value, axis)
    }

    #[inline(always)]
    fn texture_coord<const MODE: u8>(&self, value: i32, axis: u32) -> usize {
        let tex = self.tex;
        let clamp = self.clamp;
        let size = 1 << ((tex >> (26 + axis * 4)) & 15);
        let min = (clamp >> (4 + axis * 20) & 1023) as i32;
        let max = (clamp >> (14 + axis * 20) & 1023) as i32;
        let mode = match MODE {
            INDEXED_CLAMP | RGBA_OVER => 2,
            INDEXED_REPEAT => 3,
            _ => clamp >> (axis * 2) & 3,
        };
        match mode {
            0 => (value & (size - 1)) as usize,
            1 => value.clamp(0, size - 1) as usize,
            2 => value.max(min).min(max) as usize,
            _ => ((value & min) | max) as usize,
        }
    }
    // Horizontal 1:1 spans with neutral modulation need no per-pixel
    // coordinate or test setup. Preserve read-after-write order for aliases.
    fn copy_row(
        &self,
        st: &mut GsState,
        pixels: &mut [[u8; 3]],
        xy: (usize, usize),
        uv: (i32, i32),
    ) -> bool {
        self.copy_row_alpha(st, pixels, xy, uv, 128)
    }

    fn copy_row_alpha(
        &self,
        st: &mut GsState,
        pixels: &mut [[u8; 3]],
        xy: (usize, usize),
        uv: (i32, i32),
        alpha: u8,
    ) -> bool {
        let Some((base, stride, mask)) = self.target else {
            return false;
        };
        if self.test & 1 != 0
            || (self.test & (1 << 16) != 0
                && (self.test >> 17 & 3 != 1 || st.depth.buffer[self.ctx] >> 32 == 0))
            || mask & 0xffffff != 0
            || (self.prim & 0x40 != 0 && !self.uses_source_over())
        {
            return false;
        }
        // U is an integer texel. V retains its four fractional bits.
        let (u, v) = uv;
        // Stay inside the texture even when the sampler normally wraps.
        if self.clamp & 2 != 0 || u < 0 || u as usize + pixels.len() > 1 << (self.tex >> 26 & 15) {
            return false;
        }
        let pos = self.coord(v >> 4, 1) * self.stride + u as usize;
        let dst = base + 4 * (xy.1 * stride + xy.0);
        let bytes = pixels.len() * 4;
        let format = (self.tex >> 20) & 63;
        let blend = self.prim & 0x40 != 0;
        if alpha != 128 && (!blend || format != 1 || mask != 0) {
            return false;
        }
        if v & 15 != 0 {
            if blend || format > 1 {
                return false;
            }
            // Vertical resampling of a horizontal 1:1 RGB strip.
            let next = self.coord((v >> 4) + 1, 1) * self.stride + u as usize;
            return self.filter_row(
                &mut st.vram,
                pixels,
                [pos, next],
                dst,
                mask,
                (v & 15) as u16,
            );
        }
        if matches!(format, 0x13 | 0x14) && self.layout & 0x8000 == 0 && blend && mask == 0 {
            // Read each index and palette entry live, even when they
            // alias the render target. PSMT4 can start on either nibble.
            let four = format == 0x14;
            let palette = ((self.tex >> 37) & 0x3fff) as usize * 256;
            let bank = ((self.tex >> 56) & 15) as usize * 16;
            let swap = self.swap_palette;
            let vram = &mut st.vram;
            for (i, pixel) in pixels.iter_mut().enumerate() {
                let p = pos + i;
                let index = if four {
                    let byte = vram.get(self.base + p / 2).copied().unwrap_or(0);
                    bank + ((byte >> ((p & 1) * 4)) & 15) as usize
                } else {
                    vram.get(self.base + p).copied().unwrap_or(0) as usize
                };
                let at = palette + 4 * palette_entry(index, swap);
                let tex = vram
                    .get(at..at + 4)
                    .map_or([0; 4], |v| v.try_into().unwrap());
                let dest = &mut vram.as_chunks_mut::<4>().0[dst / 4 + i];
                blend_pixel(dest, tex);
                pixel.copy_from_slice(&dest[..3]);
            }
            return true;
        }
        if format > 1 {
            return false;
        }
        let implicit_alpha = format == 1 || self.tex & (1 << 34) == 0;
        let src = self.base + 4 * pos;
        // Overlap can feed an earlier write back into a later texture read.
        if src + bytes > st.vram.len() || src.abs_diff(dst) < bytes {
            return false;
        }
        let (source, dest) = if src < dst {
            let (a, b) = st.vram.split_at_mut(dst);
            (&a[src..src + bytes], &mut b[..bytes])
        } else {
            let (a, b) = st.vram.split_at_mut(src);
            (&b[..bytes], &mut a[dst..dst + bytes])
        };
        let source = source.as_chunks::<4>().0;
        let dest = dest.as_chunks_mut::<4>().0;
        let keep = (mask >> 24) as u8;
        if alpha != 128 {
            // PSMCT24 has an implicit texture alpha of 128. The vertex
            // alpha is constant over the entire unfiltered row.
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            ))]
            let start = neon::fade_rgb24(source, dest, pixels, alpha);
            #[cfg(not(all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            )))]
            let start = 0;
            for ((s, d), pixel) in source[start..]
                .iter()
                .zip(&mut dest[start..])
                .zip(&mut pixels[start..])
            {
                blend_pixel(d, [s[0], s[1], s[2], alpha]);
                pixel.copy_from_slice(&d[..3]);
            }
            return true;
        }
        if blend && !implicit_alpha {
            for ((s, d), pixel) in source.iter().zip(dest).zip(pixels) {
                let old = d[3];
                blend_pixel(d, *s);
                d[3] = (d[3] & !keep) | (old & keep);
                pixel.copy_from_slice(&d[..3]);
            }
            return true;
        }
        for (s, d) in source.iter().zip(dest) {
            let alpha = if implicit_alpha { 128 } else { s[3] };
            *d = [s[0], s[1], s[2], (alpha & !keep) | (d[3] & keep)];
        }
        for (s, d) in source.iter().zip(pixels) {
            *d = [s[0], s[1], s[2]];
        }
        true
    }

    fn can_filter_row(&self, st: &GsState, u: i32, width: usize) -> bool {
        if self.prim & 0x40 != 0
            || self.test & 1 != 0
            || (self.test & (1 << 16) != 0
                && (self.test >> 17 & 3 != 1 || st.depth.buffer[self.ctx] >> 32 == 0))
            || self.tex >> 20 & 63 > 1
            || self.clamp & 2 != 0
            || u < 0
            || (u >> 4) as usize + width >= 1 << (self.tex >> 26 & 15)
        {
            return false;
        }
        true
    }

    // A 1:1 sprite with fractional U shares one column between adjacent
    // pixels. Keep vertical sums unrounded until the horizontal mix.
    fn bilinear_row(
        &self,
        st: &mut GsState,
        pixels: &mut [[u8; 3]],
        (x, y): (usize, usize),
        (u, v): (i32, i32),
    ) -> bool {
        let Some((base, stride, mask)) = self.target else {
            return false;
        };
        if !self.can_filter_row(st, u, pixels.len()) {
            return false;
        }
        let vram = st.vram.as_chunks_mut::<4>().0;
        let dst = base / 4 + y * stride + x;
        let row = |j| self.base / 4 + self.coord(j, 1) * self.stride + (u >> 4) as usize;
        let (a, b) = (row(v >> 4), row((v >> 4) + 1));
        // A write ahead of either source could invalidate the saved column.
        if a.max(b) + pixels.len() >= vram.len()
            || [a, b]
                .into_iter()
                .any(|src| dst > src && dst - src <= pixels.len())
        {
            return false;
        }
        let (fx, fy) = ((u & 15) as u64, (v & 15) as u64);
        let column = |ram: &[[u8; 4]], i: usize| Self::column(ram[a + i], ram[b + i], fy);
        let implicit = self.tex & (1 << 20) != 0 || self.tex & (1 << 34) == 0;
        let mut left = column(vram, 0);
        for (i, pixel) in pixels.iter_mut().enumerate() {
            let right = column(vram, i + 1);
            let mut rgba = Self::mix_columns(left, right, fx);
            left = right;
            if implicit {
                rgba = (rgba & 0xffffff) | 0x80000000;
            }
            pixel.copy_from_slice(&rgba.to_le_bytes()[..3]);
            let d = &mut vram[dst + i];
            *d = ((u32::from_le_bytes(*d) & mask) | (rgba & !mask)).to_le_bytes();
        }
        true
    }

    fn filter_row(
        &self,
        vram: &mut [u8],
        pixels: &mut [[u8; 3]],
        [top, bottom]: [usize; 2],
        dst: usize,
        mask: u32,
        f: u16,
    ) -> bool {
        let (a, b) = (self.base / 4 + top, self.base / 4 + bottom);
        let dst = dst / 4;
        let vram = vram.as_chunks_mut::<4>().0;
        let n = pixels.len();
        if a.max(b) + n > vram.len() {
            return false;
        }
        let keep = (mask >> 24) as u8;
        let implicit_alpha = self.tex & (1 << 20) != 0 || self.tex & (1 << 34) == 0;
        for (i, pixel) in pixels.iter_mut().enumerate() {
            let top = vram[a + i];
            let bottom = vram[b + i];
            let mut color: [u8; 4] = std::array::from_fn(|k| {
                ((u16::from(top[k]) * (16 - f) + u16::from(bottom[k]) * f) >> 4) as u8
            });
            if implicit_alpha {
                color[3] = 128;
            }
            let d = &mut vram[dst + i];
            color[3] = (color[3] & !keep) | (d[3] & keep);
            *d = color;
            pixel.copy_from_slice(&color[..3]);
        }
        true
    }

    // Linear RGB and indexed 4/8-bit textures with CSM1 palettes.
    #[inline(always)]
    fn sample(&self, vram: &[u8], u: i32, v: i32) -> [u8; 4] {
        self.sample_at(vram, self.coord(u, 0), self.coord(v, 1))
    }
    #[inline(always)]
    fn sample_at(&self, vram: &[u8], u: usize, v: usize) -> [u8; 4] {
        let Self {
            tex,
            base,
            stride,
            layout,
            ..
        } = *self;
        if matches!((tex >> 20) & 63, 0 | 1) {
            let offset = base + 4 * (v * stride + u);
            let mut color: [u8; 4] = vram
                .get(offset..offset + 4)
                .map_or([0; 4], |p| p.try_into().unwrap());
            if tex & (1 << 20) != 0 || tex & (1 << 34) == 0 {
                color[3] = 128;
            }
            return color;
        }
        let pos = v * stride + u;
        let format = (tex >> 20) & 63;
        let index = match format {
            0x13 | 0x14 if layout & 0x8000 != 0 => {
                let (offset, shift) = indexed_word(u, v, stride, format == 0x14);
                let pixel = vram.get(base + offset).copied().unwrap_or(0);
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
                let pixel = vram.get(base + offset).copied().unwrap_or(0);
                (((tex >> 56) & 15) as usize) * 16 + (((pixel >> shift) & 15) as usize)
            }
            0x1b => vram.get(base + pos * 4 + 3).copied().unwrap_or(0) as usize,
            _ => vram.get(base + pos).copied().unwrap_or(0) as usize,
        };
        let entry = palette_entry(index, self.swap_palette);
        let offset = ((tex >> 37) & 0x3fff) as usize * 256 + 4 * entry;
        vram.get(offset..offset + 4)
            .map_or([0; 4], |p| p.try_into().unwrap())
    }
}

#[inline]
fn palette_entry(index: usize, swap: bool) -> usize {
    // CSM1 swaps bits 3 and 4 of the byte index (including the PSMT4 bank).
    const ORDER: [u8; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            table[i] = ((i & !24) | ((i & 8) << 1) | ((i & 16) >> 1)) as u8;
            i += 1;
        }
        table
    };
    if swap { ORDER[index] as usize } else { index }
}

#[inline]
fn blend_pixel(dst: &mut [u8; 4], src: [u8; 4]) {
    let alpha = i32::from(src[3]);
    if alpha == 0 {
        return;
    }
    if alpha == 128 {
        *dst = src;
        return;
    }
    for c in 0..3 {
        let old = i32::from(dst[c]);
        dst[c] = (old + (((i32::from(src[c]) - old) * alpha) >> 7)).clamp(0, 255) as u8;
    }
    dst[3] = src[3];
}

const GENERAL: u8 = 0;
const INDEXED_ADD: u8 = 1;
const RGBA_OVER: u8 = 2;
const INDEXED_OVER: u8 = 3;
const INDEXED_CLAMP: u8 = 4;
const INDEXED_REPEAT: u8 = 5;
const INDEXED_OPAQUE: u8 = 6;
const LINEAR_OVER: u8 = 7;
const INDEXED_SUBTRACT: u8 = 8;

#[derive(Clone, Copy)]
struct Triangle {
    a: Vertex,
    b: Vertex,
    c: Vertex,
    area: i64,
    last: [u8; 4],
    flat: bool,
}

impl Triangle {
    // Constant Z is exact only while the weighted sum fits f64's mantissa.
    #[inline(always)]
    fn constant_depth(&self) -> bool {
        self.a.z == self.b.z && self.b.z == self.c.z && self.area <= 1 << 21
    }

    #[inline(always)]
    fn depth(&self, [w0, w1, w2]: [i64; 3]) -> u32 {
        ((w0 as f64 * self.a.z as f64 + w1 as f64 * self.b.z as f64 + w2 as f64 * self.c.z as f64)
            / self.area as f64) as u32
    }

    #[inline(always)]
    fn color(&self, [w0, w1, w2]: [i64; 3], reciprocal: u64) -> [u8; 4] {
        if self.flat {
            return self.last;
        }
        std::array::from_fn(|i| {
            let sum = w0 * i64::from(self.a.color[i])
                + w1 * i64::from(self.b.color[i])
                + w2 * i64::from(self.c.color[i]);
            color_quotient(sum, self.area, reciprocal)
        })
    }
}

// For area <= 2^28 the color numerator n <= 255 * area, so
// n * area < 2^64. Rounding 2^64 / area up adds less than 1/area
// to n/area, never enough to change its integer part. Use division
// for larger areas and for 1, whose reciprocal would overflow.
fn color_reciprocal(area: i64) -> u64 {
    if (2..=1 << 28).contains(&area) {
        u64::MAX / area as u64 + 1
    } else {
        0
    }
}

#[inline]
fn color_quotient(sum: i64, area: i64, reciprocal: u64) -> u8 {
    if reciprocal != 0 {
        ((sum as u128 * u128::from(reciprocal)) >> 64) as u8
    } else {
        (sum / area) as u8
    }
}

fn packed_stq(word: u128) -> [u32; 3] {
    [word as u32, (word >> 32) as u32, (word >> 64) as u32]
}

fn packed_rgba(word: u128) -> [u8; 4] {
    std::array::from_fn(|i| (word >> (32 * i)) as u8)
}

fn packed_xyz(word: u128, reg: u8) -> (u64, bool) {
    let z = if reg & 1 == 0 {
        (word >> 68 & 0xffffff) | ((word >> 100 & 0xff) << 24)
    } else {
        word >> 64 & 0xffffffff
    };
    let xyz = word as u64 & 65535 | ((word >> 16) as u64 & 0xffff0000) | ((z as u64) << 32);
    (xyz, reg < 12 && word & (1 << 111) == 0)
}

fn edge(a: Vertex, b: Vertex, x: i32, y: i32) -> i64 {
    i64::from(b.x - a.x) * i64::from(y - a.y) - i64::from(b.y - a.y) * i64::from(x - a.x)
}

// Intersect one scanline with the triangle's three half-planes. Only
// wide triangles amortize the integer divisions over enough pixels.
fn covered_span(
    weights: [i64; 3],
    dx: [i64; 3],
    bias: [i64; 3],
    width: i32,
) -> std::ops::Range<i32> {
    let mut first = 0;
    let mut end = i64::from(width);
    for k in 0..3 {
        let w = weights[k] - bias[k];
        if w < 0 {
            if dx[k] <= 0 {
                return 0..0;
            }
            first = first.max((-w + dx[k] - 1) / dx[k]);
        } else if dx[k] < 0 {
            end = end.min(w / -dx[k] + 1);
        }
    }
    first.min(end) as i32..end as i32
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
        let mut gs = Self::empty();
        gs.pixels.resize(WIDTH * HEIGHT * 3, 0);
        gs
    }

    fn empty() -> Self {
        Self {
            feed: None,
            samples: None,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            metal_worker: false,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            metal_fault: false,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            metal_batch: None,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            worker_draws: Vec::new(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            worker_blits: Vec::new(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            metal_pending: false,
            sample_offset: (0, 0),
            rendered: [0; 8],
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            ))]
            texture: Default::default(),
            state: GsState::default(),
            busdir: false,
            frame: [0; 2],
            strip: Vec::new(),
            trxpos: 0,
            stq: [0, 0, 1f32.to_bits()],
            pixels: Storage::default(),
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
    pub fn tick(&mut self) -> Result<bool, String> {
        if self.field_ticks < FIELD_TICKS - 1 {
            self.field_ticks += 1;
            return Ok(false);
        }
        // A deferred error can interrupt finish_field before VBlank. Leave
        // this tick pending so a recovery snapshot can retry the boundary.
        self.finish_field()?;
        Ok(true)
    }

    // Apply VBlank in GIF order, whether on the EE or on the GS worker.
    fn finish_field(&mut self) -> Result<(), String> {
        self.sync_native()?;
        self.field_ticks = 0;
        self.csr ^= 1 << 13;
        self.csr |= 8;
        if self.dirty && self.remaining == 0 && self.display[0] & 3 != 0 {
            self.present();
        }
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[inline]
    fn submit_metal(&mut self, before_draw: bool) {
        if let Some(mut batch) = self.metal_batch.take() {
            if batch.start(self, before_draw) {
                self.metal_batch = Some(batch);
            } else {
                batch.finish(self);
            }
        }
    }

    fn flush_metal(&mut self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.flush_blits();
        self.flush_triangles();
    }

    fn flush_triangles(&mut self) {
        if self.samples.as_ref().is_some_and(|s| !s.draws.is_empty()) {
            self.flush_draws();
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if !self.worker_draws.is_empty() {
            #[cfg(all(target_feature = "neon", target_endian = "little"))]
            if !metal::enabled() {
                neon::parallel::drain(self);
            }
            if !self.worker_draws.is_empty() {
                metal::drain(self);
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_pending {
            metal::wait(self);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(batch) = self.metal_batch.take() {
            batch.finish(self);
        }
    }

    fn present(&mut self) {
        self.flush_metal();
        // Drawing also updates the RGB scratch image for offscreen targets.
        // At VBlank, DISPFB selects the visible surface even if no primitive
        // touched it this field. Keep the direct RGB fallback for an
        // unconfigured or unsupported display.
        self.scanout();
        self.frames += 1;
        self.dirty = false;
    }

    fn display_buffer(&self) -> u64 {
        self.display[if self.display[0] & 1 != 0 { 7 } else { 9 }]
    }

    fn scanout(&mut self) {
        let display = self.display_buffer();
        let stride = (display as usize >> 9 & 63) * 64;
        if stride < self.width || display >> 15 & 31 > 1 {
            return;
        }
        let start = (display as usize & 511) * 8192
            + 4 * ((display >> 32 & 2047) as usize + stride * (display >> 43 & 2047) as usize);
        let h = self.pixels.len() / 3 / self.width;
        if start + ((h - 1) * stride + self.width) * 4 > 4 * 1024 * 1024 {
            return;
        }
        for (y, row) in self.pixels.chunks_exact_mut(self.width * 3).enumerate() {
            let a = start + y * stride * 4;
            // VRAM grows on writes. Unallocated pixels read as zero, never
            // as the previous draw's scratch RGB.
            let src = self
                .state
                .vram
                .get(a..)
                .unwrap_or_default()
                .as_chunks::<4>()
                .0;
            let dst = row.as_chunks_mut::<3>().0;
            if src.len() < dst.len() {
                dst[src.len()..].fill([0; 3]);
            }
            for (dst, src) in dst.iter_mut().zip(src) {
                dst.copy_from_slice(&src[..3]);
            }
        }
    }

    fn target(&mut self) -> Option<(usize, usize, u32)> {
        let right = self.width.min(self.scissor[1] as usize + 1);
        let bottom = (self.scissor[3] as usize + 1).min(self.pixels.len() / 3 / self.width);
        self.target_for_bounds(right, bottom)
    }

    // Exclusive right and bottom edges in framebuffer coordinates. A
    // small offscreen blit near the end of VRAM can fit even when the
    // enclosing scissor would extend beyond the last page.
    fn target_for_bounds(&mut self, right: usize, bottom: usize) -> Option<(usize, usize, u32)> {
        let frame = self.frame[((self.state.prim >> 9) & 1) as usize];
        let base = (frame as usize & 511) * 8192;
        let stride = (frame as usize >> 16 & 63) * 64;
        if stride == 0 {
            return None;
        }
        let end = base + 4 * (stride * (bottom - 1) + right);
        if end > 4194304 {
            return None;
        }
        let page = base / 8192;
        self.rendered[page / 64] |= 1 << (page % 64);
        if end > self.state.vram.len() {
            self.flush_metal();
            self.record(Op::Grow(end));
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

    pub fn reset_fifo(&mut self) -> Result<(), String> {
        self.sync_native()?;
        self.remaining = 0;
        Ok(())
    }
    pub fn read(&mut self, p: u32, size: usize) -> Result<u64, String> {
        self.sync_native()?;
        match p {
            0x12001010 => Ok(self.state.imr),
            0x12001000 => Ok((0x551b4000 | self.csr) as u64),
            0x12001004 if size == 4 => Ok(0),
            _ => Err(format!("unsupported GS read {p:#010x}")),
        }
    }
    pub fn write(&mut self, p: u32, data: u64, size: usize) -> Result<(), String> {
        self.sync_native()?;
        self.record(Op::Write(p, data, size));
        match p {
            0x12001040 => self.busdir = data & 1 != 0,
            0x12001004 if size == 4 => (),
            0x12001010 => self.state.imr = (data & 0x1f00) | 0x6000,
            0x12001000 => {
                self.csr &= !(data as u32 & 31);
                if data & 512 != 0 {
                    if let Some(feed) = &mut self.feed {
                        feed.stale = true;
                    }
                    *self = Self {
                        feed: self.feed.take(),
                        samples: self.samples.take(),
                        sample_offset: self.sample_offset,
                        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                        metal_worker: self.metal_worker,
                        ..Self::new()
                    };
                }
            }
            0x12000000..=0x120000e0 if p & 15 == 0 && size == 8 => {
                if matches!(p, 0x12000080 | 0x120000a0) {
                    let w = (((data >> 32) & 4095) + 1) / (((data >> 23) & 15) + 1);
                    let h = (((data >> 44) & 2047) + 1) / (((data >> 27) & 3) + 1);
                    if w == 0 || h == 0 || w > 2048 {
                        return Err(format!("invalid display size {w}x{h}"));
                    }
                    // Rewriting DISPLAY with the same dimensions leaves the
                    // completed scanout valid until the next presentation.
                    if let Some(feed) = &mut self.feed {
                        feed.stale |=
                            self.width != w as usize || self.pixels.len() != (w * h) as usize * 3;
                    }
                    self.width = w as usize;
                    self.pixels.resize(self.width * h as usize * 3, 0);
                }
                let previous = self.display_buffer();
                self.display[((p & 255) >> 4) as usize] = data;
                // A page flip can expose a completed buffer without drawing.
                // Ignore initial setup and rewrites of the same surface.
                if self.frames != 0 && self.display[0] & 3 != 0 && previous != self.display_buffer()
                {
                    self.dirty = true;
                }
            }
            _ => return Err(format!("unsupported GS write {p:#010x}={data:#x}")),
        }
        Ok(())
    }
    // Reverse VIF1 draws directly from the same transfer as reverse DMA.
    // Model immediate refill, including a zero-padded final quadword.
    pub(super) fn readback_qwords(&mut self) -> Result<u32, String> {
        self.sync_native()?;
        let st = &self.state;
        let mut bytes = st.end - st.cursor;
        if matches!(st.upload >> 24 & 63, 1 | 0x31) {
            // A 24-bit transfer omits every fourth byte of the 32-bit storage.
            bytes -= st.end / 4 - st.cursor / 4;
        }
        Ok(bytes.div_ceil(16).min(16) as u32)
    }

    pub fn read_image(&mut self) -> Result<[u8; 16], String> {
        self.sync_native()?;
        self.record(Op::ReadImage);
        let st = &mut self.state;
        let n = (st.end - st.cursor).min(16);
        if n == 0 {
            return Err("excess GS readback".into());
        }
        let mut word = [0; 16];
        if (st.upload >> 24) & 63 == 0x13 {
            st.transfer_indexed::<false>(n, |row, range| word[range].copy_from_slice(row))?;
            return Ok(word);
        }
        if matches!(st.upload >> 24 & 63, 1 | 0x31) {
            st.transfer_24::<false>(&mut word)?;
            return Ok(word);
        }
        word[..n].copy_from_slice(&st.vram[st.cursor..st.cursor + n]);
        st.cursor += n;
        Ok(word)
    }

    // Keep the common threaded path independent of the GIF decoder.
    #[inline(always)]
    pub fn push(&mut self, word: u128) -> Result<(), String> {
        if self.feed.as_ref().is_some_and(|f| f.batching) {
            return self.queue_gif(word);
        }
        self.decode_gif_word(word)
    }

    fn decode_gif_word(&mut self, word: u128) -> Result<(), String> {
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
                // Both IMAGE encodings count quadwords independently of
                // the transfer rectangle. Share the batched upload path.
                2 | 3 => self.state.format = 2,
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
                // A rectangle may finish before this tag or a later one.
                // Drain the payload without submitting any more VRAM writes.
                if self.state.cursor == self.state.end {
                    self.remaining -= 1;
                    return Ok(());
                }
                if self.samples.is_some() {
                    self.record_image(word);
                }
                // A contiguous PSMCT32 upload can replace the texture being
                // sampled. Queue the new bytes until the GPU is done.
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                if let Some(batch) = &mut self.metal_batch {
                    let st = &mut self.state;
                    let n = (st.end - st.cursor).min(16);
                    if st.upload >> 56 & 63 == 0
                        && batch.upload(st.cursor, &word.to_le_bytes()[..n])
                    {
                        st.cursor += n;
                        self.remaining -= 1;
                        return Ok(());
                    }
                }
                self.flush_metal();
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
                if format == 0x13 {
                    st.upload_indexed(&word.to_le_bytes()[..n])?;
                    self.remaining -= 1;
                    return Ok(());
                }
                if matches!(format, 1 | 0x31) {
                    st.transfer_24::<true>(&mut word.to_le_bytes())?;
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
                    // PACKED RGBA keeps the Q supplied by ST.
                    1 => {
                        let [r, g, b, a] = packed_rgba(word);
                        self.color = [r, g, b];
                        self.state.alpha = a;
                    }
                    2 => self.stq = packed_stq(word),
                    6..=9 => self.register(reg, word as u64)?,
                    10 => self.state.fog = (word >> 100) as u8,
                    3 => {
                        self.register(3, word as u64 & 0x3fff | ((word >> 16) as u64 & 0x3fff0000))?
                    }
                    4 | 5 | 12 | 13 => {
                        let (xyz, kick) = packed_xyz(word, reg);
                        self.register(if kick { reg } else { reg | 8 }, xyz)?;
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
    // Local transfers use the same linear or PSMCT32-backed view as sampling.
    // Traverse in TRXPOS order because the two rectangles can overlap.
    fn copy_indexed(&mut self, format: u64) {
        let st = &mut self.state;
        let four = format == 0x14;
        let high_byte = format == 0x1b;
        let pos = self.trxpos;
        let width = (st.extent & 4095) as usize;
        let height = (st.extent >> 32 & 4095) as usize;
        let address = |buffer: u64, xy: u64| {
            let base = (buffer & 0x3fff) as u16;
            let layout = st.pitches.get(&base).copied().unwrap_or(0);
            // PSMT8H addresses the alpha byte of a 32-bit surface. An
            // indexed upload's pitch or tiling does not apply to this view.
            let pitch = if !high_byte && (1..4096).contains(&layout) {
                layout as usize
            } else {
                (buffer >> 16 & 63) as usize * 64
            };
            move |dx: usize, dy: usize| {
                let x = ((xy as usize & 2047) + dx) & 2047;
                let y = ((xy >> 16) as usize + dy) & 2047;
                let linear = y * pitch + x;
                let (byte, shift) = if high_byte {
                    (4 * linear + 3, 0)
                } else if layout & 0x8000 != 0 {
                    indexed_word(x, y, pitch, four)
                } else if four {
                    (linear / 2, (linear & 1) * 4)
                } else {
                    (linear, 0)
                };
                ((base as usize * 256 + byte) & 0x3f_ffff, shift)
            }
        };
        let src = address(st.upload, pos);
        let dst = address(st.upload >> 32, pos >> 32);
        let mask = if four { 0x0f } else { 0xff };
        for row in 0..height {
            let y = if pos & (1 << 59) != 0 {
                height - 1 - row
            } else {
                row
            };
            for col in 0..width {
                let x = if pos & (1 << 60) != 0 {
                    width - 1 - col
                } else {
                    col
                };
                let (a, from) = src(x, y);
                let (b, to) = dst(x, y);
                let value = (st.vram.get(a).copied().unwrap_or(0) >> from) & mask;
                if b >= st.vram.len() {
                    st.vram.resize(b + 1, 0);
                }
                st.vram[b] = (st.vram[b] & !(mask << to)) | (value << to);
            }
        }
    }

    fn register(&mut self, reg: u8, mut data: u64) -> Result<(), String> {
        if reg == 0x53 && self.samples.is_some() {
            self.record(Op::Transfer {
                upload: self.state.upload,
                pos: self.trxpos,
                extent: self.state.extent,
                direction: data,
            });
        }
        // Only submit on actual state changes. Repeated register writes
        // are common between strips sharing the same texture and depth.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if reg == 0x53
            && (!self.worker_draws.is_empty()
                || !self.worker_blits.is_empty()
                || self.metal_pending)
        {
            self.flush_metal();
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_batch.is_some() {
            match reg {
                0x53 if data == 0 && self.state.upload >> 56 & 63 == 0 => self.submit_metal(true),
                0x53 => self.flush_metal(),
                0x40 if self.scissor
                    != std::array::from_fn(|i| ((data >> (16 * i)) & 0x7ff) as i32) =>
                {
                    self.submit_metal(false)
                }
                0x47 | 0x48 if self.state.depth.test[(reg - 0x47) as usize] != data as u32 => {
                    self.submit_metal(false)
                }
                0x4e | 0x4f if self.state.depth.buffer[(reg & 1) as usize] != data => {
                    self.submit_metal(false)
                }
                _ => (),
            }
        }
        // XYZF updates the fog latch even when ADC suppresses the draw.
        // XYZ uses all 32 depth bits and retains the previous coefficient.
        if matches!(reg, 4 | 12) {
            self.state.fog = (data >> 56) as u8;
            data &= 0x00ff_ffff_ffff_ffff;
        }
        match reg {
            0 => self.prim(data & 0x7ff)?,
            1 => {
                self.color = [data as u8, (data >> 8) as u8, (data >> 16) as u8];
                self.state.alpha = (data >> 24) as u8;
                self.stq[2] = (data >> 32) as u32;
            }
            2 => {
                self.stq[0] = data as u32;
                self.stq[1] = (data >> 32) as u32;
            }
            3 => self.state.uv = ((data & 0x3fff) as i32, ((data >> 16) & 0x3fff) as i32),
            // TEX0 is a latch. A later TEX2 write can replace the format,
            // and clipped or empty primitives never need a texture at all.
            6 | 7 => {
                if reg == 6 {
                    self.state.tex0 = data
                } else {
                    self.state.tex1 = data
                }
            }
            4 | 5 | 12 | 13 if matches!(self.state.prim & 7, 1..=5) => self.vertex(data, reg < 12),
            4 | 5 | 12 | 13 if self.sprite => {
                let x = (data as u16 as i32) - self.offset.0;
                let y = ((data >> 16) as u16 as i32) - self.offset.1;
                if let Some((x0, y0)) = self.first.take() {
                    if reg < 12 {
                        self.rectangle(x0, y0, x, y, (data >> 32) as u32);
                    }
                } else {
                    self.state.uv0 = if self.state.prim & 0x110 == 0x10 {
                        (self.stq[0] as i32, self.stq[1] as i32)
                    } else {
                        self.state.uv
                    };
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
            0x34..=0x37 | 0x19 | 0x41 | 0x44 | 0x46 | 0x3b | 0x3f => {}
            0x14 | 0x15 => self.state.filter[(reg & 1) as usize] = data,
            0x0a => self.state.fog = (data >> 56) as u8,
            0x3d => self.state.fog_color = [data as u8, (data >> 8) as u8, (data >> 16) as u8],
            0x22 | 0x45 | 0x49..=0x4b if data == 0 => (),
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
                let format = self.state.upload >> 24 & 63;
                if matches!(format, 0x13 | 0x14 | 0x1b) && format == self.state.upload >> 56 & 63 {
                    self.copy_indexed(format);
                    return Ok(());
                }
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
                if n > 0 && src.is_multiple_of(8192) && dst.is_multiple_of(8192) {
                    let (a, b) = (src / 8192, dst / 8192);
                    let rendered = self.rendered[a / 64] >> (a % 64) & 1;
                    self.rendered[b / 64] =
                        (self.rendered[b / 64] & !(1 << (b % 64))) | (rendered << (b % 64));
                }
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
                    1 | 0x31 => 4,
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
                let width = (st.extent & 4095) as usize;
                let height = (st.extent >> 32 & 4095) as usize;
                let skip = (xy as usize & 2047) + ((xy >> 16) as usize & 2047) * stride;
                st.cursor += if size == 0 { skip / 2 } else { skip * size };
                let pixels = width * height;
                st.end = st.cursor
                    + if size == 0 {
                        pixels.div_ceil(2)
                    } else {
                        size * pixels
                    };
                let span = st.end
                    + if (size == 1 || matches!(buffer >> 24 & 63, 1 | 0x31)) && width != 0 {
                        size * stride.saturating_sub(width) * height.saturating_sub(1)
                    } else {
                        0
                    };
                if span > 4 * 1024 * 1024 {
                    return Err("GS upload exceeds VRAM".into());
                }
                if data == 0 && buffer >> 24 & 63 == 0x31 {
                    if st.depth.data.len() < span {
                        st.depth.data.resize(span, 0);
                    }
                } else if data == 0 {
                    let base = buffer as u16 & 0x3fff;
                    // A contiguous linear upload replaces tiled views inside
                    // its range too. Leave gaps in strided transfers alone.
                    if st.end > st.cursor && (size != 1 || width >= stride) {
                        // A larger upload may cover a former palette even
                        // when its destination base precedes the CLUT.
                        for (&block, layout) in st
                            .pitches
                            .range_mut((st.cursor / 256) as u16..st.end.div_ceil(256) as u16)
                        {
                            if *layout == CLUT_8X2 && st.cursor < usize::from(block) * 256 + 64 {
                                *layout = 0;
                            }
                        }
                    }
                    if size <= 1 && width >= stride {
                        let first = st.cursor.div_ceil(256) as u16;
                        let end = (st.end / 256) as u16;
                        if first < end {
                            for (_, layout) in st.pitches.range_mut(first..end) {
                                if *layout & 0x8000 != 0 {
                                    *layout = 0; // Use TEX0's pitch for this view.
                                }
                            }
                        }
                    }
                    // The compact palette only occupies the first 64 bytes
                    // of a block. An offset transfer can leave it intact.
                    let keep_palette = st.cursor >= usize::from(base) * 256 + 64
                        && st.pitches.get(&base) == Some(&CLUT_8X2);
                    if buffer >> 24 & 63 == 0 && skip == 0 && (width, height) == (8, 2) {
                        st.pitches.insert(base, CLUT_8X2);
                    } else if buffer >> 24 & 63 == 0 && stride != 0 && width >= 64 {
                        if !keep_palette {
                            st.pitches.insert(base, 0x8000);
                        }
                        // TEX0 can start on a later row of PSMCT32 pages.
                        // At each full-width row boundary the linear backing
                        // and GS block offsets coincide, so indexed_word can
                        // restart there without inheriting an old pitch.
                        if width == stride && skip.is_multiple_of(32 * stride) {
                            for at in (st.cursor..st.end).step_by(32 * stride * 4) {
                                st.pitches.insert((at / 256) as u16, 0x8000);
                            }
                        }
                    } else if size == 1 && !keep_palette {
                        st.pitches.insert(base, stride.max(width) as u16);
                    } else if size == 0 && skip == 0 {
                        st.pitches.insert(base, width as u16);
                    } else if !keep_palette {
                        st.pitches.remove(&base);
                    }
                    for page in st.cursor.div_ceil(8192)..span.div_ceil(8192) {
                        self.rendered[page / 64] &= !(1 << (page % 64));
                    }
                }
                if span > st.vram.len() {
                    self.flush_metal();
                    self.state.vram.resize(span, 0);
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
        // Untextured lines and line strips ignore FST. Keep textured lines
        // and reserved primitive types out of the untextured rasterizer.
        if !matches!(value & !0x2e8, 0..=6 | 0x13..=0x16 | 0x101..=0x106 | 0x113..=0x116) {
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
            fog: self.state.fog,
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
        if matches!(self.state.prim & 7, 1 | 2) {
            // XYZ3/ADC advances the vertex queue without a drawing kick.
            // A strip always reuses the last vertex, including a skipped one.
            let previous = self.strip.pop();
            if previous.is_none() || self.state.prim & 7 == 2 {
                self.strip.push(vertex);
            }
            if kick && let Some(a) = previous {
                self.line(a, vertex);
            }
            return;
        }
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
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.flush_blits();
        if (self.frame[((self.state.prim >> 9) & 1) as usize] >> 32) & 0xffffff == 0xffffff {
            return;
        }
        let last = c.color;
        let mut area = edge(a, b, c.x, c.y);
        if area == 0 || !self.state.drawable() {
            return;
        }
        let target = self.target();
        let mut raster = Raster::new(&self.state, target);
        // F=255 throughout the primitive leaves the textured color unchanged.
        // Keep the specialized paths available without changing the PRIM latch.
        if a.fog & b.fog & c.fog == 255 {
            raster.prim &= !FGE;
        }
        if area < 0 {
            std::mem::swap(&mut b, &mut c);
            area = -area;
        }
        let flat = self.state.prim & 8 == 0 || (a.color == b.color && b.color == c.color);
        let tri = Triangle {
            a,
            b,
            c,
            area,
            last,
            flat,
        };
        if raster.indexed_opaque() {
            return self.rasterize::<INDEXED_OPAQUE>(tri, &raster);
        }
        if raster.prim & FGE != 0 {
            return self.rasterize::<GENERAL>(tri, &raster);
        }
        // Blends that always discard zero alpha can also use GREATER 0.
        // Linear indexed source-over handles other thresholds explicitly.
        if let Some((_, _, 0)) = target
            && raster.prim & 0x150 == 0x50
        {
            let format = raster.tex >> 20 & 63;
            let skip_zero =
                raster.test & 1 == 0 || raster.test & 0x3fff == 0xd || raster.test & 0x3000 != 0;
            if (skip_zero || matches!(raster.test & 0x300f, 0xb | 0xd))
                && matches!(format, 0x13 | 0x14 | 0x1b)
                && raster.layout & 0x8000 == 0
                && raster.uses_source_over()
            {
                return self.rasterize::<LINEAR_OVER>(tri, &raster);
            }
            if !skip_zero {
                return self.rasterize::<GENERAL>(tri, &raster);
            }
            if format == 0x13 && raster.layout & 0x8000 != 0 && raster.uses_source_over() {
                // Specialize the common region modes once per triangle.
                // Mixed U/V addressing still uses the per-axis decoder.
                return match raster.clamp & 15 {
                    10 => self.rasterize::<INDEXED_CLAMP>(tri, &raster),
                    15 => self.rasterize::<INDEXED_REPEAT>(tri, &raster),
                    _ => self.rasterize::<INDEXED_OVER>(tri, &raster),
                };
            }
            if format == 0x13 && raster.layout & 0x8000 == 0 {
                match raster.blend {
                    // Both repeat and clamp use linear PSMT8 addressing.
                    0x48 if matches!(raster.clamp & 15, 0 | 5) => {
                        return self.rasterize::<INDEXED_ADD>(tri, &raster);
                    }
                    SUBTRACT_SOURCE => return self.rasterize::<INDEXED_SUBTRACT>(tri, &raster),
                    _ => (),
                }
            }
            if format == 0
                && raster.clamp & 15 == 10
                && raster.tex & (1 << 34) != 0
                && raster.uses_source_over()
                && last == [128; 4]
                && flat
            {
                return self.rasterize::<RGBA_OVER>(tri, &raster);
            }
        }
        self.rasterize::<GENERAL>(tri, &raster);
    }

    fn rasterize<const MODE: u8>(&mut self, tri: Triangle, raster: &Raster) {
        if self.samples.is_some() {
            return self.share_triangle::<MODE>(tri, raster);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_worker
            && self.metal_batch.is_none()
            && metal::queue::<MODE>(self, raster, tri)
        {
            return;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        #[cfg(all(target_feature = "neon", target_endian = "little"))]
        if self.metal_worker
            && !metal::enabled()
            && neon::parallel::queue::<MODE>(self, tri, raster)
        {
            return;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if MODE == INDEXED_CLAMP && metal::indexed(self, raster, tri) {
            return;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if MODE == RGBA_OVER
            && let Some(batch) = &mut self.metal_batch
            && batch.append(tri, raster)
        {
            return;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_batch.is_some() {
            self.submit_metal(true);
            if let Some(batch) = &mut self.metal_batch
                && batch.defer::<MODE>(
                    tri,
                    raster,
                    self.scissor,
                    self.state.depth.buffer[raster.ctx],
                )
            {
                return;
            }
        }
        self.flush_metal();
        self.rasterize_cpu::<MODE>(tri, raster);
    }

    fn triangle_bounds(&self, tri: Triangle) -> [i32; 4] {
        let Triangle { a, b, c, .. } = tri;
        let [left, right, top, bottom] = self.scissor;
        // Native samples are at 8/16. The top-left rule includes the
        // minimum and excludes the maximum: ceil((min - 8) / 16)
        // through floor((max - 9) / 16). Keep conservative bounds when
        // sharing a draw between sample planes with different offsets.
        let (lo, hi) = if self.samples.is_none() && self.sample_offset == (0, 0) {
            (7, -9)
        } else {
            (0, 0)
        };
        let x0 = ((a.x.min(b.x).min(c.x) + lo) >> 4).max(left);
        let x1 = ((a.x.max(b.x).max(c.x) + hi) >> 4)
            .min(right)
            .min(self.width as i32 - 1);
        let y0 = ((a.y.min(b.y).min(c.y) + lo) >> 4).max(top);
        let y1 = ((a.y.max(b.y).max(c.y) + hi) >> 4)
            .min(bottom)
            .min((self.pixels.len() / 3 / self.width) as i32 - 1);
        [x0, x1, y0, y1]
    }

    fn rasterize_cpu<const MODE: u8>(&mut self, tri: Triangle, raster: &Raster) {
        let saved = self.scissor;
        let [l, r, t, b] = self.triangle_bounds(tri);
        if l <= r && t <= b {
            self.scissor = [l, r, t, b];
            self.rasterize_clipped::<MODE>(tri, raster);
            self.scissor = saved;
        }
    }

    fn rasterize_clipped<const MODE: u8>(&mut self, tri: Triangle, raster: &Raster) {
        let Triangle {
            a,
            b,
            c,
            area,
            last,
            flat,
        } = tri;
        let inclusive = |p: Vertex, q: Vertex| q.y < p.y || (p.y == q.y && q.x > p.x);
        let [x0, x1, y0, y1] = self.scissor;
        // Move each edge by one pixel with an integer addition. Keep
        // unbiased weights for interpolation and bias only coverage tests.
        let dx = [b.y - c.y, c.y - a.y, a.y - b.y].map(|dy| i64::from(dy) * 16);
        let bias = [inclusive(b, c), inclusive(c, a), inclusive(a, b)].map(|v| i64::from(!v));
        let layer = if MODE == GENERAL && x1 - x0 >= 16 {
            spans::Layer::new(
                tri,
                raster,
                dx,
                (x1, y1),
                self.state.depth.buffer[raster.ctx],
            )
        } else {
            None
        };
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        let cached = matches!(MODE, INDEXED_SUBTRACT | LINEAR_OVER)
            && x1 - x0 >= 12
            && self
                .texture
                .prepare(raster, &self.state.vram, self.width, y1 as usize);
        let constant_z = tri.constant_depth();
        if MODE == GENERAL && x1 - x0 >= 8 && self.draw_projected_rgb(tri, raster, dx, bias) {
            return;
        }
        let reciprocal = if flat { 0 } else { color_reciprocal(area) };
        let perspective = MODE != GENERAL || raster.prim & 0x110 == 16;
        // Filtered coordinates retain four fractional bits, relative to
        // texel centers. Point sampling still floors to whole texels.
        let texel = if raster.linear { 8 } else { 0 };
        let sizes = raster.st_scale();
        // Sample fixed UVs at the same pixel origin as sprites. Moving
        // the interpolation point by (-8, -8) changes each edge weight
        // by 8 * (dy - dx). Keep coverage, depth, fog and color centered.
        let uv_bias =
            [(b, c), (c, a), (a, b)].map(|(p, q)| 8 * i64::from((q.y - p.y) - (q.x - p.x)));
        for y in y0..=y1 {
            let px = x0 * 16 + 8 + self.sample_offset.0;
            let py = y * 16 + 8 + self.sample_offset.1;
            let mut weights = [edge(b, c, px, py), edge(c, a, px, py), edge(a, b, px, py)];
            let mut span = 0..x1 - x0 + 1;
            if MODE != GENERAL || span.end >= 32 || layer.is_some() {
                span = covered_span(weights, dx, bias, span.end);
                for k in 0..3 {
                    weights[k] += i64::from(span.start) * dx[k];
                }
            }
            if let Some(layer) = &layer {
                if !span.is_empty() {
                    self.dirty = true;
                    let x = (x0 + span.start) as usize;
                    let (base, stride, _) = raster.target.unwrap();
                    let offset = y as usize * stride + x;
                    let pos = base / 4 + offset;
                    let at = y as usize * self.width + x;
                    let pixels = &mut self.pixels.as_chunks_mut::<3>().0[at..at + span.len()];
                    let color = tri.color(weights, reciprocal);
                    let uv = std::array::from_fn(|k| weights[k] + uv_bias[k]);
                    layer.write_depth(
                        &mut self.state.depth,
                        raster.ctx,
                        tri,
                        weights,
                        dx,
                        offset..offset + pixels.len(),
                    );
                    layer.draw(&mut self.state.vram, raster, tri, uv, color, pos, pixels);
                }
                continue;
            }
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            ))]
            if MODE != GENERAL && span.len() >= 4 && (2..=i32::MAX as i64).contains(&area) {
                // covered_span guarantees all four weights per edge are
                // nonnegative and bounded by area. Leave the tail scalar.
                let groups = span.len() / 4;
                // SAFETY: Compiled only on little-endian AArch64 with NEON.
                unsafe {
                    self.draw_quads::<MODE>(
                        &tri,
                        raster,
                        ((x0 + span.start) as usize, y as usize),
                        groups,
                        cached,
                        weights,
                        dx,
                    );
                }
                span.start += (groups * 4) as i32;
                for k in 0..3 {
                    weights[k] += (groups * 4) as i64 * dx[k];
                }
            }
            for offset in span {
                let x = x0 + offset;
                let [w0, w1, w2] = weights;
                for k in 0..3 {
                    weights[k] += dx[k];
                }
                if MODE == GENERAL && (w0 - bias[0]) | (w1 - bias[1]) | (w2 - bias[2]) < 0 {
                    continue;
                }
                let mix = |lane: usize| {
                    w0 as f32 * f32::from_bits(a.stq[lane])
                        + w1 as f32 * f32::from_bits(b.stq[lane])
                        + w2 as f32 * f32::from_bits(c.stq[lane])
                };
                let q = mix(2);
                if perspective && q == 0.0 {
                    continue;
                }
                let z = if constant_z {
                    a.z
                } else {
                    tri.depth([w0, w1, w2])
                };
                // Reject occluded fragments before interpolating color and
                // dividing S/T by Q. Even rejected samples mark the field
                // dirty, except for Q=0 which was discarded above.
                let (at, write) = if MODE == GENERAL {
                    (0, None)
                } else {
                    let (base, stride, _) = raster.target.unwrap();
                    let offset = y as usize * stride + x as usize;
                    let Some(write) = self.state.depth.check(raster.ctx, offset, z) else {
                        self.dirty = true;
                        continue;
                    };
                    (base / 4 + offset, write)
                };
                let interp = |s: i32, t: i32, u: i32| {
                    ((w0 * s as i64 + w1 * t as i64 + w2 * u as i64) / area) as i32
                };
                let color = if MODE == RGBA_OVER {
                    last
                } else {
                    tri.color([w0, w1, w2], reciprocal)
                };
                let (u, v) = if perspective {
                    let coord = |idx: usize| {
                        (((mix(idx) / q) * sizes[idx]).floor() as i32).saturating_sub(texel)
                    };
                    (coord(0), coord(1))
                } else if raster.prim & 16 != 0 {
                    let coord = |s: i32, t: i32, u: i32| {
                        let sum = (w0 + uv_bias[0]) * i64::from(s)
                            + (w1 + uv_bias[1]) * i64::from(t)
                            + (w2 + uv_bias[2]) * i64::from(u);
                        if raster.linear {
                            (sum.div_euclid(area) as i32).saturating_sub(8)
                        } else {
                            (sum.div_euclid(area) >> 4) as i32
                        }
                    };
                    (coord(a.uv.0, b.uv.0, c.uv.0), coord(a.uv.1, b.uv.1, c.uv.1))
                } else {
                    (0, 0)
                };
                let pos = 3 * (y as usize * self.width + x as usize);
                let pixel = &mut self.pixels[pos..pos + 3];
                let fog = if matches!(MODE, GENERAL | INDEXED_OPAQUE) && raster.prim & FGE != 0 {
                    interp(a.fog.into(), b.fog.into(), c.fog.into()) as u8
                } else {
                    255
                };
                if MODE == GENERAL {
                    let xyz = (x as usize, y as usize, z, fog);
                    if raster.linear {
                        self.state.draw::<true>(raster, xyz, pixel, color, u, v);
                    } else {
                        self.state.draw::<false>(raster, xyz, pixel, color, u, v);
                    }
                } else {
                    self.state.textured_fragment::<MODE>(
                        raster,
                        at,
                        write,
                        pixel,
                        color,
                        (u, v, fog),
                    );
                }
                self.dirty = true;
            }
        }
    }

    // A sprite uses the second vertex's Q for both corners. Wait for
    // the drawing kick to project ST into 12.4 texel coordinates.
    fn sprite_uv(&self) -> [(i32, i32); 2] {
        let first = self.state.uv0;
        if self.state.prim & 0x110 != 0x10 {
            return [first, self.state.uv];
        }
        let [s, t, q] = self.stq;
        let q = f32::from_bits(q);
        let tex = self.state.texture();
        let coord = |v: u32, shift: u32| {
            let size = 1u32 << ((tex >> shift) & 15);
            (f32::from_bits(v) / q * size as f32 * 16.0) as i32
        };
        [(first.0 as u32, first.1 as u32), (s, t)].map(|(s, t)| (coord(s, 26), coord(t, 30)))
    }

    fn rectangle(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, z: u32) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.samples.is_none() && self.metal_batch.is_some() && self.state.prim & 16 == 0 {
            self.submit_metal(true);
            if let Some(mut batch) = self.metal_batch.take() {
                let queued = batch.clear(self, [x0, y0, x1, y1], z);
                self.metal_batch = Some(batch);
                if queued {
                    return;
                }
            }
        }
        // Leave compatible sprite strips pending until we know the next
        // rectangle's source and destination. Triangles must retire first.
        self.flush_triangles();
        // Approximate LOD with K (signed 7.4) at the base mip level.
        let tex1 = self.state.filter[(self.state.prim >> 9 & 1) as usize];
        let k = (tex1 << 20) as i64 >> 52;
        let linear = self.state.prim & 0x10 != 0
            && if k > 0 {
                matches!(tex1 >> 6 & 7, 1 | 4 | 5)
            } else {
                tex1 & 32 != 0
            };
        // Keep native coverage for sprite spans. Adjacent copies and
        // clears must update every sample, including on scissor edges.
        let ceil = |v: i32| (v + 15) >> 4;
        let [left, right, top, bottom] = self.scissor;
        let x0_px = ceil(x0.min(x1)).max(left);
        let x1_px = ceil(x0.max(x1)).min(right + 1).min(self.width as i32);
        let y0_px = ceil(y0.min(y1)).max(top);
        let y1_px = ceil(y0.max(y1))
            .min(bottom + 1)
            .min((self.pixels.len() / 3 / self.width) as i32);
        if x0_px >= x1_px || y0_px >= y1_px || !self.state.drawable() {
            return;
        }
        let target = self.target_for_bounds(x1_px as usize, y1_px as usize);
        let mut raster = Raster::new(&self.state, target);
        let fog = self.state.fog;
        if fog == 255 {
            raster.prim &= !FGE;
        }
        self.dirty = true;
        // Skip transparent sprites only for blends that preserve the destination.
        if self.state.prim & 0x50 == 0x50
            && self.state.alpha == 0
            && raster.blend != SCALED_DIFFERENCE
        {
            return;
        }
        // When blitting a rendered surface, its texels already belong
        // to this sample plane. Keep a 1:1 copy exactly aligned.
        let page = raster.base / 8192;
        let rendered =
            raster.tex >> 20 & 63 <= 1 && self.rendered[page / 64] & (1 << (page % 64)) != 0;
        let sprite = Sprite {
            raster,
            rect: [x0, y0, x1, y1],
            bounds: [x0_px, y0_px, x1_px, y1_px],
            uv: self.sprite_uv(),
            frame: self.frame[raster.ctx],
            zbuf: self.state.depth.buffer[raster.ctx],
            z,
            color: [
                self.color[0],
                self.color[1],
                self.color[2],
                self.state.alpha,
            ],
            fog,
            linear,
            rendered,
        };
        if self.samples.is_some() {
            self.record(Op::Sprite(Box::new(sprite)));
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_worker && self.samples.is_none() && !metal::enabled() {
            if self.queue_blit(sprite) {
                return;
            }
            self.flush_blits();
        }
        self.draw_sprite(sprite);
    }

    fn draw_sprite(&mut self, sprite: Sprite) {
        let Sprite {
            raster,
            rect: [x0, y0, x1, y1],
            bounds: [x0_px, y0_px, x1_px, y1_px],
            uv: [uv0, uv1],
            frame,
            zbuf: _,
            z,
            color: [r, g, b, alpha],
            fog,
            linear,
            rendered,
        } = sprite;
        let rgb = [r, g, b];
        let target = raster.target;
        let (dx, dy) = if rendered || !linear {
            (0, 0)
        } else {
            self.sample_offset
        };

        if linear && raster.prim & FGE == 0 && self.blend_scaled_rgb(&sprite, (dx, dy)) {
            return;
        }
        let double_width = linear
            && raster.prim & FGE == 0
            && rgb == [128; 3]
            && (i64::from(uv1.0) - i64::from(uv0.0)) * 2 == i64::from(x1 - x0)
            && (dx - x0) & 1 == 0;
        let unit_u = raster.prim & FGE == 0
            && rgb == [128; 3]
            && (alpha == 128
                || (!linear && raster.prim & 0x50 == 0x50 && (raster.tex >> 20 & 63) == 1))
            && i64::from(uv1.0) - i64::from(uv0.0) == i64::from(x1 - x0);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.samples.is_none()
            && linear
            && unit_u
            && raster.prim & 16 != 0
            && i64::from(uv1.1) - i64::from(uv0.1) == i64::from(y1 - y0)
            && (x1_px - x0_px) * (y1_px - y0_px) >= 16384
            && metal::sprite(
                self,
                &raster,
                [x0_px, y0_px, x1_px, y1_px],
                (
                    uv0.0.wrapping_add(x0_px * 16 + dx - x0 - 8),
                    uv0.1.wrapping_add(y0_px * 16 + dy - y0 - 8),
                ),
            )
        {
            return;
        }
        for y in y0_px..y1_px {
            let row = y as usize * self.width;
            let range = (row + x0_px as usize) * 3..(row + x1_px as usize) * 3;
            let pixels = self.pixels[range].as_chunks_mut::<3>().0;
            let ctx = raster.ctx;
            let test = self.state.depth.test[ctx];
            if raster.prim & 0x10 == 0 {
                // NEVER + FB_ONLY still tests Z, but never updates it.
                // Alpha clears preserve VRAM RGB. As in draw(), the RGB
                // scanout receives the unmasked color for passing pixels.
                if raster.prim & (FGE | 0x40) == 0
                    && test & 0x300f == 0x1001
                    && matches!(test >> 16 & 7, 3 | 5)
                    && let Some((base, stride, 0xffffff)) = target
                {
                    let pos = y as usize * stride + x0_px as usize;
                    let at = base / 4 + pos;
                    let out = &mut self.state.vram.as_chunks_mut::<4>().0[at..at + pixels.len()];
                    if test >> 16 & 7 == 3 {
                        pixels.fill(rgb);
                        for d in out {
                            d[3] = alpha;
                        }
                        continue;
                    }
                    let depth = &self.state.depth;
                    let (start, z) = depth.address(ctx, pos, z);
                    if let Some(zs) = depth.data.get(start..start + pixels.len() * 4) {
                        for ((d, pixel), &old) in out
                            .iter_mut()
                            .zip(pixels.iter_mut())
                            .zip(zs.as_chunks::<4>().0)
                        {
                            if z >= u32::from_le_bytes(old) {
                                d[3] = alpha;
                                *pixel = rgb;
                            }
                        }
                        continue;
                    }
                }
                // Keep plain fills fast. For conditional writes, test each
                // fragment against the existing Z buffer just like triangles.
                if raster.prim & (FGE | 0x40) != 0
                    || test & 1 != 0
                    || (test & (1 << 16) != 0 && (test >> 17) & 3 != 1)
                {
                    let color = sprite.color;
                    for (x, dst) in (x0_px..x1_px).zip(pixels) {
                        self.state.draw::<false>(
                            &raster,
                            (x as usize, y as usize, z, fog),
                            dst,
                            color,
                            0,
                            0,
                        );
                    }
                    continue;
                }
                if test & (1 << 16) != 0
                    && self.state.depth.buffer[ctx] >> 32 == 0
                    && let Some((_, stride, _)) = target
                {
                    self.state.depth.fill(
                        ctx,
                        y as usize * stride + x0_px as usize,
                        z,
                        pixels.len(),
                    );
                }
                let mask = (frame >> 32) as u32;
                if mask & 0xffffff == 0 {
                    pixels.fill(rgb);
                }
                // Mirror flat sprites to the active FRAME buffer for local
                // copies and reverse VIF1 transfers. GS memory is linear here.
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
                        let row = st.vram[start..end].as_chunks_mut::<4>().0;
                        let keep = if frame & (1 << 24) != 0 {
                            mask | 0xff000000
                        } else {
                            mask
                        };
                        if keep == 0 {
                            row.fill(sprite.color);
                        } else {
                            let rgba = u32::from_le_bytes(sprite.color) & !keep;
                            for pixel in row {
                                *pixel = ((u32::from_le_bytes(*pixel) & keep) | rgba).to_le_bytes();
                            }
                        }
                    }
                }
                continue;
            }
            if (frame >> 32) & 0xffffff == 0xffffff {
                continue;
            }
            let st = &mut self.state;
            let v = sprite.v_at(y, dy);
            let u_at = |x| sprite.u_at(x, dx);
            if double_width
                && raster.double_width_row(
                    st,
                    pixels,
                    (x0_px as usize, y as usize),
                    (u_at(x0_px), v),
                    alpha,
                )
            {
                continue;
            }
            if unit_u {
                let u = u_at(x0_px);
                let xy = (x0_px as usize, y as usize);
                let copied = if alpha != 128 {
                    raster.copy_row_alpha(st, pixels, xy, (u >> 4, v & !15), alpha)
                } else if linear && u & 15 != 0 {
                    raster.bilinear_row(st, pixels, xy, (u, v))
                } else {
                    raster.copy_row(st, pixels, xy, (u >> 4, if linear { v } else { v & !15 }))
                };
                if copied {
                    continue;
                }
            }
            let color = sprite.color;
            for (x, dst) in (x0_px..x1_px).zip(pixels) {
                let u = u_at(x);
                let xyz = (x as usize, y as usize, z, fog);
                if linear {
                    st.draw::<true>(&raster, xyz, dst, color, u, v);
                } else {
                    st.draw::<false>(&raster, xyz, dst, color, u >> 4, v >> 4);
                }
            }
        }
    }

    pub fn finish(&mut self) -> Result<(), String> {
        self.sync_native()?;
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
    fn palette_mapping_preserves_all_banks_and_swaps_middle_groups() {
        for index in 0..256 {
            let group = [0, 16, 8, 24][(index / 8) % 4];
            assert_eq!(
                palette_entry(index, true),
                index / 32 * 32 + group + index % 8
            );
            assert_eq!(palette_entry(index, false), index);
        }
    }

    #[test]
    fn native_triangle_bounds_match_conservative_pixel_coverage() {
        let mut fast = Graphics::new();
        fast.width = 16;
        fast.pixels = vec![0; 16 * 16 * 3].into();
        fast.state.vram = vec![0; 16 * 16 * 4].into();
        fast.state.depth.data = vec![0; 16 * 16 * 4].into();
        fast.state.prim = 0xb;
        fast.state.depth.test[0] = 3 << 16;
        fast.scissor = [1, 12, 1, 12];
        let raster = Raster::new(&fast.state, Some((0, 16, 0)));
        let mut reference = fast.clone();
        let v = |x, y, z, color| Vertex {
            x,
            y,
            z,
            color,
            stq: [0; 3],
            uv: (0, 0),
            fog: 0,
        };
        // Sweep the whole subpixel grid, including exact edges, empty
        // triangles, scissor clipping and both halves of a shared edge.
        for x in 0..16 {
            for y in 0..16 {
                for size in [1, 8, 16, 31, 64, 111] {
                    let a = v(x, y, 1, [255, 0, 0, 128]);
                    let b = v(x + size, y, 2, [0, 255, 0, 128]);
                    let c = v(x, y + size, 3, [0, 0, 255, 128]);
                    let d = v(x + size, y + size, 4, [255; 4]);
                    for (a, b, c) in [(a, b, c), (c, b, d)] {
                        let tri = Triangle {
                            a,
                            b,
                            c,
                            area: edge(a, b, c.x, c.y),
                            last: c.color,
                            flat: false,
                        };
                        for gs in [&mut fast, &mut reference] {
                            gs.pixels.fill(0);
                            gs.state.vram.fill(0);
                            gs.state.depth.data.fill(0);
                            gs.dirty = false;
                        }
                        fast.rasterize_cpu::<GENERAL>(tri, &raster);
                        reference.rasterize_clipped::<GENERAL>(tri, &raster);
                        assert_eq!(fast.dirty, reference.dirty);
                        assert_eq!(fast.pixels, reference.pixels);
                        assert_eq!(fast.state.vram, reference.state.vram);
                        assert_eq!(fast.state.depth.data, reference.state.depth.data);
                    }
                }
            }
        }
    }

    #[test]
    fn scanline_clipping_matches_pixel_coverage() {
        for w in [-1_000_000_000, -63, -1, 0, 1, 32, 101, 700] {
            for dx in [[2, -3, 0], [-5, 4, 1], [0, 0, 0], [1, 0, -1]] {
                for bits in 0..8 {
                    let bias = [bits & 1, (bits >> 1) & 1, (bits >> 2) & 1];
                    let weights = [w, 101, 12];
                    let expected = (0..96)
                        .filter(|&x| (0..3).all(|i| weights[i] + i64::from(x) * dx[i] >= bias[i]));
                    assert!(covered_span(weights, dx, bias, 96).eq(expected));
                }
            }
        }
    }

    #[test]
    fn gouraud_division_is_exact_at_channel_boundaries() {
        for area in [
            1,
            2,
            3,
            255,
            13791,
            (1 << 28) - 1,
            1 << 28,
            (1 << 28) + 1,
            1 << 32,
        ] {
            let reciprocal = color_reciprocal(area);
            for channel in 1..=255 {
                for sum in [channel * area - 1, channel * area] {
                    assert_eq!(color_quotient(sum, area, reciprocal), (sum / area) as u8);
                }
            }
        }
    }

    #[test]
    fn tiled_indices_match_page_mapping() {
        for pitch in [64, 128, 192, 256, 384, 512] {
            for y in 0..140 {
                for x in 0..pitch + 32 {
                    assert_eq!(
                        indexed8_offset(x, y, pitch),
                        indexed_word(x, y, pitch, false).0
                    );
                }
            }
        }
    }

    #[test]
    fn depth_clear_matches_individual_writes_including_wraparound() {
        for format in [0, 1, 2, 10] {
            let mut fast = Depth::default();
            fast.buffer[1] = (format << 24) | 511;
            fast.test[1] = 3 << 16;
            let mut reference = fast.clone();
            let z = 0x76543210;
            fast.fill(1, 2027, z, 64);
            for pos in 2027..2091 {
                let write = reference.check(1, pos, z).unwrap();
                reference.store(write);
            }
            assert!(fast.data == reference.data);
        }
    }

    #[test]
    fn fixed_uv_triangle_pair_does_not_sample_the_atlas_gutter() {
        for offset in [(0, 0), (-4, -4), (4, -4), (-4, 4), (4, 4)] {
            let mut gs = Graphics::new();
            gs.sample_offset = offset;
            gs.state.prim = 0x113;
            gs.state.tex0 = (1 << 14) | (2 << 26) | (2 << 30);
            gs.state.vram = vec![0; 1024].into();
            for row in 0..3 {
                for col in 0..3 {
                    let i = row * 256 + col * 4;
                    gs.state.vram[i..i + 4].copy_from_slice(&[42, 77, 92, 128]);
                }
            }
            let v = |x, y| Vertex {
                x,
                y,
                z: 0,
                uv: (x + 8, y + 8),
                stq: [0; 3],
                fog: 0,
                color: [128; 4],
            };
            gs.triangle(v(0, 0), v(48, 0), v(0, 48));
            gs.triangle(v(0, 48), v(48, 0), v(48, 48));
            for y in 0..4 {
                for x in 0..4 {
                    let at = 3 * (y * gs.width + x);
                    let expected = if x < 3 && y < 3 { [42, 77, 92] } else { [0; 3] };
                    assert_eq!(
                        &gs.pixels[at..at + 3],
                        &expected,
                        "{offset:?} at ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn triangle_tex1_filters_fixed_uv_and_projected_st_per_context() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![
            0, 0, 0, 128, 200, 0, 0, 128, 0, 160, 0, 128, 200, 160, 240, 128,
        ]
        .into();
        for ctx in 0..=1 {
            gs.register(6 + ctx, (1 << 26) | (1 << 30)).unwrap();
            gs.register(8 + ctx, 5).unwrap();
        }
        // Project ST through Q=2 or supply fixed UV. Both land halfway
        // between the four texel centers of a 2x2 texture.
        gs.register(0x14, 32).unwrap();
        gs.register(0x15, 64).unwrap();
        for fst in [0, 0x100] {
            for (ctx, k, expected) in [
                (0, 0, [100, 80, 60]),
                (1, 0, [200, 160, 240]),
                (0, 16, [200, 160, 240]),
                (1, 16, [100, 80, 60]),
            ] {
                let flags = if ctx == 0 { 32 } else { 64 };
                gs.register(0x14 + ctx, flags | 1 | (k << 32)).unwrap();
                gs.prim(0x13 | fst | (u64::from(ctx) << 9)).unwrap();
                let vertex = |x, y| Vertex {
                    x,
                    y,
                    z: 0,
                    uv: (16, 16),
                    stq: [1.0f32, 1.0, 2.0].map(f32::to_bits),
                    fog: 0,
                    color: [128; 4],
                };
                gs.pixels[..3].fill(0);
                gs.triangle(vertex(0, 0), vertex(64, 0), vertex(0, 64));
                assert_eq!(gs.pixels[..3], expected, "ctx={ctx}, k={k}, fst={fst}");
            }
        }
    }

    #[test]
    fn bilinear_wraps_negative_coordinates_and_blends_palette_alpha() {
        let mut gs = Graphics::new();
        gs.state.prim = 0x13;
        gs.state.tex0 = (1 << 37) | (0x14 << 20) | (1 << 26) | (1 << 34);
        gs.state.vram = vec![0; 512].into();
        gs.state.vram[0] = 0x31;
        gs.state.vram[260..264].copy_from_slice(&[255, 0, 0, 128]);
        gs.state.vram[268..272].copy_from_slice(&[0, 200, 80, 0]);
        gs.state.filter[0] = 32;
        let raster = Raster::new(&gs.state, None);
        assert_eq!(
            raster.texel::<INDEXED_OPAQUE>(&gs.state.vram, -4, 0),
            [191, 50, 20, 96]
        );
        gs.state.clamp[0] = 5;
        let raster = Raster::new(&gs.state, None);
        assert_eq!(
            raster.texel::<INDEXED_OPAQUE>(&gs.state.vram, -4, 0),
            [255, 0, 0, 128]
        );
    }

    #[test]
    fn textured_triangles_match_general_shader_and_depth() {
        for filter in [0, 0x60] {
            check_textured_triangles(filter, None);
        }
    }

    #[test]
    fn fogged_indexed_triangles_match_general_shader_and_depth() {
        for filter in [0, 0x60] {
            for fog in [[0, 137, 255], [0; 3], [255; 3]] {
                check_textured_triangles(filter, Some(fog));
            }
        }
    }

    fn check_textured_triangles(filter: u64, fog: Option<[u8; 3]>) {
        for (mode, format) in [
            (INDEXED_ADD, 0x13u64),
            (INDEXED_SUBTRACT, 0x13),
            (INDEXED_OPAQUE, 0x13),
            (INDEXED_OPAQUE, 0x14),
            (INDEXED_OPAQUE, 0x1b),
            (LINEAR_OVER, 0x13),
            (LINEAR_OVER, 0x14),
            (LINEAR_OVER, 0x1b),
            (RGBA_OVER, 0),
            (INDEXED_OVER, 0x13),
            (INDEXED_CLAMP, 0x13),
            (INDEXED_REPEAT, 0x13),
        ] {
            if fog.is_some() && mode != INDEXED_OPAQUE {
                continue;
            }
            let tiled = matches!(mode, INDEXED_OVER | INDEXED_CLAMP | INDEXED_REPEAT);
            let indexed = mode != RGBA_OVER;
            let make = || {
                let mut gs = Graphics::new();
                gs.frame[0] = 1 | (1 << 16);
                gs.scissor = [1, 63, 2, 31];
                let st = &mut gs.state;
                st.filter[0] = filter;
                st.prim = if mode == INDEXED_OPAQUE { 0x1b } else { 0x5b };
                if fog.is_some() {
                    st.prim |= FGE;
                    st.fog_color = [33, 217, 79];
                }
                st.tex0 = (3 << 26) | (3 << 30) | (1 << 34);
                if indexed {
                    st.tex0 |= (format << 20) | (1 << 37);
                    if format == 0x14 {
                        st.tex0 |= 3 << 56;
                        if mode == LINEAR_OVER {
                            st.tex0 |= 1 << 61;
                        }
                    }
                    if tiled {
                        st.tex0 |= 2 << 14;
                        st.pitches.insert(0, 0x8000);
                        st.clamp[0] = match mode {
                            INDEXED_CLAMP => 10 | (1 << 4) | (6 << 14) | (2 << 24) | (7 << 34),
                            INDEXED_REPEAT => 15 | (7 << 4) | (8 << 14) | (3 << 24) | (4 << 34),
                            _ => 14 | (7 << 14) | (63 << 24),
                        };
                    } else if matches!(mode, INDEXED_OPAQUE | LINEAR_OVER) {
                        st.clamp[0] = 10 | (7 << 14) | (7 << 34);
                    } else {
                        st.blend[0] = if mode == INDEXED_SUBTRACT {
                            SUBTRACT_SOURCE
                        } else {
                            0x48
                        };
                    }
                } else {
                    st.clamp[0] = 10 | (7 << 14) | (7 << 34);
                }
                st.depth.test[0] = (7 << 16)
                    | if tiled {
                        0x1001
                    } else if mode == LINEAR_OVER {
                        0x878b
                    } else if mode == INDEXED_OPAQUE {
                        0x40d
                    } else {
                        0xd
                    };
                st.vram = (0..16384).map(|i| (i * 37 + i / 4) as u8).collect();
                gs
            };
            let vertex = |x, y, z, s, t, color| Vertex {
                fog: 0,
                x,
                y,
                z,
                stq: [s, t, 1.0f32].map(f32::to_bits),
                uv: (0, 0),
                color: if indexed { color } else { [128; 4] },
            };
            let a = vertex(-9, 7, 1, -0.25, 0.0, [12, 100, 80, 0]);
            let b = vertex(986, 194, 90, 1.25, 0.6, [255, 71, 220, 255]);
            let c = vertex(7, 480, 66, 0.5, 1.5, [19, 255, 100, 123]);
            let [a, b, c] = std::array::from_fn(|i| Vertex {
                fog: fog.unwrap_or_default()[i],
                ..[a, b, c][i]
            });
            let mut fast = make();
            let mut reference = make();
            let target = reference.target();
            let raster = Raster::new(&reference.state, target);
            // Repeating the draw exercises rejection at equal depth.
            for _ in 0..2 {
                fast.dirty = false;
                fast.triangle(a, b, c);
                assert!(fast.dirty);
                reference.rasterize::<GENERAL>(
                    Triangle {
                        a,
                        b,
                        c,
                        area: edge(a, b, c.x, c.y),
                        last: c.color,
                        flat: !indexed,
                    },
                    &raster,
                );
                // The tiled cases use NEVER + FB_ONLY, leaving Z untouched.
                assert_eq!(reference.state.depth.data.is_empty(), tiled);
                assert_eq!(fast.pixels, reference.pixels);
                assert_eq!(fast.state.vram, reference.state.vram);
                assert_eq!(fast.state.depth.data, reference.state.depth.data);
            }

            // A fully rejected draw still schedules scanout unless Q is zero.
            fast.state.depth.test[0] = 1 << 16; // ZTST = NEVER
            fast.dirty = false;
            fast.triangle(a, b, c);
            assert!(fast.dirty);
            fast.dirty = false;
            let [a, b, c] = [a, b, c].map(|mut v| {
                v.stq[2] = 0;
                v
            });
            fast.triangle(a, b, c);
            assert!(!fast.dirty);
            assert_eq!(fast.pixels, reference.pixels);
            assert_eq!(fast.state.vram, reference.state.vram);
            assert_eq!(fast.state.depth.data, reference.state.depth.data);
        }
    }

    #[test]
    fn scaled_difference_fades_from_black_to_the_framebuffer() {
        let mut gs = Graphics::new();
        gs.frame[0] = 1 << 16;
        gs.scissor = [0, 63, 0, 0];
        gs.register(0x42, 0x81).unwrap();
        gs.register(0, 0x46).unwrap();
        for (i, alpha) in [0u8, 8, 64, 120, 128, 255].into_iter().enumerate() {
            let x = i as i32 * 16;
            let at = 4 * i;
            gs.state.vram.resize(at + 4, 0);
            gs.state.vram[at..at + 4].copy_from_slice(&[240, 127, 60, 42]);
            gs.register(1, u64::from(alpha) << 24).unwrap();
            gs.rectangle(x, 0, x + 16, 16, 1);
            let expected = [240u32, 127, 60].map(|c| ((c * u32::from(alpha)) >> 7).min(255) as u8);
            assert_eq!(&gs.pixels[3 * i..3 * i + 3], &expected);
            assert_eq!(&gs.state.vram[at..at + 3], &expected);
            assert_eq!(gs.state.vram[at + 3], alpha);
        }
        gs.state.vram[..4].copy_from_slice(&[220, 40, 90, 0]);
        gs.register(1, u32::from_le_bytes([20, 60, 10, 64]) as u64)
            .unwrap();
        gs.rectangle(0, 0, 16, 16, 1);
        assert_eq!(&gs.state.vram[..4], &[100, 0, 40, 64]);
    }

    #[test]
    fn stq_sprite_uses_both_corners_and_subtracts_only_the_lit_texels() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![0; 512].into();
        gs.state.vram[0..4].copy_from_slice(&[1, 1, 0, 1]);
        gs.state.vram[256..260].copy_from_slice(&[0, 0, 0, 128]);
        gs.state.vram[260..264].copy_from_slice(&[32, 60, 95, 64]);
        gs.pixels[..6].fill(40);
        gs.register(
            6,
            (1 << 37) | (1 << 34) | (2 << 26) | (0x13 << 20) | (1 << 14),
        )
        .unwrap();
        gs.register(0x42, 0x42).unwrap();
        gs.register(3, 0).unwrap(); // stale UV selects texel zero
        gs.prim(0x56).unwrap();
        // The second ST supplies Q=2 for both corners, even across packed RGBA.
        gs.push((0x512 << 64) | (3 << 60) | 2).unwrap();
        for (s, q, x) in [(1.0_f32, 1.0_f32, 0u128), (2.0, 2.0, 32)] {
            gs.push((u128::from(q.to_bits()) << 64) | u128::from(s.to_bits()))
                .unwrap();
            gs.push((128 << 96) | (128 << 64) | (128 << 32) | 128)
                .unwrap();
            gs.push(x | ((x / 2) << 32)).unwrap();
        }
        gs.finish().unwrap();
        assert_eq!(&gs.pixels[..6], &[40, 40, 40, 24, 10, 0]);
        assert_eq!(gs.state.uv, (0, 0));
    }

    #[test]
    fn reglist_sprite_projects_st_and_filters_the_palette() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![0; 512].into();
        gs.state.vram[1] = 1;
        gs.state.vram[260..264].fill(128);
        gs.register(
            6,
            (1 << 37) | (1 << 34) | (1 << 26) | (0x13 << 20) | (1 << 14),
        )
        .unwrap();
        gs.register(8, 5).unwrap();
        gs.register(0x14, 32).unwrap();
        gs.prim(0x16).unwrap();
        gs.register(1, (u64::from(2f32.to_bits()) << 32) | 0x80808080)
            .unwrap();
        gs.register(2, u64::from(1f32.to_bits())).unwrap();
        gs.register(5, 0).unwrap();
        gs.register(2, u64::from(2f32.to_bits())).unwrap();
        gs.register(5, (16 << 16) | 16).unwrap();
        assert_eq!(&gs.pixels[..3], &[64; 3]);
    }

    #[test]
    fn tex1_filters_indexed_sprite_after_palette_lookup_per_context() {
        let mut gs = Graphics::new();
        gs.color = [128; 3];
        gs.state.alpha = 128;
        gs.state.vram = vec![0; 512].into();
        // Two 4-bit indices select opaque white and transparent white.
        gs.state.vram[0] = 0x31;
        gs.state.vram[260..264].copy_from_slice(&[255, 255, 255, 128]);
        gs.state.vram[268..272].copy_from_slice(&[255, 255, 255, 0]);
        for ctx in 0..=1 {
            gs.register(6 + ctx, (1 << 37) | (0x14 << 20) | (1 << 26) | (1 << 34))
                .unwrap();
            gs.register(8 + ctx, 5).unwrap();
        }
        gs.register(0x14, 1 << 5).unwrap();
        gs.register(0x15, 1 << 6).unwrap();
        // Sample halfway across a glyph edge. Nearest picks index 3.
        for (ctx, k, expected) in [
            (0, 0, 127),
            (1, 0, 0),
            (1, 16, 127),
            (0, 16, 0),
            (0, -16, 127),
        ] {
            let filter = gs.state.filter[ctx] & 0xff;
            gs.register(0x14 + ctx as u8, filter | 1 | (((k as u64) & 4095) << 32))
                .unwrap();
            gs.prim(0x156 | (ctx as u64) << 9).unwrap();
            gs.state.uv0 = (16, 8);
            gs.state.uv = (40, 24);
            gs.pixels[..3].fill(0);
            gs.rectangle(0, 0, 16, 16, 0);
            assert_eq!(gs.pixels[..3], [expected; 3]);
        }
    }

    #[test]
    fn filtered_sprite_preserves_centers_and_interpolates_both_axes() {
        let mut gs = Graphics::new();
        gs.color = [128; 3];
        gs.state.alpha = 128;
        gs.prim(0x116).unwrap();
        gs.register(6, (1 << 26) | (1 << 30)).unwrap();
        gs.register(8, 5).unwrap();
        gs.register(0x14, 0x60).unwrap();
        gs.state.vram = vec![0, 0, 0, 0, 200, 0, 0, 0, 0, 160, 0, 0, 200, 160, 240, 0].into();
        gs.state.uv0 = (8, 8);
        gs.state.uv = (40, 40);
        gs.rectangle(0, 0, 64, 64, 0);
        assert_eq!(gs.pixels[..9], [0, 0, 0, 100, 0, 0, 200, 0, 0]);
        let at = (gs.width + 1) * 3;
        assert_eq!(gs.pixels[at..at + 3], [100, 80, 60]);
        let at = (gs.width * 3 + 3) * 3;
        assert_eq!(gs.pixels[at..at + 3], [200, 160, 240]);
    }

    #[test]
    fn packed_bilinear_matches_full_precision_channels() {
        let taps = [
            [0, 255, 37, 128],
            [255, 255, 7, 0],
            [254, 255, 130, 255],
            [1, 255, 249, 64],
        ];
        for u in 0..16 {
            for v in 0..16 {
                let expected = std::array::from_fn(|k| {
                    let [a, b, c, d] = taps.map(|t| i32::from(t[k]));
                    (((a * (16 - u) + b * u) * (16 - v) + (c * (16 - u) + d * u) * v) >> 8) as u8
                });
                assert_eq!(Raster::mix4(u, v, taps), expected);
            }
        }
    }

    #[test]
    fn fractional_sprite_rows_match_live_reads_and_frame_masks() {
        for (format, dst, mask) in [(0, 512, 1), (1, 0, 0), (0, 0, 0x5a000000)] {
            for (u, v) in [(1, -8), (8, 8), (15, 27)] {
                let make = || GsState {
                    prim: 0x116,
                    tex0: (format << 20) | (6 << 26) | (1 << 30) | (1 << 34),
                    vram: (0..1024).map(|i| (i * 37 + i / 256) as u8).collect(),
                    ..Default::default()
                };
                let mut fast = make();
                let mut reference = make();
                let raster = Raster::new(&fast, Some((dst, 64, mask)));
                let mut pixels = [[0; 3]; 31];
                assert!(raster.bilinear_row(&mut fast, &mut pixels, (0, 0), (u, v)));
                for (i, pixel) in pixels.iter().enumerate() {
                    let mut expected = [0; 3];
                    reference.draw::<true>(
                        &raster,
                        (i, 0, 0, 0),
                        &mut expected,
                        [128; 4],
                        u + i as i32 * 16,
                        v,
                    );
                    assert_eq!(*pixel, expected);
                }
                assert_eq!(fast.vram, reference.vram);
                let ahead = Raster::new(&fast, Some((4, 64, 0)));
                assert!(!ahead.bilinear_row(&mut fast, &mut pixels, (0, 0), (u, 8)));
                assert!(!raster.bilinear_row(&mut fast, &mut pixels, (0, 0), (33 * 16 + u, v)));
            }
        }
    }

    #[test]
    fn vertically_filtered_rows_match_ordered_pixel_reads() {
        for (format, dst, mask) in [(0, 512, 0xff000000), (1, 0, 0), (0, 0, 0x5a000000)] {
            for v in [-8, 5, 24] {
                let make = || GsState {
                    prim: 0x116,
                    tex0: (format << 20) | (6 << 26) | (1 << 30) | (1 << 34),
                    vram: (0..1024).map(|i| (i * 37 + i / 256) as u8).collect(),
                    ..Default::default()
                };
                let mut fast = make();
                let mut reference = make();
                let raster = Raster::new(&fast, Some((dst, 64, mask)));
                let mut pixels = [[0; 3]; 31];
                assert!(raster.copy_row(&mut fast, &mut pixels, (2, 0), (0, v)));
                for (i, pixel) in pixels.iter().enumerate() {
                    let mut expected = [0; 3];
                    reference.draw::<true>(
                        &raster,
                        (i + 2, 0, 0, 0),
                        &mut expected,
                        [128; 4],
                        i as i32 * 16,
                        v,
                    );
                    assert_eq!(*pixel, expected);
                }
                assert_eq!(fast.vram, reference.vram);
            }
        }
    }

    #[test]
    fn indexed_sprite_rows_read_live_indices_and_palette() {
        for (format, cld) in [(0x13, 1), (0x14, 0), (0x14, 1)] {
            for dst in [0, 256, 1536] {
                let make = || GsState {
                    prim: 0x156,
                    tex0: (format << 20) | (6 << 26) | (1 << 37) | (1 << 56) | (cld << 61),
                    vram: (0..2048).map(|i| (i * 37 + i / 4) as u8).collect(),
                    ..Default::default()
                };
                let mut fast = make();
                let mut reference = make();
                let raster = Raster::new(&fast, Some((dst, 64, 0)));
                let mut pixels = [[0; 3]; 35];
                assert!(raster.copy_row(&mut fast, &mut pixels, (0, 0), (1, 0)));
                for (i, pixel) in pixels.iter().enumerate() {
                    let mut expected = [0; 3];
                    reference.draw::<false>(
                        &raster,
                        (i, 0, 0, 0),
                        &mut expected,
                        [128; 4],
                        i as i32 + 1,
                        0,
                    );
                    assert_eq!(*pixel, expected);
                }
                assert_eq!(fast.vram, reference.vram);
            }
        }
    }

    #[test]
    fn faded_rgb24_matches_scalar_with_padding_and_tail() {
        check_faded_rgb24(0);
    }

    #[test]
    fn faded_rgb24_matches_scalar_with_texture_alpha() {
        // TCC=RGBA, including DECAL. Compare against the pixel shader
        // so changes to its texture alpha rules also exercise the row path.
        for tfx in 0..4 {
            check_faded_rgb24((1 << 34) | (tfx << 35));
        }
    }

    fn check_faded_rgb24(tex0_mode: u64) {
        for alpha in [0, 1, 33, 127, 129, 255] {
            for (src, dst) in [(0, 256), (256, 0)] {
                let mut st = GsState {
                    prim: 0x156,
                    tex0: (src / 256) | (1 << 20) | (6 << 26) | tex0_mode,
                    vram: (0..512).map(|i| (i * 71 + i / 256 * 53) as u8).collect(),
                    ..Default::default()
                };
                st.depth.test[0] = 3 << 16;
                st.depth.buffer[0] = 1 << 32;
                let mut reference = st.clone();
                let r = Raster::new(&st, Some((dst, 64, 0)));
                let mut out = [[42; 3]; 35];
                assert!(r.copy_row_alpha(&mut st, &mut out, (2, 0), (4, 0), alpha));
                for (x, actual) in out.iter().enumerate() {
                    let mut rgb = [42; 3];
                    reference.draw::<false>(
                        &r,
                        (x + 2, 0, 0, 0),
                        &mut rgb,
                        [128, 128, 128, alpha],
                        x as i32 + 4,
                        0,
                    );
                    assert_eq!(
                        *actual, rgb,
                        "TEX0 mode {tex0_mode:#x}, alpha {alpha}, x {x}"
                    );
                }
                assert_eq!(st.vram, reference.vram);
                let overlap = Raster::new(&st, Some((src as usize, 64, 0)));
                assert!(!overlap.copy_row_alpha(&mut st, &mut out, (2, 0), (4, 0), alpha));
            }
        }
    }

    #[test]
    fn sprite_rows_match_single_pixels_with_alpha_and_frame_masks() {
        for (src, dst) in [(0, 256), (256, 0)] {
            for (format, blend, mask) in [
                (0, 0, 0),
                (0, 0, 0x5a000000),
                (1, 0x40, 0xff000000),
                (0, 0x40, 0),
                (0, 0x40, 0x5a000000),
            ] {
                let make = || {
                    let mut st = GsState {
                        prim: 0x116 | blend,
                        tex0: (src / 256) | (format << 20) | (6 << 26) | (1 << 34),
                        vram: (0..512).map(|i| (i * 37 + i / 256) as u8).collect(),
                        ..Default::default()
                    };
                    st.depth.test[0] = 3 << 16;
                    st.depth.buffer[0] = 1 << 32;
                    st
                };
                let mut fast = make();
                let mut reference = make();
                let raster = Raster::new(&fast, Some((dst, 64, mask)));
                let mut pixels = [[0; 3]; 33];
                assert!(raster.copy_row(&mut fast, &mut pixels, (2, 0), (4, 0)));
                for (i, pixel) in pixels.iter().enumerate() {
                    let mut expected = [0; 3];
                    reference.draw::<false>(
                        &raster,
                        (i + 2, 0, 0, 0),
                        &mut expected,
                        [128; 4],
                        i as i32 + 4,
                        0,
                    );
                    assert_eq!(*pixel, expected);
                }
                assert_eq!(fast.vram, reference.vram);
                assert!(!raster.copy_row(&mut fast, &mut pixels, (2, 0), (63, 0)));
                let overlap = Raster::new(&fast, Some((src as usize, 64, 0)));
                assert!(!overlap.copy_row(&mut fast, &mut pixels, (2, 0), (4, 0)));
            }
        }
    }

    #[test]
    fn local_psmt8h_copy_moves_only_alpha_in_trxpos_order() {
        let mut gs = Graphics::new();
        gs.register(0x50, 0x1b0400001b040000).unwrap();
        gs.register(0x52, 0x10000000040).unwrap();
        // Move 64 x 256 pixels one column right, starting at the right edge.
        gs.register(0x51, (1 << 60) | (1 << 32)).unwrap();
        gs.state.pitches.insert(0, 0x8000);
        gs.state.vram = (0..256 * 256 * 4)
            .map(|i| (i * 17 + i / 1024) as u8)
            .collect();
        let mut expected = gs.state.vram.to_vec();
        for row in expected.as_chunks_mut::<{ 256 * 4 }>().0 {
            for x in (1..=64).rev() {
                row[4 * x + 3] = row[4 * (x - 1) + 3];
            }
        }
        gs.register(0x53, 2).unwrap();
        assert_eq!(&gs.state.vram[..], expected);
    }

    #[test]
    fn local_psmt8h_copy_uses_independent_buffer_strides_and_offsets() {
        let mut gs = Graphics::new();
        gs.register(0x50, 0x1b0200101b010001).unwrap();
        gs.register(0x52, (2 << 32) | 1).unwrap();
        gs.register(0x51, (3 << 48) | (7 << 32) | (1 << 16) | 5)
            .unwrap();
        gs.state.pitches.insert(1, 512);
        gs.state.pitches.insert(16, 512);
        gs.state.vram.resize(1024, 0);
        gs.state.vram[256 + 4 * (64 + 5) + 3] = 55;
        gs.state.vram[256 + 4 * (128 + 5) + 3] = 99;
        gs.register(0x53, 2).unwrap();
        let at = 16 * 256 + 4 * (3 * 128 + 7);
        assert_eq!(&gs.state.vram[at..at + 4], &[0, 0, 0, 55]);
        assert_eq!(gs.state.vram[at + 4 * 128 + 3], 99);

        // Sample the second copied row using the destination's TEX0 stride.
        gs.state.vram[4 * 99..4 * 100].copy_from_slice(&[10, 20, 30, 128]);
        gs.register(6, (3 << 30) | (7 << 26) | (0x1b << 20) | (2 << 14) | 16)
            .unwrap();
        assert_eq!(gs.state.sample(7, 4), [10, 20, 30, 128]);
    }

    #[test]
    fn local_psmt4_copy_uses_rectangle_pitch_and_preserves_adjacent_nibbles() {
        let mut gs = Graphics::new();
        gs.register(0x50, 0x1408300014083000).unwrap();
        gs.register(0x52, 0x1000000020).unwrap();
        gs.register(0x51, (17 << 48) | (33 << 32)).unwrap();
        let base = 0x300000;
        gs.state.vram.resize(base + 33 * 256, 0xab);
        for y in 0..16 {
            gs.state.vram[base + y * 256..base + y * 256 + 16].fill(0x20 + y as u8);
        }
        gs.register(0x53, 2).unwrap();
        for y in 0..16 {
            let at = base + (17 + y) * 256 + 16;
            assert_eq!(gs.state.vram[at], (y as u8) << 4 | 0xb);
            assert_eq!(&gs.state.vram[at + 1..at + 16], &[(y as u8) << 4 | 2; 15]);
            assert_eq!(gs.state.vram[at + 16], 0xa2);
        }
    }

    #[test]
    fn local_indexed_copy_handles_overlap_and_tiled_sources() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![0x21, 0x43, 0x65].into();
        gs.register(0x50, 0x1402000014020000).unwrap();
        gs.register(0x52, (1 << 32) | 5).unwrap();
        gs.register(0x51, (1 << 60) | (1 << 32)).unwrap();
        gs.register(0x53, 2).unwrap();
        assert_eq!(gs.state.vram, [0x11, 0x32, 0x54]);

        gs.state.pitches.insert(0, 0x8000);
        gs.register(0x50, 0x1402000114020000).unwrap();
        gs.register(0x52, (1 << 32) | 1).unwrap();
        gs.register(0x51, 8).unwrap();
        gs.register(0x53, 2).unwrap();
        assert_eq!(gs.state.vram[256], 2);

        gs.register(0x50, 0x1302000113020001).unwrap();
        gs.register(0x52, (2 << 32) | 1).unwrap();
        gs.register(0x51, (1 << 59) | (1 << 48)).unwrap();
        gs.state.vram.resize(385, 0xfe);
        gs.register(0x53, 2).unwrap();
        assert_eq!(gs.state.vram[384], 2);
        assert_eq!(gs.state.vram[512], 0xfe);
    }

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
    fn indexed_view_inside_rgba_upload_replaces_previous_linear_pitch() {
        let mut gs = Graphics::new();
        // The second 32-line page row previously held a linear PSMT8 texture.
        let row = 128 * 32 * 4 / 256;
        gs.register(0x50, (0x13 << 56) | (2 << 48) | (row << 32))
            .unwrap();
        gs.register(0x52, (1 << 32) | 16).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 1).unwrap();
        gs.push(0).unwrap();
        assert_eq!(gs.state.pitches[&(row as u16)], 128);

        // Upload two rows of PSMCT32 pages. Byte 1 of the second row
        // contains PSMT4 texel (8, 0) when TEX0 starts at that row.
        gs.register(0x50, 2 << 48).unwrap();
        gs.register(0x52, (64 << 32) | 128).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 2048).unwrap();
        for i in 0..2048 {
            gs.push(if i == 1024 { 1 << 8 } else { 0 }).unwrap();
        }
        let palette = 2 * row;
        gs.state.vram.resize(palette as usize * 256 + 4, 0);
        gs.state.vram.extend_from_slice(&[10, 20, 30, 128]);
        gs.register(
            6,
            (1 << 61) | (palette << 37) | (8 << 26) | (0x14 << 20) | (4 << 14) | row,
        )
        .unwrap();
        assert_eq!(gs.state.sample(8, 0), [10, 20, 30, 128]);
        assert_eq!(gs.state.sample(0, 0), [0; 4]);
        assert!(!gs.state.pitches.contains_key(&(palette as u16)));

        // Reuse the same memory for linear indices. The second row must
        // no longer use the PSMCT32 word mapping for either index depth.
        for (format, height, byte) in [(0x13, 128, 8), (0x14, 256, 4)] {
            let mut linear = gs.clone();
            linear.register(0x50, (format << 56) | (4 << 48)).unwrap();
            linear.register(0x52, (height << 32) | 256).unwrap();
            linear.register(0x53, 0).unwrap();
            linear.push((2 << 58) | 2048).unwrap();
            for i in 0..2048 {
                linear
                    .push(if i == 1024 { 1 << (8 * byte) } else { 0 })
                    .unwrap();
            }
            linear
                .register(
                    6,
                    (1 << 61) | (palette << 37) | (8 << 26) | (format << 20) | (4 << 14) | row,
                )
                .unwrap();
            assert_eq!(
                linear.state.sample(8, 0),
                [10, 20, 30, 128],
                "format {format:#x}"
            );
        }
    }

    #[test]
    fn offscreen_sprite_fits_last_vram_page_and_preserves_scene_depth() {
        let mut gs = Graphics::new();
        gs.frame[0] = 511 | (1 << 16);
        gs.scissor = [0, 127, 0, 127];
        gs.state.prim = 0x116;
        gs.color = [128; 3];
        gs.state.alpha = 128;
        gs.state.tex0 = (1 << 14) | (6 << 26) | (6 << 30);
        gs.state.filter[0] = 32;
        gs.state.clamp[0] = 5;
        gs.state.uv0 = (8, 8);
        gs.state.uv = (40, 40);
        gs.state.vram = [12, 34, 56, 128].repeat(64 * 64).into();
        gs.state.depth.test[0] = (3 << 16) | 0x1ff1; // ALWAYS, NEVER + FB_ONLY
        gs.state.depth.fill(0, 0, 42, 2048);
        let depth = gs.state.depth.data.clone();

        // The exclusive endpoint lands exactly on the end of VRAM.
        gs.rectangle(62 * 16, 30 * 16, 64 * 16, 32 * 16, 99);
        assert_eq!(gs.state.vram.len(), 4 * 1024 * 1024);
        let last = gs.state.vram.len() - 4;
        assert_eq!(&gs.state.vram[last..], &[12, 34, 56, 128]);
        assert_eq!(gs.state.depth.data, depth);
        assert!(gs.target_for_bounds(64, 33).is_none());

        // FB_ONLY must not bypass the depth comparison.
        gs.state.depth.test[0] = (5 << 16) | 0x1001;
        gs.color = [0; 3];
        gs.rectangle(62 * 16, 30 * 16, 64 * 16, 32 * 16, 41);
        assert_eq!(&gs.state.vram[last..], &[12, 34, 56, 128]);
        gs.rectangle(62 * 16, 30 * 16, 64 * 16, 32 * 16, 43);
        assert_eq!(&gs.state.vram[last..], &[0, 0, 0, 128]);
        assert_eq!(gs.state.depth.data, depth);
    }

    #[test]
    fn alpha_clears_match_ordered_fragments_with_read_only_depth() {
        for (test, alpha) in [(0x31001, 128), (0x51001, 0), (0x51001, 201)] {
            let mut gs = Graphics::new();
            gs.frame[0] = (0xffffff << 32) | (1 << 16);
            gs.state.depth.test[0] = test;
            gs.state.depth.buffer[0] = 1 << 24;
            gs.state.depth.data = (0..256u32).flat_map(|i| (i % 3).to_le_bytes()).collect();
            gs.state.prim = 6;
            gs.state.alpha = alpha;
            gs.color = [21, 172, 77];
            gs.state.vram = [41, 42, 43, 44].repeat(256).into();
            gs.pixels.fill(55);
            let mut reference = gs.clone();
            let target = reference.target_for_bounds(34, 4);
            let raster = Raster::new(&reference.state, target);
            let z = 0xff00_0001;
            gs.rectangle(16, 16, 34 * 16, 4 * 16, z);
            for y in 1..4 {
                for x in 1..34 {
                    let at = 3 * (y * reference.width + x);
                    reference.state.draw::<false>(
                        &raster,
                        (x, y, z, 0),
                        &mut reference.pixels[at..at + 3],
                        [21, 172, 77, alpha],
                        0,
                        0,
                    );
                }
            }
            assert_eq!(gs.state.vram, reference.state.vram);
            assert_eq!(gs.pixels, reference.pixels);
            assert_eq!(gs.state.depth.data, reference.state.depth.data);
        }
    }

    #[test]
    fn transparent_flat_sprite_clears_only_unmasked_alpha() {
        let mut gs = Graphics::new();
        gs.state.prim = 0x46; // sprite, alpha blending enabled
        gs.state.blend[0] = 0x44;
        gs.state.alpha = 0;
        gs.state.depth.test[0] = 0x30003; // alpha and depth always pass
        gs.state.vram = [17, 33, 55, 128].repeat(64).into();
        for (mask, alpha) in [(0xff00_0000u64, 128), (0, 0)] {
            gs.frame[0] = (mask << 32) | (1 << 16);
            gs.rectangle(0, 0, 16, 16, 0);
            assert_eq!(&gs.state.vram[..4], &[17, 33, 55, alpha]);
            assert_eq!(gs.state.vram[7], 128);
        }
    }

    #[test]
    fn transparent_sprite_obeys_alpha_fail_write_controls() {
        for (fail, alpha, depth) in [
            (0, 128, 7),  // KEEP
            (1, 0, 7),    // FB_ONLY
            (2, 128, 42), // ZB_ONLY
            (3, 128, 7),  // RGB_ONLY
        ] {
            let mut gs = Graphics::new();
            gs.state.prim = 0x46;
            gs.state.blend[0] = 0x44;
            gs.state.alpha = 0;
            gs.frame[0] = 1 << 16;
            gs.state.depth.test[0] = 0x30001 | (fail << 12); // ATST=NEVER, ZTST=ALWAYS
            gs.state.depth.fill(0, 0, 7, 1);
            gs.state.vram = [17, 33, 55, 128].repeat(64).into();
            gs.rectangle(0, 0, 16, 16, 42);
            assert_eq!(&gs.state.vram[..4], &[17, 33, 55, alpha], "AFAIL={fail}");
            assert_eq!(gs.state.depth.data[0], depth, "AFAIL={fail}");
        }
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
    fn z24_transfers_pack_depth_across_rows_and_qwords() {
        let mut gs = Graphics::new();
        let buffer = (0x31 << 24) | (2 << 16) | 32;
        let xy = (1 << 16) | 3;
        gs.state.depth.buffer[0] = (1 << 24) | 1;
        gs.state.depth.fill(0, 131, 0x030201, 3);
        gs.state.depth.fill(0, 259, 0x060504, 3);
        gs.register(0x50, buffer).unwrap();
        gs.register(0x51, xy).unwrap();
        gs.register(0x52, (2 << 32) | 3).unwrap();
        gs.register(0x53, 1).unwrap();
        assert_eq!(gs.readback_qwords().unwrap(), 2);
        let first = gs.read_image().unwrap();
        assert_eq!(first, [1, 2, 3, 1, 2, 3, 1, 2, 3, 4, 5, 6, 4, 5, 6, 4]);
        assert_eq!(gs.readback_qwords().unwrap(), 1);
        let last = gs.read_image().unwrap();
        assert_eq!(&last[..2], &[5, 6]);
        assert_eq!(&last[2..], &[0; 14]);
        assert_eq!(gs.readback_qwords().unwrap(), 0);

        gs.register(0x50, buffer << 32).unwrap();
        gs.register(0x51, xy << 32).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 2).unwrap();
        gs.push(u128::from_le_bytes([7; 16])).unwrap();
        gs.push(u128::from_le_bytes([8; 16])).unwrap();
        let end = 8192 + 4 * 262;
        assert_eq!(&gs.state.depth.data[end - 4..end], &[7, 8, 8, 0]);
        assert_eq!(&gs.state.depth.data[end - 16..end - 12], &[0; 4]);
        assert_eq!(&gs.state.vram[end - 4..end], &[0; 4]);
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
    fn tex2_reuses_compact_palette_until_a_full_palette_replaces_it() {
        let mut gs = Graphics::new();
        let cbp = 1 << 37;
        gs.register(0x50, (1 << 48) | (1 << 32)).unwrap();
        gs.register(0x52, (2 << 32) | 8).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 4).unwrap();
        for i in 0..4 {
            gs.push(if i == 3 { 0x80808080 << 64 } else { 0 }).unwrap();
        }
        gs.state.vram[0] = 14;
        gs.register(6, cbp | (1 << 61) | (0x14 << 20) | (1 << 14))
            .unwrap();
        gs.register(0x16, cbp | (2 << 61) | (0x13 << 20)).unwrap();
        gs.register(0x16, cbp | (0x14 << 20)).unwrap();
        assert_eq!(gs.state.sample(0, 0), [128; 4]);
        assert_eq!(
            Raster::new(&gs.state, None).linear_entry(&gs.state.vram, 0),
            14
        );

        // A write just beyond the 16 palette entries shares the same DBP.
        gs.register(0x51, 16 << 32).unwrap();
        gs.register(0x52, (1 << 32) | 1).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 1).unwrap();
        gs.push(0).unwrap();
        assert_eq!(gs.state.sample(0, 0), [128; 4]);
        gs.register(0x51, 0).unwrap();

        // In a 16x16 CSM1 upload, index 14 is stored at word 22.
        gs.register(0x52, (16 << 32) | 16).unwrap();
        gs.register(0x53, 0).unwrap();
        gs.push((2 << 58) | 64).unwrap();
        for i in 0..64 {
            gs.push(if i == 5 { 0x40404040 << 64 } else { 0 }).unwrap();
        }
        assert_eq!(gs.state.sample(0, 0), [64; 4]);
    }

    #[test]
    fn high_nibble_texture_reuses_banked_csm1_palette() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![0; 512].into();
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
    fn reglist_empty_sprite_latches_unused_tex0_and_finishes_packet() {
        let mut gs = Graphics::new();
        gs.prim(0x156).unwrap();
        gs.push(0x0053_5316_6400_0000_0000_8001).unwrap();
        gs.push(0x0000_0001_0680_8080_c49b_b8ac_c5e1_2ab3).unwrap();
        for _ in 0..2 {
            gs.push(0xffff_fffe_73c0_6fc0_0000_0000_0000_0000).unwrap();
        }
        gs.finish().unwrap();
        assert_eq!(gs.state.tex0, 0xc49b_b8ac_c5e1_2ab3);
        assert!(!gs.dirty);
        assert!(gs.first.is_none());
    }

    #[test]
    fn unsupported_texture_cannot_write_color_or_depth_and_tex2_can_repair_it() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![255; 256].into();
        gs.register(1, 0x80808080).unwrap();
        for ctx in 0..=1 {
            gs.prim(0x116 | (u64::from(ctx) << 9)).unwrap();
            gs.register(6 + ctx, 0x1e << 20).unwrap();
            gs.rectangle(0, 0, 16, 16, 7);
            assert!(!gs.dirty);
            assert!(gs.state.depth.data.is_empty());
            assert_eq!(&gs.pixels[..3], &[0; 3]);
            gs.register(0x16 + ctx, 0).unwrap();
            gs.rectangle(0, 0, 16, 16, 7);
            assert_eq!(&gs.pixels[..3], &[255; 3]);
            gs.pixels.fill(0);
            gs.dirty = false;
        }
    }

    #[test]
    fn xyzf_interpolates_fog_independently_of_flat_color() {
        let mut gs = Graphics::new();
        gs.register(0x3d, 0xff_80_40).unwrap();
        gs.register(0, 3 | FGE).unwrap();
        gs.register(1, 0x80_20_40_80).unwrap();
        gs.register(4, 0).unwrap();
        gs.register(4, (128 << 56) | 32).unwrap();
        gs.register(4, (128 << 56) | (32 << 16)).unwrap();
        // The pixel center (8, 8) has weights 1/2, 1/4, 1/4 and F=64.
        assert_eq!(&gs.pixels[..3], &[79, 111, 198]);
    }

    #[test]
    fn sprite_uses_latched_packed_fog_before_blending() {
        let mut gs = Graphics::new();
        gs.register(0x3d, 0x40_20_10).unwrap();
        gs.register(0, 6 | FGE | 0x40).unwrap();
        gs.register(1, 0x40_80_80_80).unwrap();
        // With no fog contribution the alpha blend must still run.
        gs.register(4, 0).unwrap();
        gs.register(4, (255 << 56) | (16 << 16) | 16).unwrap();
        assert_eq!(&gs.pixels[..3], &[64; 3]);
        gs.pixels[..3].fill(0);
        gs.register(4, 255 << 56).unwrap();
        gs.push((10 << 64) | (1 << 60) | 1).unwrap();
        gs.push(128 << 100).unwrap();
        gs.register(5, (16 << 16) | 16).unwrap();
        assert_eq!(&gs.pixels[..3], &[35, 39, 47]);
        gs.register(10, 0).unwrap();
        gs.register(1, 0x80_80_80_80).unwrap();
        gs.register(5, 0).unwrap();
        gs.register(5, (16 << 16) | 16).unwrap();
        assert_eq!(&gs.pixels[..3], &[16, 32, 64]);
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
        assert!(gs.tick().unwrap());
        assert_eq!(gs.frames, 0);
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 8, 8);
        gs.write(0x12001000, 8, 4).unwrap();
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 8, 0);
        gs.write(0x12000000, 1, 8).unwrap();
        gs.field_ticks = 4_920_114;
        assert!(gs.tick().unwrap());
        assert_eq!(gs.frames, 1);
    }

    #[test]
    fn scanout_zeroes_unwritten_parts_of_the_display_buffer() {
        let mut gs = Graphics::new();
        gs.write(0x12000000, 1, 8).unwrap();
        gs.write(0x12000070, 1 << 9, 8).unwrap();
        gs.write(0x12000080, (1 << 32) | (1 << 44), 8).unwrap();
        assert!(!gs.dirty);
        gs.state.vram = vec![12, 34, 56, 128].into();
        gs.pixels.fill(99);
        gs.scanout();
        assert_eq!(gs.pixels, vec![12, 34, 56, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(gs.state.vram.len(), 4);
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
    fn indexed_uploads_share_a_pitch_across_rows_and_image_packets() {
        let mut gs = Graphics::new();
        gs.register(0x50, (0x13 << 56) | (2 << 48)).unwrap();
        gs.register(0x52, (3 << 32) | 12).unwrap();
        // Two adjacent PSMT8 rectangles. Neither rows nor packets are
        // aligned to each other. The last qword contains padding.
        for x in [0u64, 12] {
            gs.register(0x51, (x << 32) | (1 << 48)).unwrap();
            gs.register(0x53, 0).unwrap();
            for q in 0..3 {
                gs.push((2 << 58) | 1).unwrap();
                let bytes = std::array::from_fn(|i| x as u8 * 4 + q * 16 + i as u8 + 1);
                gs.push(u128::from_le_bytes(bytes)).unwrap();
            }
        }
        assert_eq!(gs.state.pitches[&0], 128);
        assert_eq!(gs.state.vram.len(), 3 * 128 + 24);
        for (i, &value) in gs.state.vram.iter().enumerate() {
            let (x, y) = (i % 128, i / 128);
            let expected = if y == 0 || x >= 24 {
                0
            } else {
                (x / 12 * 48 + (y - 1) * 12 + x % 12 + 1) as u8
            };
            assert_eq!(value, expected, "at ({x}, {y})");
        }
        // Texture reads must see the uploaded row pitch too.
        gs.state.vram.resize(1024, 0);
        gs.state.vram[516..520].copy_from_slice(&[1, 2, 3, 128]);
        gs.register(
            6,
            (2 << 37) | (6 << 30) | (6 << 26) | (0x13 << 20) | (2 << 14),
        )
        .unwrap();
        assert_eq!(gs.state.sample(0, 1), [1, 2, 3, 128]);
        // Read the second rectangle as packed bytes across qword boundaries.
        gs.register(0x50, (0x13 << 24) | (2 << 16)).unwrap();
        gs.register(0x51, 12 | (1 << 16)).unwrap();
        gs.register(0x53, 1).unwrap();
        let mut bytes = Vec::new();
        for _ in 0..3 {
            bytes.extend(gs.read_image().unwrap());
        }
        assert_eq!(&bytes[..36], &(49..=84).collect::<Vec<u8>>());
        assert_eq!(&bytes[36..], &[0; 12]);
        assert!(gs.read_image().is_err());
    }

    #[test]
    fn indexed_transfer_checks_last_strided_row_in_both_directions() {
        let mut gs = Graphics::new();
        gs.register(0x50, (0x13 << 56) | (2 << 48) | (0x3fff << 32))
            .unwrap();
        gs.register(0x52, (3 << 32) | 16).unwrap();
        assert!(gs.register(0x53, 0).is_err());
        gs.register(0x50, (0x13 << 24) | (2 << 16) | 0x3fff)
            .unwrap();
        assert!(gs.register(0x53, 1).is_err());
        assert!(gs.state.vram.is_empty());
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
