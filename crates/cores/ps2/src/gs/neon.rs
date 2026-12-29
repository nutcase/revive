//! Interpolate four covered samples in parallel. Texture fetches, blending
//! and depth writes still retire left to right, even for overlapping buffers.
use super::{Graphics, Raster, Triangle};
use std::arch::aarch64::*;

#[target_feature(enable = "neon")]
fn colors(tri: &Triangle, weights: [int32x4_t; 3], inverse: u32) -> [[u8; 4]; 4] {
    if tri.flat {
        return [tri.last; 4];
    }
    let [x, y, z] = weights;
    let channel = |i: usize| {
        // Nonnegative weights sum to area. With area < 2^24, even
        // 256 * area fits in u32, including the correction below.
        let sum = vreinterpretq_u32_s32(vaddq_s32(
            vaddq_s32(
                vmulq_n_s32(x, tri.a.color[i].into()),
                vmulq_n_s32(y, tri.b.color[i].into()),
            ),
            vmulq_n_s32(z, tri.c.color[i].into()),
        ));
        // ceil(2^32 / area) overestimates the quotient by at most one.
        // Add the comparison mask (-1) only for a rounded-up result.
        let high = |s| vshrn_n_u64::<32>(vmull_n_u32(s, inverse));
        let estimate = vcombine_u32(high(vget_low_u32(sum)), high(vget_high_u32(sum)));
        vaddq_u32(
            estimate,
            vcgtq_u32(vmulq_n_u32(estimate, tri.area as u32), sum),
        )
    };
    let rg = vsliq_n_u32::<8>(channel(0), channel(1));
    let ba = vsliq_n_u32::<8>(channel(2), channel(3));
    let packed = vsliq_n_u32::<16>(rg, ba);
    // SAFETY: Four little-endian u32 lanes each contain one RGBA pixel.
    unsafe { std::mem::transmute::<uint32x4_t, [[u8; 4]; 4]>(packed) }
}

#[target_feature(enable = "neon")]
fn depth(tri: &Triangle, weights: [int32x4_t; 3]) -> [u32; 4] {
    let [x, y, z] = weights;
    // Keep the scalar evaluation order and double precision. Converting
    // the interpolated depths to single precision changes Z comparisons.
    let half = |a, b, c| {
        let widen = |w| vcvtq_f64_s64(vmovl_s32(w));
        let sum = vaddq_f64(
            vaddq_f64(
                vmulq_n_f64(widen(a), tri.a.z.into()),
                vmulq_n_f64(widen(b), tri.b.z.into()),
            ),
            vmulq_n_f64(widen(c), tri.c.z.into()),
        );
        vqmovn_u64(vcvtq_u64_f64(vdivq_f64(sum, vdupq_n_f64(tri.area as f64))))
    };
    let low = half(vget_low_s32(x), vget_low_s32(y), vget_low_s32(z));
    let high = half(vget_high_s32(x), vget_high_s32(y), vget_high_s32(z));
    // SAFETY: The vector and array have the same four u32 lanes.
    unsafe { std::mem::transmute::<uint32x4_t, [u32; 4]>(vcombine_u32(low, high)) }
}

impl Graphics {
    #[target_feature(enable = "neon")]
    pub(super) fn draw_quads<const MODE: u8>(
        &mut self,
        tri: &Triangle,
        raster: &Raster,
        start: (usize, usize),
        groups: usize,
        weights: [i64; 3],
        dx: [i64; 3],
    ) {
        let (base, stride, _) = raster.target.unwrap();
        let (x, y) = start;
        let inverse = u32::MAX / tri.area as u32 + 1;
        let sizes = [26, 30].map(|shift: u32| (1u32 << ((raster.tex >> shift) & 15)) as f32);
        // SAFETY: Four initialized i32 values are read from the array.
        let lanes = unsafe { vld1q_s32([0, 1, 2, 3].as_ptr()) };
        let mut w = std::array::from_fn(|i| {
            vaddq_s32(
                vdupq_n_s32(weights[i] as i32),
                vmulq_n_s32(lanes, dx[i] as i32),
            )
        });
        for group in 0..groups {
            let [wa, wb, wc] = w.map(|v| vcvtq_f32_s32(v));
            let mix = |i: usize| {
                vaddq_f32(
                    vaddq_f32(
                        vmulq_n_f32(wa, f32::from_bits(tri.a.stq[i])),
                        vmulq_n_f32(wb, f32::from_bits(tri.b.stq[i])),
                    ),
                    vmulq_n_f32(wc, f32::from_bits(tri.c.stq[i])),
                )
            };
            let q = mix(2);
            let coord = |i: usize| {
                let uv = vcvtmq_s32_f32(vmulq_n_f32(vdivq_f32(mix(i), q), sizes[i]));
                // SAFETY: The vector and array have the same four i32 lanes.
                unsafe { std::mem::transmute::<int32x4_t, [i32; 4]>(uv) }
            };
            let (u, v) = (coord(0), coord(1));
            // SAFETY: The vector and array have the same four f32 lanes.
            let q = unsafe { std::mem::transmute::<float32x4_t, [f32; 4]>(q) };
            let z = depth(tri, w);
            let rgba = colors(tri, w, inverse);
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
                    (u[lane], v[lane]),
                );
            }
            for i in 0..3 {
                w[i] = vaddq_s32(w[i], vdupq_n_s32(dx[i] as i32 * 4));
            }
        }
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
    use crate::gs::Vertex;

    #[test]
    fn vector_interpolation_matches_scalar_rounding_at_area_limits() {
        let vertex = |z, color| Vertex {
            x: 0,
            y: 0,
            z,
            color,
            uv: (0, 0),
            stq: [0; 3],
        };
        for area in [2, 3, 257, 65537, (1 << 23) + 31, (1 << 24) - 1] {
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
