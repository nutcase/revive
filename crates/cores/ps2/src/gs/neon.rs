//! Interpolate four covered samples in parallel. Overlapping texture and
//! framebuffer accesses still retire left to right.
use super::{
    FGE, GENERAL, Graphics, INDEXED_ADD, INDEXED_CLAMP, INDEXED_OPAQUE, INDEXED_REPEAT,
    INDEXED_SUBTRACT, LINEAR_OVER, RGBA_OVER, Raster, Triangle, indexed8_column, indexed8_combine,
    indexed8_row,
};
use std::arch::aarch64::*;
#[cfg(target_os = "macos")]
pub(in crate::gs) mod additive;
#[cfg(target_os = "macos")]
mod overlay;
#[cfg(target_os = "macos")]
pub(in crate::gs) mod parallel;

#[target_feature(enable = "neon")]
fn colors(tri: &Triangle, weights: [int32x4_t; 3], inverse: u32) -> [[u8; 4]; 4] {
    if tri.flat {
        return [tri.last; 4];
    }
    let channel = |i: usize| {
        interpolate_byte(
            weights,
            [tri.a.color[i], tri.b.color[i], tri.c.color[i]],
            tri.area,
            inverse,
        )
    };
    let rg = vsliq_n_u32::<8>(channel(0), channel(1));
    let ba = vsliq_n_u32::<8>(channel(2), channel(3));
    let packed = vsliq_n_u32::<16>(rg, ba);
    // SAFETY: Four little-endian u32 lanes each contain one RGBA pixel.
    unsafe { std::mem::transmute::<uint32x4_t, [[u8; 4]; 4]>(packed) }
}

#[target_feature(enable = "neon")]
fn interpolate_byte(
    weights: [int32x4_t; 3],
    values: [u8; 3],
    area: i64,
    inverse: u32,
) -> uint32x4_t {
    let [x, y, z] = weights;
    // Large triangles can overflow a 32-bit color numerator. The
    // weighted sum fits in 39 bits, so f64 represents it exactly.
    // Any non-integer quotient is at least 1/area from an integer,
    // well beyond the rounding error of division for values <= 255.
    if area >= 1 << 24 {
        return interpolate(weights, values.map(f64::from), area);
    }
    // Nonnegative weights sum to area. With area < 2^24, even
    // 256 * area fits in u32, including the correction below.
    let sum = vreinterpretq_u32_s32(vaddq_s32(
        vaddq_s32(
            vmulq_n_s32(x, values[0].into()),
            vmulq_n_s32(y, values[1].into()),
        ),
        vmulq_n_s32(z, values[2].into()),
    ));
    // ceil(2^32 / area) overestimates the quotient by at most one.
    // Add the comparison mask (-1) only for a rounded-up result.
    let high = |s| vshrn_n_u64::<32>(vmull_n_u32(s, inverse));
    let estimate = vcombine_u32(high(vget_low_u32(sum)), high(vget_high_u32(sum)));
    vaddq_u32(estimate, vcgtq_u32(vmulq_n_u32(estimate, area as u32), sum))
}

#[target_feature(enable = "neon")]
fn apply_fog(src: uint8x16_t, fog: uint32x4_t, color: [u8; 3]) -> uint8x16_t {
    // Use the unmodified source at F=255 and in the alpha byte.
    let f = vreinterpretq_u8_u32(vorrq_u32(
        vmulq_n_u32(fog, 0x010101),
        vdupq_n_u32(0xff000000),
    ));
    let [r, g, b] = color;
    let far = vreinterpretq_u8_u32(vdupq_n_u32(u32::from_le_bytes([r, g, b, 0])));
    // Truncate each product separately, as in Raster::shade.
    let scale = |a, b| {
        vcombine_u8(
            vshrn_n_u16::<8>(vmull_u8(vget_low_u8(a), vget_low_u8(b))),
            vshrn_n_u16::<8>(vmull_high_u8(a, b)),
        )
    };
    let mixed = vaddq_u8(scale(src, f), scale(far, vmvnq_u8(f)));
    let mixed = vbslq_u8(vceqzq_u8(f), far, mixed);
    vbslq_u8(vceqq_u8(f, vdupq_n_u8(255)), src, mixed)
}

#[target_feature(enable = "neon")]
fn interpolate(weights: [int32x4_t; 3], values: [f64; 3], area: i64) -> uint32x4_t {
    let [x, y, z] = weights;
    // Keep the scalar evaluation order and double precision. Converting
    // the interpolated depths to single precision changes Z comparisons.
    let half = |a, b, c| {
        let widen = |w| vcvtq_f64_s64(vmovl_s32(w));
        let sum = vaddq_f64(
            vaddq_f64(
                vmulq_n_f64(widen(a), values[0]),
                vmulq_n_f64(widen(b), values[1]),
            ),
            vmulq_n_f64(widen(c), values[2]),
        );
        vqmovn_u64(vcvtq_u64_f64(vdivq_f64(sum, vdupq_n_f64(area as f64))))
    };
    let low = half(vget_low_s32(x), vget_low_s32(y), vget_low_s32(z));
    let high = half(vget_high_s32(x), vget_high_s32(y), vget_high_s32(z));
    vcombine_u32(low, high)
}

#[target_feature(enable = "neon")]
fn depth(tri: &Triangle, weights: [int32x4_t; 3]) -> [u32; 4] {
    let z = interpolate(
        weights,
        [tri.a, tri.b, tri.c].map(|v| f64::from(v.z)),
        tri.area,
    );
    // SAFETY: The vector and array have the same four u32 lanes.
    unsafe { std::mem::transmute::<uint32x4_t, [u32; 4]>(z) }
}

// Only group reads ahead of writes if neither indices nor CLUT alias this row.
struct BlendSpan {
    depth_start: usize,
    z_mask: u32,
}

impl BlendSpan {
    fn new<const MODE: u8>(
        gs: &Graphics,
        raster: &Raster,
        offset: usize,
        count: usize,
    ) -> Option<Self> {
        let depth = &gs.state.depth;
        // Masked Z passes still compare against the old depth. Only the
        // unmasked modes below may update the depth vector.
        let masked = depth.buffer[raster.ctx] >> 32 != 0;
        let test = raster.test >> 16 & 7;
        let supported = match MODE {
            INDEXED_ADD | INDEXED_SUBTRACT => matches!(test, 3 | 5 | 7) && masked,
            INDEXED_OPAQUE | RGBA_OVER => matches!(test, 3 | 5 | 7) && !masked,
            LINEAR_OVER => matches!(test, 3 | 5 | 7),
            INDEXED_CLAMP | INDEXED_REPEAT => test == 3 && !masked,
            _ => false,
        };
        if !supported {
            return None;
        }
        let end = raster.target.unwrap().0 + 4 * (offset + count);
        let palette = ((raster.tex >> 37) & 0x3fff) as usize * 256;
        let (depth_start, z_mask) = depth.address(raster.ctx, offset, u32::MAX);
        if end > raster.base
            || MODE != RGBA_OVER && end > palette
            || depth_start + 4 * count > depth.data.len().min(1 << 22)
        {
            return None;
        }
        Some(Self {
            depth_start,
            z_mask,
        })
    }
}

#[target_feature(enable = "neon")]
fn modulate(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
    let lo = vmull_u8(vget_low_u8(a), vget_low_u8(b));
    let hi = vmull_high_u8(a, b);
    vcombine_u8(vqshrn_n_u16::<7>(lo), vqshrn_n_u16::<7>(hi))
}

// Compute old + floor((src - old) * alpha / 128). Splitting by
// sign lets both magnitudes use unsigned 16-bit products. Negative
// contributions round away from zero before saturating subtraction.
#[target_feature(enable = "neon")]
fn over(old: uint8x16_t, src: uint8x16_t, alpha: uint8x16_t) -> uint8x16_t {
    let up = modulate(vqsubq_u8(src, old), alpha);
    subtract(vqaddq_u8(old, up), vqsubq_u8(old, src), alpha)
}

#[target_feature(enable = "neon")]
fn subtract(old: uint8x16_t, down: uint8x16_t, alpha: uint8x16_t) -> uint8x16_t {
    let ceil = |v| vqshrn_n_u16::<7>(vaddq_u16(v, vdupq_n_u16(127)));
    let lo = vmull_u8(vget_low_u8(down), vget_low_u8(alpha));
    let hi = vmull_high_u8(down, alpha);
    vqsubq_u8(old, vcombine_u8(ceil(lo), ceil(hi)))
}

#[target_feature(enable = "neon")]
fn broadcast_alpha(src: uint8x16_t) -> uint8x16_t {
    // SAFETY: The shuffle table has one byte for every channel.
    unsafe {
        vqtbl1q_u8(
            src,
            vld1q_u8([3, 3, 3, 3, 7, 7, 7, 7, 11, 11, 11, 11, 15, 15, 15, 15].as_ptr()),
        )
    }
}

#[target_feature(enable = "neon")]
fn blend_pixels<const MODE: u8>(
    dst: &mut [u8; 16],
    rgb: &mut [u8; 12],
    src: uint8x16_t,
    pass: uint32x4_t,
    reference: u8,
) -> uint32x4_t {
    // SAFETY: The input arrays each hold a full 16-byte vector. RGB24 has
    // exactly 12 bytes, so only copy the packed prefix of the result.
    unsafe {
        let old = vld1q_u8(dst.as_ptr());
        let alpha = broadcast_alpha(src);
        let sum = if matches!(MODE, INDEXED_OPAQUE | GENERAL) {
            src
        } else if MODE == INDEXED_ADD {
            vqaddq_u8(old, modulate(src, alpha))
        } else if MODE == INDEXED_SUBTRACT {
            subtract(old, src, alpha)
        } else {
            over(old, src, alpha)
        };
        // A failed alpha test leaves VRAM unchanged, but still copies its RGB to
        // the display. A rejected Z or Q leaves both destinations untouched.
        // The unblended FB_ONLY path also writes zero-alpha samples.
        let write = if MODE == GENERAL {
            vreinterpretq_u8_u32(pass)
        } else {
            vandq_u8(
                vreinterpretq_u8_u32(pass),
                vcgtq_u8(alpha, vdupq_n_u8(reference)),
            )
        };
        let mixed = vbslq_u8(vreinterpretq_u8_u32(vdupq_n_u32(0xff000000)), src, sum);
        let out = vbslq_u8(write, mixed, old);
        vst1q_u8(dst.as_mut_ptr(), out);
        let indices =
            vld1q_u8([0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 255, 255, 255, 255].as_ptr());
        if matches!(MODE, INDEXED_SUBTRACT | LINEAR_OVER) && vminvq_u32(pass) == u32::MAX {
            let packed = vqtbl1q_u8(out, indices);
            rgb.copy_from_slice(&std::mem::transmute::<uint8x16_t, [u8; 16]>(packed)[..12]);
            return vreinterpretq_u32_u8(write);
        }
        let mut prev = [0; 16];
        prev[..12].copy_from_slice(rgb);
        let packed = vbslq_u8(
            vqtbl1q_u8(vreinterpretq_u8_u32(pass), indices),
            vqtbl1q_u8(out, indices),
            vld1q_u8(prev.as_ptr()),
        );
        vst1q_u8(prev.as_mut_ptr(), packed);
        rgb.copy_from_slice(&prev[..12]);
        vreinterpretq_u32_u8(write)
    }
}

pub(super) fn fade_rgb24(
    src: &[[u8; 4]],
    dst: &mut [[u8; 4]],
    pixels: &mut [[u8; 3]],
    alpha: u8,
) -> usize {
    let mut done = 0;
    for ((input, output), scan) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
        .zip(pixels.as_chunks_mut::<4>().0)
    {
        // SAFETY: Each RGBA group holds 16 bytes. NEON is required by this module.
        unsafe {
            let rgb = vld1q_u8(input.as_ptr().cast());
            let rgba = vbslq_u8(
                vreinterpretq_u8_u32(vdupq_n_u32(0xff000000)),
                vdupq_n_u8(alpha),
                rgb,
            );
            blend_pixels::<LINEAR_OVER>(
                output.as_flattened_mut().try_into().unwrap(),
                scan.as_flattened_mut().try_into().unwrap(),
                rgba,
                vdupq_n_u32(u32::MAX),
                0,
            );
        }
        done += 4;
    }
    done
}

// Four adjacent magnified samples often fit in a single four-texel
// window. Build the two byte shuffles once and reuse them on each row.
pub(super) struct ScaledQuad {
    start: usize,
    left: [u8; 16],
    right: [u8; 16],
    fx: [i32; 4],
}

impl ScaledQuad {
    pub(super) fn new(xs: &[(usize, usize, u64); 4], width: usize) -> Option<Self> {
        let start = xs.iter().map(|x| x.0).min()?.min(width.checked_sub(4)?);
        if xs.iter().any(|x| x.1 >= start + 4) {
            return None;
        }
        let indices =
            |cols: [usize; 4]| std::array::from_fn(|i| (4 * (cols[i / 4] - start) + i % 4) as u8);
        Some(Self {
            start,
            left: indices(xs.map(|x| x.0)),
            right: indices(xs.map(|x| x.1)),
            fx: xs.map(|x| x.2 as i32),
        })
    }

    #[inline]
    pub(super) fn draw(
        &self,
        rows: [&[[u8; 4]]; 2],
        v: i32,
        color: [u8; 4],
        out: &mut [[u8; 4]; 4],
        rgb: &mut [[u8; 3]; 4],
    ) {
        // SAFETY: Each row slice contains four RGBA texels, each
        // shuffle has 16 bytes and this module requires NEON.
        unsafe {
            let [top, bottom] = rows.map(|row| {
                let window = &row[self.start..self.start + 4];
                vld1q_u8(window.as_ptr().cast())
            });
            let l = vld1q_u8(self.left.as_ptr());
            let r = vld1q_u8(self.right.as_ptr());
            let tex = interpolate_quad(
                self.fx,
                [v; 4],
                [
                    vqtbl1q_u8(top, l),
                    vqtbl1q_u8(top, r),
                    vqtbl1q_u8(bottom, l),
                    vqtbl1q_u8(bottom, r),
                ],
            );
            blend_pixels::<LINEAR_OVER>(
                out.as_flattened_mut().try_into().unwrap(),
                rgb.as_flattened_mut().try_into().unwrap(),
                modulate(
                    vld1q_u8(tex.as_ptr().cast()),
                    vld1q_u8([color; 4].as_ptr().cast()),
                ),
                vdupq_n_u32(u32::MAX),
                0,
            );
        }
    }
}

// At integral U only the vertical bilinear weights contribute. Keep the
// framebuffer alpha and publish the same RGB to the scanout buffer.
#[cfg(target_os = "macos")]
#[inline]
pub(super) fn vertical_copy(
    out: &mut [[u8; 4]],
    rgb: &mut [[u8; 3]],
    top: &[[u8; 4]],
    bottom: &[[u8; 4]],
    fy: u8,
) {
    let n = out.len();
    assert_eq!(n, rgb.len());
    assert_eq!(n, top.len());
    assert_eq!(n, bottom.len());
    debug_assert!(fy < 16);
    let end = n & !3;
    // SAFETY: This module requires NEON. Each iteration has four complete
    // RGBA pixels in all three rows. RGB24 receives only the first 12 bytes.
    unsafe {
        let weight = vdup_n_u8(fy);
        let inverse = vdup_n_u8(16 - fy);
        let alpha = vreinterpretq_u8_u32(vdupq_n_u32(0xff00_0000));
        let indices =
            vld1q_u8([0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 255, 255, 255, 255].as_ptr());
        let mix = |a, b| vshrn_n_u16::<4>(vmlal_u8(vmull_u8(a, inverse), b, weight));
        for i in (0..end).step_by(4) {
            let a = vld1q_u8(top[i..].as_ptr().cast());
            let b = vld1q_u8(bottom[i..].as_ptr().cast());
            let color = vcombine_u8(
                mix(vget_low_u8(a), vget_low_u8(b)),
                mix(vget_high_u8(a), vget_high_u8(b)),
            );
            let dst = out[i..].as_mut_ptr().cast();
            vst1q_u8(dst, vbslq_u8(alpha, vld1q_u8(dst), color));
            let packed = vqtbl1q_u8(color, indices);
            rgb[i..i + 4]
                .as_flattened_mut()
                .copy_from_slice(&std::mem::transmute::<uint8x16_t, [u8; 16]>(packed)[..12]);
        }
    }
    for i in end..n {
        let column = Raster::column(top[i], bottom[i], u64::from(fy));
        let color = Raster::mix_columns(column, 0, 0).to_le_bytes();
        out[i][..3].copy_from_slice(&color[..3]);
        rgb[i].copy_from_slice(&color[..3]);
    }
}

// Linear PSMT8 with repeat on both axes. Keep the four neighbors of
// each texel together so a quad needs four contiguous loads instead
// of 16 dependent index and palette lookups. Only retain one texture.
#[derive(Default, Clone)]
pub(super) struct Repeat8 {
    indices: Vec<u8>,
    palette: Vec<[u8; 4]>,
    taps: Vec<[[u8; 4]; 4]>,
    shift: u32,
    previous: Option<(usize, usize, usize, usize)>,
}

impl Repeat8 {
    pub(super) fn prepare(&mut self, r: &Raster, vram: &[u8], width: usize, bottom: usize) -> bool {
        self.prepare_for_draws(r, vram, width, bottom, false)
    }

    fn prepare_for_draws(
        &mut self,
        r: &Raster,
        vram: &[u8],
        width: usize,
        bottom: usize,
        batch: bool,
    ) -> bool {
        if !r.linear || r.tex >> 20 & 63 != 0x13 || !matches!(r.clamp & 15, 0 | 5) {
            return false;
        }
        let shift = (r.tex >> 26 & 15) as u32;
        let w = 1usize << shift;
        let h = 1usize << (r.tex >> 30 & 15);
        // Only expand a full 256x256 texture when the entire batch can
        // share one validation and the same cache of bilinear neighbors.
        let limit = if batch { 64 * 1024 } else { 32 * 1024 };
        if w != r.stride || w * h > limit {
            return false;
        }
        let Some((base, stride, _)) = r.target else {
            return false;
        };
        let pal = (r.tex >> 37 & 0x3fff) as usize * 64;
        // A triangle sampling its own writes must use live VRAM.
        if base + 4 * (bottom * stride + width) > r.base.min(pal * 4) {
            return false;
        }
        // Avoid expanding textures used by a single primitive.
        let key = (r.base, pal, w, h);
        if self.previous.replace(key) != Some(key) && !batch {
            return false;
        }
        let Some(indices) = vram.get(r.base..r.base + w * h) else {
            return false;
        };
        let Some(palette) = vram.as_chunks::<4>().0.get(pal..pal + 256) else {
            return false;
        };
        // Transfers and rendering can change either source at any time
        // between primitives, including through a different VRAM view.
        if self.shift == shift && self.indices == indices && self.palette == palette {
            return true;
        }
        self.shift = shift;
        self.indices.clear();
        self.indices.extend_from_slice(indices);
        self.palette.clear();
        self.palette.extend_from_slice(palette);
        self.taps.clear();
        self.taps.extend((0..w * h).map(|i| {
            let j = if (i + 1) & (w - 1) == 0 {
                i + 1 - w
            } else {
                i + 1
            };
            let fetch = |at| palette[super::palette_entry(indices[at] as usize, true)];
            [
                fetch(i),
                fetch(j),
                fetch((i + w) & (w * h - 1)),
                fetch((j + w) & (w * h - 1)),
            ]
        }));
        true
    }

    #[inline]
    #[target_feature(enable = "neon")]
    // Clamp and repeat agree when all four taps stay inside the texture.
    // Unsigned comparisons reject negative coordinates as well.
    fn interior(&self, u: [i32; 4], v: [i32; 4]) -> bool {
        let within = |a: [i32; 4], n: usize| {
            // SAFETY: Four initialized i32 coordinates fill one vector.
            let coords = unsafe { vld1q_u32(a.as_ptr().cast()) };
            vcltq_u32(coords, vdupq_n_u32(((n - 1) * 16) as u32))
        };
        vminvq_u32(vandq_u32(
            within(u, 1 << self.shift),
            within(v, self.taps.len() >> self.shift),
        )) != 0
    }
    #[inline]
    #[target_feature(enable = "neon")]
    fn sample(&self, u: [i32; 4], v: [i32; 4]) -> [[u8; 4]; 4] {
        // Both dimensions are powers of two. Masking the low bits wraps
        // negative coordinates too, even with a logical right shift.
        // SAFETY: Each coordinate array fills one vector.
        let (us, vs) = unsafe { (vld1q_u32(u.as_ptr().cast()), vld1q_u32(v.as_ptr().cast())) };
        let x = vandq_u32(vshrq_n_u32::<4>(us), vdupq_n_u32((1 << self.shift) - 1));
        let y = vshlq_u32(vshrq_n_u32::<4>(vs), vdupq_n_s32(self.shift as i32));
        let indices = vandq_u32(vorrq_u32(x, y), vdupq_n_u32((self.taps.len() - 1) as u32));
        let fetch = |index: u32| {
            let p = &self.taps[index as usize];
            // SAFETY: Each entry holds exactly 16 bytes of RGBA data.
            unsafe { vreinterpretq_u32_u8(vld1q_u8(p.as_ptr().cast())) }
        };
        // Transpose from four taps per pixel to four pixels per tap.
        let a = fetch(vgetq_lane_u32::<0>(indices));
        let b = fetch(vgetq_lane_u32::<1>(indices));
        let c = fetch(vgetq_lane_u32::<2>(indices));
        let d = fetch(vgetq_lane_u32::<3>(indices));
        let ab = vtrnq_u32(a, b);
        let cd = vtrnq_u32(c, d);
        let lo = |a, b| {
            vreinterpretq_u8_u64(vzip1q_u64(
                vreinterpretq_u64_u32(a),
                vreinterpretq_u64_u32(b),
            ))
        };
        let hi = |a, b| {
            vreinterpretq_u8_u64(vzip2q_u64(
                vreinterpretq_u64_u32(a),
                vreinterpretq_u64_u32(b),
            ))
        };
        interpolate_quad(
            u,
            v,
            [
                lo(ab.0, cd.0),
                lo(ab.1, cd.1),
                hi(ab.0, cd.0),
                hi(ab.1, cd.1),
            ],
        )
    }
}

// Each vector holds four RGBA texels, one per output pixel. Keep the
// horizontal sums in 16-bit lanes until both axes have been applied.
// The largest intermediate is 255 * 16 * 16, so no lane can overflow.
#[inline]
#[target_feature(enable = "neon")]
fn filter_quad<const MODE: u8>(
    r: &Raster,
    vram: &[u8],
    indices: &[u8],
    u: [i32; 4],
    v: [i32; 4],
) -> [[u8; 4]; 4] {
    if MODE == GENERAL
        || !r.linear
        || (matches!(MODE, INDEXED_CLAMP | INDEXED_REPEAT)
            && (!r.stride.is_multiple_of(128) || r.coord(i32::MAX, 0) >= r.stride))
    {
        return std::array::from_fn(|i| r.texel::<MODE>(vram, u[i], v[i]));
    }
    // When magnifying a texture, four adjacent pixels often use the
    // same 2x2 neighborhood. Fetch it once but interpolate per lane.
    if matches!(MODE, INDEXED_ADD | INDEXED_SUBTRACT | LINEAR_OVER)
        && r.clamp & 15 == 5
        && (1..4).all(|i| ((u[0] ^ u[i]) | (v[0] ^ v[i])) >> 4 == 0)
    {
        let max_x = (1 << ((r.tex >> 26) & 15)) - 1;
        let max_y = (1 << ((r.tex >> 30) & 15)) - 1;
        let x = |i: i32| ((u[0] >> 4) + i).clamp(0, max_x) as usize;
        let y = |i: i32| ((v[0] >> 4) + i).clamp(0, max_y) as usize;
        let tap = |x, y| u32::from_le_bytes(r.fetch::<MODE>(vram, x, y));
        let taps = [
            tap(x(0), y(0)),
            tap(x(1), y(0)),
            tap(x(0), y(1)),
            tap(x(1), y(1)),
        ];
        if taps == [0; 4] {
            return [[0; 4]; 4];
        }
        return interpolate_quad(u, v, taps.map(|c| vreinterpretq_u8_u32(vdupq_n_u32(c))));
    }
    let x0 = u.map(|x| r.texture_coord::<MODE>(x >> 4, 0));
    let x1 = u.map(|x| r.texture_coord::<MODE>((x >> 4) + 1, 0));
    let y0 = v.map(|y| r.texture_coord::<MODE>(y >> 4, 1));
    let y1 = v.map(|y| r.texture_coord::<MODE>((y >> 4) + 1, 1));
    // Share the two row and column calculations across all four taps.
    // The fast mapping requires complete PSMT8 pages and no row overflow.
    let (x0, x1, y0, y1) = if matches!(MODE, INDEXED_CLAMP | INDEXED_REPEAT) {
        let row = |y| indexed8_row(y, r.stride);
        (
            x0.map(indexed8_column),
            x1.map(indexed8_column),
            y0.map(row),
            y1.map(row),
        )
    } else {
        (x0, x1, y0, y1)
    };
    let gather = |x: [usize; 4], y: [usize; 4]| {
        let taps: [[u8; 4]; 4] = std::array::from_fn(|i| {
            if MODE == INDEXED_OPAQUE {
                let entry = r.linear_entry(indices, y[i] * r.stride + x[i]);
                r.palette_color(vram, entry)
            } else if matches!(MODE, INDEXED_CLAMP | INDEXED_REPEAT) {
                r.fetch_indexed::<MODE>(vram, indexed8_combine(x[i], y[i]))
            } else {
                r.fetch::<MODE>(vram, x[i], y[i])
            }
        });
        // SAFETY: Four RGBA texels fill the 16-byte vector.
        unsafe { vld1q_u8(taps.as_ptr().cast()) }
    };
    let a = gather(x0, y0);
    let b = gather(x1, y0);
    let c = gather(x0, y1);
    let d = gather(x1, y1);
    interpolate_quad(u, v, [a, b, c, d])
}

#[inline]
#[target_feature(enable = "neon")]
fn interpolate_quad(u: [i32; 4], v: [i32; 4], [a, b, c, d]: [uint8x16_t; 4]) -> [[u8; 4]; 4] {
    let weights = |coords: [i32; 4]| {
        // SAFETY: Four input coordinates are initialized.
        let frac = vandq_u32(
            unsafe { vld1q_u32(coords.as_ptr().cast()) },
            vdupq_n_u32(15),
        );
        vreinterpretq_u8_u32(vmulq_n_u32(frac, 0x01010101))
    };
    let fx = weights(u);
    let inv = vsubq_u8(vdupq_n_u8(16), fx);
    let fy = weights(v);
    let half = |a, b, c, d, x, ix, y| {
        let top = vmlal_u8(vmull_u8(a, ix), b, x);
        let bottom = vmlal_u8(vmull_u8(c, ix), d, x);
        // The high byte is the final, truncated channel value.
        vshrn_n_u16::<8>(vmlaq_u16(
            vmulq_u16(top, vmovl_u8(vsub_u8(vdup_n_u8(16), y))),
            bottom,
            vmovl_u8(y),
        ))
    };
    let lo = half(
        vget_low_u8(a),
        vget_low_u8(b),
        vget_low_u8(c),
        vget_low_u8(d),
        vget_low_u8(fx),
        vget_low_u8(inv),
        vget_low_u8(fy),
    );
    let hi = half(
        vget_high_u8(a),
        vget_high_u8(b),
        vget_high_u8(c),
        vget_high_u8(d),
        vget_high_u8(fx),
        vget_high_u8(inv),
        vget_high_u8(fy),
    );
    // SAFETY: Four RGBA pixels use exactly the same 16 bytes as the vector.
    unsafe { std::mem::transmute::<uint8x16_t, [[u8; 4]; 4]>(vcombine_u8(lo, hi)) }
}

#[inline]
#[target_feature(enable = "neon")]
fn mix_stq(tri: &Triangle, w: [int32x4_t; 3], i: usize) -> float32x4_t {
    let [wa, wb, wc] = w.map(|v| vcvtq_f32_s32(v));

    vaddq_f32(
        vaddq_f32(
            vmulq_n_f32(wa, f32::from_bits(tri.a.stq[i])),
            vmulq_n_f32(wb, f32::from_bits(tri.b.stq[i])),
        ),
        vmulq_n_f32(wc, f32::from_bits(tri.c.stq[i])),
    )
}

#[inline]
#[target_feature(enable = "neon")]
fn coord(st: float32x4_t, q: float32x4_t, scale: f32, linear: bool) -> [i32; 4] {
    let uv = vcvtmq_s32_f32(vmulq_n_f32(vdivq_f32(st, q), scale));
    let uv = if linear {
        vqsubq_s32(uv, vdupq_n_s32(8))
    } else {
        uv
    };
    // SAFETY: The vector and array have the same four i32 lanes.
    unsafe { std::mem::transmute::<int32x4_t, [i32; 4]>(uv) }
}

impl Graphics {
    #[target_feature(enable = "neon")]
    pub(super) fn draw_quads<const MODE: u8>(
        &mut self,
        tri: &Triangle,
        raster: &Raster,
        start: (usize, usize),
        groups: usize,
        cached: bool,
        weights: [i64; 3],
        dx: [i64; 3],
    ) {
        let (base, stride, _) = raster.target.unwrap();
        let (x, y) = start;
        let offset = y * stride + x;
        if let Some(span) = BlendSpan::new::<MODE>(self, raster, offset, groups * 4) {
            let at = base + offset * 4;
            let pos = (y * self.width + x) * 3;
            let z = span.depth_start;
            let end = at + groups * 16;
            let (dst, source) = self.state.vram.split_at_mut(end);
            // Split on a whole GS block so both TEX0 bases stay representable.
            let split = end.next_multiple_of(256);
            let source = source.get(split - end..).unwrap_or_default();
            let shader = Shader {
                raster: raster.rebased(split, MODE),
                source,
                indices: source,
                cache: cached.then_some(&self.texture),
                z_mask: span.z_mask,
                write_z: !super::Depth::write_masked(
                    raster.test,
                    self.state.depth.buffer[raster.ctx],
                ),
            };
            self.dirty |= shader
                .shade::<MODE>(
                    tri,
                    weights,
                    dx,
                    &mut dst[at..],
                    &mut self.pixels[pos..pos + groups * 12],
                    &mut self.state.depth.data[z..z + groups * 16],
                )
                .into_iter()
                .any(|lane| lane != 0);
            return;
        }
        let inverse = u32::MAX / tri.area as u32 + 1;
        let sizes = raster.st_scale();
        // SAFETY: Four initialized i32 values are read from the array.
        let lanes = unsafe { vld1q_s32([0, 1, 2, 3].as_ptr()) };
        let mut w = std::array::from_fn(|i| {
            vaddq_s32(
                vdupq_n_s32(weights[i] as i32),
                vmulq_n_s32(lanes, dx[i] as i32),
            )
        });
        for group in 0..groups {
            let q = mix_stq(tri, w, 2);
            let uv = |i| coord(mix_stq(tri, w, i), q, sizes[i], raster.linear);
            let z = depth(tri, w);
            // SAFETY: The vector and array have the same four f32 lanes.
            let q = unsafe { std::mem::transmute::<float32x4_t, [f32; 4]>(q) };
            let (u, v) = (uv(0), uv(1));
            let rgba = colors(tri, w, inverse);
            let fog = if MODE == INDEXED_OPAQUE && raster.prim & FGE != 0 {
                let factors =
                    interpolate_byte(w, [tri.a.fog, tri.b.fog, tri.c.fog], tri.area, inverse);
                // SAFETY: The vector and array have the same four u32 lanes.
                unsafe { std::mem::transmute::<uint32x4_t, [u32; 4]>(factors) }
            } else {
                [255; 4]
            };
            for lane in 0..4 {
                if q[lane] == 0.0 {
                    continue;
                }
                self.dirty = true;
                let x = x + group * 4 + lane;
                let offset = y * stride + x;
                let Some(write) = self.state.depth.check(raster.ctx, offset, z[lane]) else {
                    continue;
                };
                let pos = 3 * (y * self.width + x);
                self.state.textured_fragment::<MODE>(
                    raster,
                    base / 4 + offset,
                    write,
                    &mut self.pixels[pos..pos + 3],
                    rgba[lane],
                    (u[lane], v[lane], fog[lane] as u8),
                );
            }
            for i in 0..3 {
                w[i] = vaddq_s32(w[i], vdupq_n_s32(dx[i] as i32 * 4));
            }
        }
    }
}

impl Raster {
    // Only call after checking that all sampled addresses follow the
    // destination. TEX0 stores its CLUT base in 256-byte units.
    fn rebased(&self, split: usize, mode: u8) -> Self {
        let mut r = *self;
        r.base -= split;
        if mode != RGBA_OVER {
            r.tex -= ((split / 256) as u64) << 37;
        }
        r
    }
}

// Both serial and banded draws use the same vector kernel. Read-only
// texture memory is disjoint from all three mutable destinations.
struct Shader<'a> {
    raster: Raster,
    source: &'a [u8],
    indices: &'a [u8],
    cache: Option<&'a Repeat8>,
    z_mask: u32,
    write_z: bool,
}

impl Shader<'_> {
    #[target_feature(enable = "neon")]
    fn shade<const MODE: u8>(
        &self,
        tri: &Triangle,
        weights: [i64; 3],
        dx: [i64; 3],
        dst: &mut [u8],
        rgb: &mut [u8],
        zs: &mut [u8],
    ) -> [u32; 4] {
        let raster = &self.raster;
        let (source, cache, z_mask, write_z) = (self.source, self.cache, self.z_mask, self.write_z);
        let inverse = u32::MAX / tri.area as u32 + 1;
        let sizes = raster.st_scale();
        // SAFETY: Four initialized i32 values are read from the array.
        let lanes = unsafe { vld1q_s32([0, 1, 2, 3].as_ptr()) };
        let mut w = std::array::from_fn(|i| {
            vaddq_s32(
                vdupq_n_s32(weights[i] as i32),
                vmulq_n_s32(lanes, dx[i] as i32),
            )
        });
        let mut dirty = vdupq_n_u32(0);
        let transparent = matches!(MODE, INDEXED_ADD | INDEXED_SUBTRACT | LINEAR_OVER)
            && tri.flat
            && tri.last[3] == 0;
        for ((out, scan), zbytes) in dst
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(rgb.as_chunks_mut::<12>().0)
            .zip(zs.as_chunks_mut::<16>().0)
        {
            let q = mix_stq(tri, w, 2);
            let uv = |i| coord(mix_stq(tri, w, i), q, sizes[i], raster.linear);
            let valid = vmvnq_u32(vceqzq_f32(q));
            dirty = vorrq_u32(dirty, valid);
            let test = raster.test >> 17 & 3;
            // SAFETY: A complete group contains four initialized Z words.
            let old = unsafe { vreinterpretq_u32_u8(vld1q_u8(zbytes.as_ptr())) };
            let z = if test == 1 && !write_z {
                vdupq_n_u32(0)
            } else {
                // SAFETY: depth returns four u32 lanes.
                vandq_u32(
                    unsafe { vld1q_u32(depth(tri, w).as_ptr()) },
                    vdupq_n_u32(z_mask),
                )
            };
            let pass = match test {
                2 => vandq_u32(valid, vcgeq_u32(z, old)),
                3 => vandq_u32(valid, vcgtq_u32(z, old)),
                _ => valid,
            };
            if vmaxvq_u32(pass) != 0 {
                let tex = if transparent {
                    [[0; 4]; 4]
                } else {
                    let (u, v) = (uv(0), uv(1));
                    if let Some(cache) = cache
                        && (raster.clamp & 15 == 0 || cache.interior(u, v))
                    {
                        cache.sample(u, v)
                    } else {
                        filter_quad::<MODE>(raster, source, self.indices, u, v)
                    }
                };
                // SAFETY: Both arrays contain four RGBA pixels.
                let mut src = unsafe { vld1q_u8(tex.as_ptr().cast()) };
                if MODE != RGBA_OVER {
                    let tint = colors(tri, w, inverse);
                    src = modulate(src, unsafe { vld1q_u8(tint.as_ptr().cast()) });
                }
                if MODE == INDEXED_OPAQUE && raster.prim & FGE != 0 {
                    let fog =
                        interpolate_byte(w, [tri.a.fog, tri.b.fog, tri.c.fog], tri.area, inverse);
                    src = apply_fog(src, fog, raster.fog_color);
                }
                let write = if MODE == GENERAL && raster.prim & 0x40 != 0 {
                    blend_pixels::<LINEAR_OVER>(out, scan, src, pass, 0)
                } else {
                    blend_pixels::<MODE>(out, scan, src, pass, raster.alpha_threshold::<MODE>())
                };
                if write_z {
                    // SAFETY: The same 16-byte Z slice was loaded above.
                    unsafe {
                        vst1q_u8(
                            zbytes.as_mut_ptr(),
                            vreinterpretq_u8_u32(vbslq_u32(write, z, old)),
                        )
                    }
                }
            }
            for i in 0..3 {
                w[i] = vaddq_s32(w[i], vdupq_n_s32(dx[i] as i32 * 4));
            }
        }
        // SAFETY: Four u32 lanes. The caller masks any padded tail lanes.
        unsafe { std::mem::transmute::<uint32x4_t, [u32; 4]>(dirty) }
    }
}

// Interleave sixteen RGB triples from each horizontal sample plane.
// The array lengths guarantee both loads and both stores fit.
#[target_feature(enable = "neon")]
pub(super) fn interleave(out: &mut [u8; 96], left: &[u8; 48], right: &[u8; 48]) {
    // SAFETY: vld3q and vst3q read/write exactly 48 bytes with byte alignment.
    unsafe {
        let a = vld3q_u8(left.as_ptr());
        let b = vld3q_u8(right.as_ptr());
        let lo = uint8x16x3_t(
            vzip1q_u8(a.0, b.0),
            vzip1q_u8(a.1, b.1),
            vzip1q_u8(a.2, b.2),
        );
        let hi = uint8x16x3_t(
            vzip2q_u8(a.0, b.0),
            vzip2q_u8(a.1, b.1),
            vzip2q_u8(a.2, b.2),
        );
        vst3q_u8(out.as_mut_ptr(), lo);
        vst3q_u8(out.as_mut_ptr().add(48), hi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gs::{GENERAL, Vertex, edge};

    #[test]
    fn repeated_texture_tracks_live_indices_and_palette_and_wraps_both_axes() {
        let mut vram: Vec<u8> = (0..2048).map(|i| (i * 37 + i / 8) as u8).collect();
        let mut r = Raster::new(&Graphics::new().state, Some((0, 8, 0)));
        r.tex = (0x13 << 20) | (3 << 26) | (2 << 30) | (4 << 37);
        r.base = 512;
        r.stride = 8;
        r.linear = true;
        let mut cache = Repeat8::default();
        assert!(!cache.prepare(&r, &vram, 8, 3));
        let mut check = |vram: &[u8]| {
            assert!(cache.prepare(&r, vram, 8, 3));
            for f in 0..256 {
                let u = [-1, 0, 7, 8].map(|x| x * 16 + (f & 15));
                let v = [-1, 0, 3, 4].map(|y| y * 16 + (f >> 4));
                let want = std::array::from_fn(|i| r.texel::<LINEAR_OVER>(vram, u[i], v[i]));
                // SAFETY: This module requires little-endian AArch64 NEON.
                assert_eq!(unsafe { cache.sample(u, v) }, want);
            }
        };
        check(&vram);
        check(&vram);
        vram[512] = 8;
        check(&vram);
        vram[1024 + 16 * 4..1024 + 17 * 4].fill(77);
        check(&vram);
        r.clamp = 5;
        assert!(cache.prepare(&r, &vram, 8, 3));
        // SAFETY: This module requires little-endian AArch64 NEON.
        unsafe {
            assert!(cache.interior([0, 3, 16, 111], [0, 47, 32, 1]));
            assert!(!cache.interior([0, 3, 16, 112], [0; 4]));
            assert!(!cache.interior([0; 4], [0, 48, 32, 1]));
            assert!(!cache.interior([0, -1, 0, 0], [0; 4]));
        }
        assert!(!cache.prepare(&r, &vram[..2047], 8, 3));
        r.target = Some((512, 8, 0));
        assert!(!cache.prepare(&r, &vram, 8, 3));
        r.target = Some((0, 8, 0));
        r.stride = 16;
        assert!(!cache.prepare(&r, &vram, 8, 3));
    }

    #[test]
    fn quad_filter_matches_scalar_for_every_fraction_and_texture_edge() {
        let mut gs = Graphics::new();
        gs.state.vram = (0..34816).map(|i| (i * 113 + i / 7) as u8).collect();
        let mut r = Raster::new(&gs.state, None);
        r.stride = 256;
        r.base = 0;
        r.linear = true;
        fn check<const MODE: u8>(r: &Raster, vram: &[u8]) {
            for f in 0..256 {
                let (x, y) = (f & 15, f >> 4);
                let u = [-16 + x, 127 * 16 + y, 255 * 16 + x, 7 * 16 + 15 - x];
                let v = [63 * 16 + y, -16 + x, 2 * 16 + y, 3 * 16 + 15 - y];
                // SAFETY: This module requires little-endian AArch64 NEON.
                let got = unsafe { filter_quad::<MODE>(r, vram, vram, u, v) };
                let want = std::array::from_fn(|i| r.texel::<MODE>(vram, u[i], v[i]));
                assert_eq!(got, want, "mode {MODE}, fraction {f}");
            }
        }
        let vram = &gs.state.vram;
        r.clamp = 10 | (255 << 14) | (63 << 34);
        check::<RGBA_OVER>(&r, vram);
        r.tex = (0x13 << 20) | (132 << 37);
        check::<INDEXED_CLAMP>(&r, vram);
        r.clamp = 5;
        r.tex |= (8 << 26) | (6 << 30);
        r.swap_palette = true; // PSMT8, as set by Raster::new.
        check::<INDEXED_ADD>(&r, vram);
        check::<INDEXED_SUBTRACT>(&r, vram);
        for x in [-1, 0, 52, 255] {
            let u = [0, 1, 8, 15].map(|f| x * 16 + f);
            let v = [15, 8, 1, 0].map(|f| 6 * 16 + f);
            // SAFETY: This module requires little-endian AArch64 NEON.
            let got = unsafe {
                [
                    filter_quad::<INDEXED_SUBTRACT>(&r, vram, vram, u, v),
                    filter_quad::<INDEXED_ADD>(&r, vram, vram, u, v),
                    filter_quad::<LINEAR_OVER>(&r, vram, vram, u, v),
                ]
            };
            let expected = std::array::from_fn(|i| r.texel::<GENERAL>(vram, u[i], v[i]));
            assert_eq!(got, [expected; 3]);
        }
        r.clamp = 15 | (255 << 4) | (63 << 24);
        check::<INDEXED_REPEAT>(&r, vram);
        check::<INDEXED_OPAQUE>(&r, vram);
        r.stride = 384;
        r.clamp = 10 | (383 << 14) | (63 << 34);
        check::<INDEXED_CLAMP>(&r, vram);
        r.clamp = 15 | (255 << 4) | (63 << 24);
        r.stride = 128; // Region repeat may extend into the next page.
        check::<INDEXED_REPEAT>(&r, vram);
        r.tex = (0x14 << 20) | (132 << 37) | (3 << 56);
        check::<LINEAR_OVER>(&r, vram);
        r.linear = false;
        check::<LINEAR_OVER>(&r, vram);
    }

    #[test]
    fn additive_quads_match_scalar_with_partial_coverage_and_masked_z() {
        check_indexed_quads::<INDEXED_ADD>((7 << 16) | 0xd);
    }

    #[test]
    fn clamped_additive_quads_match_scalar_at_every_passing_depth_mode() {
        for z in [3, 5, 7] {
            for transparent in [false, true] {
                compare_quads::<INDEXED_ADD>((z << 16) | 0xd, true, transparent);
            }
        }
    }

    #[test]
    fn opaque_quads_match_scalar_with_alpha_and_depth_tests() {
        for z in [3, 5, 7] {
            check_indexed_quads::<INDEXED_OPAQUE>((z << 16) | 0x40d);
        }
    }

    #[test]
    fn filtered_blending_matches_scalar_with_and_without_depth_writes() {
        for z in [3, 5, 7] {
            check_indexed_quads::<RGBA_OVER>((z << 16) | 0xd);
            check_indexed_quads::<INDEXED_SUBTRACT>((z << 16) | 0xd);
            check_indexed_quads::<LINEAR_OVER>((z << 16) | 0xd);
            check_indexed_quads::<LINEAR_OVER>((z << 16) | 0x78b);
            check_indexed_quads::<LINEAR_OVER>((z << 16) | 0x40d);
        }
    }

    fn check_indexed_quads<const MODE: u8>(test: u32) {
        compare_quads::<MODE>(test, false, false);
    }

    fn compare_quads<const MODE: u8>(test: u32, clamp_add: bool, transparent: bool) {
        let mut gs = Graphics::new();
        gs.frame[0] = 1 << 16;
        gs.scissor = [0, 63, 0, 31];
        gs.pixels.fill(71);
        let st = &mut gs.state;
        st.prim = if MODE == INDEXED_OPAQUE { 0x1b } else { 0x5b };
        if MODE != INDEXED_ADD || clamp_add {
            st.filter[0] = 0x60;
        }
        if MODE == INDEXED_ADD {
            st.blend[0] = 0x48;
            if clamp_add {
                st.clamp[0] = 5;
            }
        } else if MODE == INDEXED_SUBTRACT {
            st.blend[0] = super::super::SUBTRACT_SOURCE;
            st.clamp[0] = 5;
        }
        st.tex0 = 32 | (0x13 << 20) | (3 << 26) | (3 << 30) | (1 << 34) | (33 << 37);
        if MODE == RGBA_OVER {
            st.clamp[0] = 10 | (7 << 14) | (7 << 34);
            st.tex0 = 32 | (3 << 26) | (3 << 30) | (1 << 34);
        }
        st.vram = (0..9472).map(|i| (i * 31 + i / 8) as u8).collect();
        st.depth.test[0] = test;
        st.depth.buffer[0] = (u64::from(
            matches!(MODE, INDEXED_ADD | INDEXED_SUBTRACT)
                || MODE == LINEAR_OVER && test & 0xffff == 0xd,
        ) << 32)
            | (2 << 24);
        st.depth.data = (0..2048u32).flat_map(|i| (i % 5).to_le_bytes()).collect();
        let target = gs.target();
        let raster = Raster::new(&gs.state, target);
        assert!(BlendSpan::new::<MODE>(&gs, &raster, 0, 64).is_some());
        let vertex = |x, y, q, c| Vertex {
            fog: 0,
            x,
            y,
            z: 0x10003,
            stq: [0.7, 0.4, q].map(f32::to_bits),
            color: if transparent {
                [255, 255, 255, 0]
            } else if MODE == RGBA_OVER {
                [128; 4]
            } else {
                c
            },
            uv: (0, 0),
        };
        // Q vanishes at x=4.5. Adjacent lanes include rejected, equal
        // and passing depths, with a scalar tail at the right edge.
        let a = vertex(0, 0, -4.5, [255, 124, 2, 0]);
        let b = vertex(1024, 0, 59.5, [255, 255, 255, 255]);
        let c = vertex(0, 512, -4.5, [126, 230, 77, 250]);
        let mut reference = gs.clone();
        gs.triangle(a, b, c);
        reference.rasterize::<GENERAL>(
            Triangle {
                a,
                b,
                c,
                area: edge(a, b, c.x, c.y),
                last: c.color,
                flat: transparent,
            },
            &raster,
        );
        assert_ne!(gs.pixels[0..3], [71; 3]);
        assert_eq!(gs.pixels, reference.pixels);
        assert_eq!(gs.state.vram, reference.state.vram);
        assert_eq!(gs.state.depth.data, reference.state.depth.data);
        let mut alias = raster;
        alias.base = 128;
        assert!(BlendSpan::new::<MODE>(&gs, &alias, 0, 64).is_none());
        if MODE != RGBA_OVER {
            alias.base = 8192;
            alias.tex &= !(0x3fff << 37);
            assert!(BlendSpan::new::<MODE>(&gs, &alias, 0, 64).is_none());
        }
    }

    #[test]
    fn tiled_blending_preserves_transparent_depth_and_signed_rounding() {
        for mode in [INDEXED_CLAMP, INDEXED_REPEAT] {
            let mut gs = Graphics::new();
            gs.frame[0] = 1 << 16;
            gs.scissor = [0, 63, 0, 31];
            gs.pixels.fill(7);
            let st = &mut gs.state;
            st.prim = 0x5b;
            st.tex0 =
                32 | (2 << 14) | (0x13 << 20) | (3 << 26) | (3 << 30) | (1 << 34) | (64 << 37);
            st.pitches.insert(32, 0x8000);
            st.clamp[0] = if mode == INDEXED_CLAMP {
                10 | (7 << 14) | (7 << 34)
            } else {
                15 | (7 << 4) | (7 << 24)
            };
            st.vram = vec![193; 17408].into();
            for i in 0..8 {
                st.vram[8192 + crate::gs::indexed8_offset(i, 0, 128)] = i as u8;
                let at = 16384 + 4 * i;
                st.vram[at..at + 4].copy_from_slice(&[
                    1,
                    240,
                    127,
                    [0, 1, 32, 127, 128, 129, 192, 255][i],
                ]);
            }
            st.depth.test[0] = (3 << 16) | 0xd;
            st.depth.buffer[0] = 1 << 24;
            st.depth.data = vec![9; 8192].into();
            let target = gs.target();
            let raster = Raster::new(&gs.state, target);
            let vertex = |x, y, s| Vertex {
                fog: 0,
                x,
                y,
                z: 0xfe123456,
                stq: [s, 0.0, 1.0].map(f32::to_bits),
                color: [128; 4],
                uv: (0, 0),
            };
            let a = vertex(0, 0, 0.);
            let b = vertex(8192, 0, 64.);
            let c = vertex(0, 8192, 0.);
            let mut reference = gs.clone();
            gs.triangle(a, b, c);
            reference.rasterize::<GENERAL>(
                Triangle {
                    a,
                    b,
                    c,
                    area: edge(a, b, c.x, c.y),
                    last: c.color,
                    flat: true,
                },
                &raster,
            );
            assert_eq!(gs.state.depth.data[..4], [9; 4]);
            assert_eq!(gs.state.depth.data[4..8], 0x123456u32.to_le_bytes());
            assert_eq!(gs.state.depth.data, reference.state.depth.data);
            assert_eq!(gs.pixels, reference.pixels);
            assert_eq!(gs.state.vram, reference.state.vram);
        }
    }

    #[test]
    fn vector_interpolation_matches_scalar_rounding_at_area_limits() {
        let vertex = |z, color| Vertex {
            fog: 0,
            x: 0,
            y: 0,
            z,
            color,
            uv: (0, 0),
            stq: [0; 3],
        };
        for area in [
            2,
            3,
            257,
            65537,
            (1 << 23) + 31,
            (1 << 24) - 1,
            1 << 24,
            34_999_999,
            i32::MAX as i64,
        ] {
            let tri = Triangle {
                a: vertex(u32::MAX, [255, 0, 254, 128]),
                b: vertex(0x8000_0001, [254, 255, 1, 128]),
                c: vertex(1, [0, 127, 255, 0]),
                last: [0; 4],
                flat: false,
                area,
            };
            let x = [area, area - 1, 0, area / 3];
            let y = [0, 1, area - 1, area / 2];
            let z = std::array::from_fn::<_, 4, _>(|i| area - x[i] - y[i]);
            // SAFETY: Each array contains four valid lanes and this module requires NEON.
            let (rgba, depths) = unsafe {
                let w = [x, y, z].map(|row| vld1q_s32(row.map(|v| v as i32).as_ptr()));
                (colors(&tri, w, u32::MAX / area as u32 + 1), depth(&tri, w))
            };
            for i in 0..4 {
                let sum = |a: i64, b: i64, c: i64| x[i] * a + y[i] * b + z[i] * c;
                for k in 0..4 {
                    let value = sum(
                        tri.a.color[k].into(),
                        tri.b.color[k].into(),
                        tri.c.color[k].into(),
                    );
                    assert_eq!(rgba[i][k], (value / area) as u8);
                }
                let value = x[i] as f64 * tri.a.z as f64
                    + y[i] as f64 * tri.b.z as f64
                    + z[i] as f64 * tri.c.z as f64;
                assert_eq!(depths[i], (value / area as f64) as u32);
            }
        }
    }
}
