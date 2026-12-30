//! Ordered, flat-color overlays on the native CPU worker. With Z always
//! passing and writes masked, rows are independent if the source texture
//! and its palette are outside the target. Transfers, other draws and
//! worker handoff all drain the same queue before observing its writes.
use super::{Repeat8, broadcast_alpha, modulate, over};
use crate::gs::{Deferred, Graphics, LINEAR_OVER, Raster, Triangle, covered_span, edge};
use std::arch::aarch64::*;
use std::ops::Range;

pub(in crate::gs) fn queue(gs: &mut Graphics, tri: Triangle, r: &Raster) -> bool {
    let Some((_, stride, 0)) = r.target else {
        return false;
    };
    let zbuf = gs.state.depth.buffer[r.ctx];
    if !tri.flat
        || !r.linear
        || r.tex >> 20 & 63 != 0x13
        || r.clamp & 15 != 5
        || r.test >> 16 != 3
        || zbuf >> 32 == 0
        || stride < gs.width
        || tri.area > i32::MAX as i64
        || gs.sample_offset != (0, 0)
        || [tri.a, tri.b, tri.c]
            .iter()
            .any(|v| v.stq[2] != 1f32.to_bits())
    {
        return false;
    }
    let scissor = gs.triangle_bounds(tri);
    let [left, right, top, bottom] = scissor;
    if right < left || bottom < top {
        return true;
    }
    if gs.worker_draws.len() >= 1024 || gs.worker_draws.first().is_some_and(|d| d.raster != *r) {
        drain(gs);
    }
    gs.worker_draws.push(Deferred {
        draw: Graphics::rasterize_clipped::<LINEAR_OVER>,
        tri,
        raster: *r,
        scissor,
        zbuf,
    });
    true
}

pub(in crate::gs) fn drain(gs: &mut Graphics) {
    let mut draws = std::mem::take(&mut gs.worker_draws);
    if !draw(gs, &draws) {
        gs.draw_cpu_list(&draws);
    }
    draws.clear();
    gs.worker_draws = draws;
}

fn draw(gs: &mut Graphics, draws: &[Deferred]) -> bool {
    if draws.len() < 4 {
        return false;
    }
    let work: usize = draws
        .iter()
        .map(|d| {
            let [l, h, t, b] = d.scissor;
            ((h - l + 1) * (b - t + 1)) as usize
        })
        .sum();
    // Small lists cannot amortize the thread setup and texture expansion.
    if work < 1_000_000 {
        return false;
    }
    let r = &draws[0].raster;
    let (base, stride, _) = r.target.unwrap();
    let bottom = draws.iter().map(|d| d.scissor[3] as usize).max().unwrap();
    let end = base + 4 * stride * (bottom + 1);
    let width = gs.width;
    if end > gs.state.vram.len()
        || !gs
            .texture
            .prepare_for_draws(r, &gs.state.vram, width, bottom, true)
    {
        return false;
    }
    let tex = &gs.texture;
    let rgba = gs.state.vram[base..end].as_chunks_mut::<4>().0;
    let rgb = gs.pixels[..(bottom + 1) * width * 3].as_chunks_mut::<3>().0;
    // Interleave short bands to balance uneven coverage. Borrow disjoint
    // slices of both destinations and join before the next GS command.
    const BAND: usize = 8;
    let mut jobs: [Vec<_>; 4] = std::array::from_fn(|_| Vec::new());
    for (i, (pixels, out)) in rgba
        .chunks_mut(stride * BAND)
        .zip(rgb.chunks_mut(width * BAND))
        .enumerate()
    {
        jobs[i % 4].push((i * BAND, pixels, out));
    }
    type Rows<'a> = (usize, &'a mut [[u8; 4]], &'a mut [[u8; 3]]);
    let render = |rows: &mut Vec<Rows>| {
        let mut dirty = false;
        for (start, pixels, out) in rows.drain(..) {
            for (i, (row, line)) in pixels
                .chunks_mut(stride)
                .zip(out.chunks_mut(width))
                .enumerate()
            {
                // SAFETY: Compiled only on little-endian AArch64 with NEON.
                dirty |= unsafe { draw_row(tex, draws, (start + i) as i32, row, line) };
            }
        }
        dirty
    };
    let (local, helpers) = jobs.split_first_mut().unwrap();
    gs.dirty |= std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for rows in helpers.iter_mut().filter(|rows| !rows.is_empty()) {
            if let Ok(h) = std::thread::Builder::new().spawn_scoped(scope, || render(rows)) {
                handles.push(h);
            }
        }
        let mut dirty = render(local);
        for h in handles {
            dirty |= h.join().unwrap();
        }
        dirty
    });
    // A failed thread creation leaves the corresponding job untouched.
    for rows in helpers {
        gs.dirty |= render(rows);
    }
    true
}

#[target_feature(enable = "neon")]
fn draw_row(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gs::Vertex;

    fn scene() -> (Graphics, Raster, Triangle) {
        let mut gs = Graphics::new();
        gs.width = 317;
        gs.pixels.resize(317 * 237 * 3, 0);
        gs.pixels.fill(77);
        gs.scissor = [3, 315, 1, 236];
        gs.frame[0] = 5 << 16;
        let st = &mut gs.state;
        st.prim = 0x53;
        st.filter[0] = 32;
        st.tex0 =
            1280 | (4 << 14) | (0x13 << 20) | (8 << 26) | (8 << 30) | (1 << 34) | (1536 << 37);
        st.clamp[0] = 5;
        st.depth.test[0] = 0x3004d;
        st.depth.buffer[0] = 1 << 32;
        st.vram = (0..(1536 * 256 + 1024))
            .map(|x| (x * 17 + x / 11) as u8)
            .collect();
        let target = gs.target();
        let r = Raster::new(&gs.state, target);
        let vertex = |x, y, s, t| Vertex {
            x,
            y,
            z: 12,
            uv: (0, 0),
            fog: 255,
            color: [128; 4],
            stq: [s, t, 1.0].map(f32::to_bits),
        };
        let a = vertex(-25, -33, -0.25, -0.04);
        let b = vertex(5300, 112, 1.45, 0.05);
        let c = vertex(95, 3950, 0.2, 1.4);
        (
            gs,
            r,
            Triangle {
                a,
                b,
                c,
                flat: true,
                area: edge(a, b, c.x, c.y),
                last: [128; 4],
            },
        )
    }

    #[test]
    fn parallel_overlays_match_ordered_draws_at_clamped_edges_and_in_gaps() {
        let (mut gs, r, mut tri) = scene();
        let mut reference = gs.clone();
        for i in 0..36 {
            let i = i % 24;
            tri.last = [237, 83, i * 9, if i % 3 == 0 { 0 } else { i * 10 }];
            gs.scissor = match i % 3 {
                0 => [3, 154, 1, 236],
                1 => [174, 315, 1, 236],
                _ => [18, 150, 12, 185],
            };
            reference.scissor = gs.scissor;
            reference.rasterize_cpu::<LINEAR_OVER>(tri, &r);
            assert!(queue(&mut gs, tri, &r));
        }
        let draws = std::mem::take(&mut gs.worker_draws);
        assert!(draw(&mut gs, &draws));
        assert!(gs.dirty);
        assert_eq!(gs.pixels, reference.pixels);
        assert_eq!(gs.state.vram, reference.state.vram);
        assert_eq!(gs.state.depth.data, reference.state.depth.data);
    }

    #[test]
    fn overlapping_sources_and_depth_dependencies_use_ordered_path() {
        let (mut gs, mut r, mut tri) = scene();
        gs.state.depth.buffer[0] = 0;
        assert!(!queue(&mut gs, tri, &r));
        gs.state.depth.buffer[0] = 1 << 32;
        tri.b.stq[2] = 0.0f32.to_bits();
        assert!(!queue(&mut gs, tri, &r));
        tri.b.stq[2] = 1.0f32.to_bits();
        r.base = 0;
        r.tex &= !0x3fff;
        let mut reference = gs.clone();
        for _ in 0..16 {
            assert!(queue(&mut gs, tri, &r));
            reference.rasterize_cpu::<LINEAR_OVER>(tri, &r);
        }
        let draws = std::mem::take(&mut gs.worker_draws);
        assert!(!draw(&mut gs, &draws));
        gs.worker_draws = draws;
        drain(&mut gs);
        assert_eq!(gs.pixels, reference.pixels);
        assert_eq!(gs.state.vram, reference.state.vram);
    }
}
