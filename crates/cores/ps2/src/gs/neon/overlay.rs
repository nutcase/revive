//! Fast path for flat unit-Q overlays. Z always passes, so overlapping spans
//! can publish RGB once after the last blend, including transparent fragments.
use super::{Repeat8, broadcast_alpha, modulate, over};
use crate::gs::{Deferred, LINEAR_OVER, Raster, Triangle, covered_span, edge};
use std::arch::aarch64::*;
use std::ops::Range;

pub(super) fn eligible(tri: &Triangle, r: &Raster, zbuf: u64) -> bool {
    tri.flat
        && r.linear
        && r.tex >> 20 & 63 == 0x13
        && r.clamp & 15 == 5
        && r.test >> 16 == 3
        && zbuf >> 32 != 0
        && [tri.a, tri.b, tri.c]
            .iter()
            .all(|v| v.stq[2] == 1f32.to_bits())
}

#[target_feature(enable = "neon")]
pub(super) fn draw_row(
    tex: &Repeat8,
    draws: &[Deferred],
    y: i32,
    row: &mut [[u8; 4]],
    line: &mut [[u8; 3]],
) -> bool {
    // A transparent fragment still publishes the old target RGB. Coalesce
    // overlapping spans but never overwrite a gap in the scanout.
    let mut range = 0..0;
    let copy = |line: &mut [[u8; 3]], row: &[[u8; 4]], span: Range<usize>| {
        for (dst, src) in line[span.clone()].iter_mut().zip(&row[span]) {
            dst.copy_from_slice(&src[..3]);
        }
    };
    for d in draws {
        let [x0, x1, y0, y1] = d.scissor;
        if y < y0 || y > y1 {
            continue;
        }
        let Triangle { a, b, c, last, .. } = d.tri;
        let edges = [(b, c), (c, a), (a, b)];
        let dx = edges.map(|(p, q)| i64::from(p.y - q.y) * 16);
        let bias = edges.map(|(p, q)| i64::from(!(q.y < p.y || (q.y == p.y && q.x > p.x))));
        let weights = edges.map(|(p, q)| edge(p, q, x0 * 16 + 8, y * 16 + 8));
        let span = covered_span(weights, dx, bias, x1 - x0 + 1);
        if span.is_empty() {
            continue;
        }
        let start = (x0 + span.start) as usize;
        let end = (x0 + span.end) as usize;
        if range.is_empty() || start > range.end || end < range.start {
            copy(line, row, range);
            range = start..end;
        } else {
            range = range.start.min(start)..range.end.max(end);
        }
        if last[3] == 0 {
            continue;
        }
        let weights = std::array::from_fn(|i| (weights[i] + span.start as i64 * dx[i]) as i32);
        blend_span(tex, d, &mut row[start..end], weights, dx.map(|x| x as i32));
    }
    copy(line, row, range.clone());
    !range.is_empty()
}

#[target_feature(enable = "neon")]
fn blend_span(tex: &Repeat8, d: &Deferred, dst: &mut [[u8; 4]], weights: [i32; 3], dx: [i32; 3]) {
    let Triangle { a, b, c, last, .. } = d.tri;
    // SAFETY: The array contains exactly four initialized lanes.
    let lanes = unsafe { vld1q_s32([0, 1, 2, 3].as_ptr()) };
    let mut w: [_; 3] =
        std::array::from_fn(|i| vaddq_s32(vdupq_n_s32(weights[i]), vmulq_n_s32(lanes, dx[i])));
    let sizes = d.raster.st_scale();
    let color = vreinterpretq_u8_u32(vdupq_n_u32(u32::from_le_bytes(last)));
    let reference = d.raster.alpha_threshold::<LINEAR_OVER>();
    for group in dst.chunks_mut(4) {
        // Preserve the original f32 evaluation order even with unit Q.
        let [wa, wb, wc] = w.map(|v| vcvtq_f32_s32(v));
        let q = vaddq_f32(vaddq_f32(wa, wb), wc);
        let coord = |i: usize| {
            let st = vaddq_f32(
                vaddq_f32(
                    vmulq_n_f32(wa, f32::from_bits(a.stq[i])),
                    vmulq_n_f32(wb, f32::from_bits(b.stq[i])),
                ),
                vmulq_n_f32(wc, f32::from_bits(c.stq[i])),
            );
            let uv = vcvtmq_s32_f32(vmulq_n_f32(vdivq_f32(st, q), sizes[i]));
            // At either clamped edge the fractional weight is zero, so the
            // wrapping neighbor in the cache cannot affect the result.
            let uv = vminq_s32(
                vmaxq_s32(vqsubq_s32(uv, vdupq_n_s32(8)), vdupq_n_s32(0)),
                vdupq_n_s32(sizes[i] as i32 - 16),
            );
            // SAFETY: Both representations have four i32 lanes.
            unsafe { std::mem::transmute::<int32x4_t, [i32; 4]>(uv) }
        };
        let sample = tex.sample(coord(0), coord(1));
        for i in 0..3 {
            w[i] = vaddq_s32(w[i], vdupq_n_s32(dx[i] * 4));
        }
        // SAFETY: Four RGBA samples occupy exactly 16 bytes.
        let src = modulate(unsafe { vld1q_u8(sample.as_ptr().cast()) }, color);
        let alpha = broadcast_alpha(src);
        let pass = vcgtq_u8(alpha, vdupq_n_u8(reference));
        if vmaxvq_u8(pass) == 0 {
            continue;
        }
        if group.len() == 4 {
            // SAFETY: This group contains four complete RGBA pixels.
            unsafe {
                let old = vld1q_u8(group.as_ptr().cast());
                let mixed = vbslq_u8(
                    vreinterpretq_u8_u32(vdupq_n_u32(0xff000000)),
                    src,
                    over(old, src, alpha),
                );
                vst1q_u8(group.as_mut_ptr().cast(), vbslq_u8(pass, mixed, old));
            }
        } else {
            // SAFETY: Both representations have exactly 16 byte lanes.
            let values = unsafe { std::mem::transmute::<uint8x16_t, [[u8; 4]; 4]>(src) };
            for (p, v) in group.iter_mut().zip(values) {
                if v[3] > reference {
                    crate::gs::blend_pixel(p, v)
                }
            }
        }
    }
}
