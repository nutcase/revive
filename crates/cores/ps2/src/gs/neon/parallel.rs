//! Batch compatible textured triangles at the existing GS worker fences.
//! Keep texture and palette reads disjoint from the render target.
//! Color and depth have the same pitch and never wrap within a job.
use super::{Shader, overlay};
use crate::gs::{
    Deferred, Depth, GENERAL, Graphics, INDEXED_ADD, INDEXED_CLAMP, INDEXED_OPAQUE, INDEXED_OVER,
    INDEXED_REPEAT, INDEXED_SUBTRACT, LINEAR_OVER, RGBA_OVER, Raster, Triangle, bands,
    covered_span, edge,
};

pub(in crate::gs) fn queue<const MODE: u8>(gs: &mut Graphics, tri: Triangle, r: &Raster) -> bool {
    if MODE == GENERAL
        && !(r.test == 0x31001
            && r.prim & 0x130 == 0x10
            && matches!(r.tex >> 20 & 63, 0x13 | 0x14)
            && r.layout & 0x8000 != 0
            && (r.prim & 0x40 == 0 || r.uses_source_over()))
    {
        return false;
    }
    let Some((_, stride, 0)) = r.target else {
        return false;
    };
    if stride < gs.width
        || !(2..=i32::MAX as i64).contains(&tri.area)
        || gs.sample_offset != (0, 0)
        || !matches!(r.test >> 16, 3 | 5 | 7)
    {
        return false;
    }
    let scissor = gs.triangle_bounds(tri);
    let [l, h, t, b] = scissor;
    if h < l || b < t {
        return true;
    }
    let zbuf = gs.state.depth.buffer[r.ctx];
    if gs.worker_draws.len() >= 2048
        || gs
            .worker_draws
            .first()
            .is_some_and(|d| d.mode != MODE || d.raster != *r || d.zbuf != zbuf)
    {
        drain(gs);
    }
    gs.worker_draws.push(Deferred {
        mode: MODE,
        draw: Graphics::rasterize_clipped::<MODE>,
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

// Work counts clipped bounding-box pixels including overdraw. Only large
// overlays with enough independent bands amortize the extra workers.
fn overlay_lanes(work: usize, rows: usize) -> usize {
    use crate::parallel::{LANES, WIDE_LANES};
    if work >= 1 << 22 && rows >= 2 * WIDE_LANES * bands::HEIGHT {
        WIDE_LANES
    } else {
        LANES
    }
}

fn draw(gs: &mut Graphics, draws: &[Deferred]) -> bool {
    // Estimate the cost of a whole batch in one pass. Even small
    // filtered primitives can share one dispatch across several bands.
    let mut top = usize::MAX;
    let mut bottom = 0;
    let mut work = 0usize;
    for d in draws {
        let [l, h, t, b] = d.scissor;
        top = top.min(t as usize);
        bottom = bottom.max(b as usize);
        work += ((h - l + 1) * (b - t + 1)) as usize;
    }
    if work < 8192 || bottom - top < bands::HEIGHT {
        return false;
    }
    let first = &draws[0];
    let r = &first.raster;
    let (base, stride, _) = r.target.unwrap();
    let start = base + 4 * stride * top;
    let end = base + 4 * stride * (bottom + 1);
    let width = gs.width;
    let palette = (r.tex >> 37 & 0x3fff) as usize * 256;
    if end > gs.state.vram.len() || (first.mode != RGBA_OVER && end > palette) {
        return false;
    }
    // A region-clamped PSMT8H texture can live below the target while
    // the CLUT lives above it. Bound every tap, including bilinear neighbors.
    let below = r.base < end;
    if below
        && !(first.mode == INDEXED_OPAQUE
            && r.linear
            && r.tex >> 20 & 63 == 0x1b
            && r.clamp & 15 == 10
            && r.base + 4 * (r.coord(i32::MAX, 1) * r.stride + r.coord(i32::MAX, 0) + 1) <= start)
    {
        return false;
    }
    let cached = matches!(
        first.mode,
        LINEAR_OVER | INDEXED_ADD | INDEXED_SUBTRACT | INDEXED_OPAQUE
    ) && gs
        .texture
        .prepare_for_draws(r, &gs.state.vram, width, bottom, true);
    let fast = cached
        && first.mode == LINEAR_OVER
        && draws.iter().all(|d| overlay::eligible(&d.tri, r, d.zbuf));
    let (zstart, mask) = Depth::address_in(first.zbuf, top * stride, u32::MAX);
    let zend = zstart + end - start;
    let depth = if fast {
        &mut [][..]
    } else {
        if zend > gs.state.depth.data.len().min(1 << 22) {
            return false;
        }
        gs.state.depth.data[zstart..zend].as_chunks_mut::<4>().0
    };
    let (dst, source) = gs.state.vram.split_at_mut(end);
    let (prefix, dst) = dst.split_at_mut(start);
    let target = bands::Band {
        y: top,
        color: dst.as_chunks_mut::<4>().0,
        rgb: gs.pixels[top * width * 3..(bottom + 1) * width * 3]
            .as_chunks_mut::<3>()
            .0,
        depth,
    };
    let tex = &gs.texture;
    if fast {
        let lanes = overlay_lanes(work, bottom + 1 - top);
        gs.dirty |= bands::render_with_lanes(target, stride, width, lanes, |band| {
            let mut dirty = false;
            for (i, (row, line)) in band
                .color
                .chunks_mut(stride)
                .zip(band.rgb.chunks_mut(width))
                .enumerate()
            {
                // SAFETY: This module requires little-endian AArch64 with NEON.
                dirty |= unsafe { overlay::draw_row(tex, draws, (band.y + i) as i32, row, line) };
            }
            dirty
        });
        return true;
    }
    let mut raster = *r;
    let indices = if below {
        // Only rebase the palette. The index slice starts at VRAM address 0.
        raster.tex -= ((end / 256) as u64) << 37;
        &prefix[..]
    } else {
        raster = r.rebased(end, first.mode);
        &source[..]
    };
    let pass = Pass {
        draws,
        width,
        stride,
        shader: Shader {
            raster,
            indices,
            source,
            cache: cached.then_some(tex),
            z_mask: mask,
            write_z: !Depth::write_masked(r.test, first.zbuf),
        },
    };
    let render = match first.mode {
        GENERAL => Pass::render::<GENERAL>,
        INDEXED_ADD => Pass::render::<INDEXED_ADD>,
        INDEXED_SUBTRACT => Pass::render::<INDEXED_SUBTRACT>,
        INDEXED_OPAQUE => Pass::render::<INDEXED_OPAQUE>,
        INDEXED_CLAMP => Pass::render::<INDEXED_CLAMP>,
        INDEXED_REPEAT => Pass::render::<INDEXED_REPEAT>,
        INDEXED_OVER => Pass::render::<INDEXED_OVER>,
        RGBA_OVER => Pass::render::<RGBA_OVER>,
        LINEAR_OVER => Pass::render::<LINEAR_OVER>,
        _ => return false,
    };
    gs.dirty |= bands::render(target, stride, width, |band| render(&pass, band));
    true
}

struct Pass<'a> {
    draws: &'a [Deferred],
    shader: Shader<'a>,
    width: usize,
    stride: usize,
}

impl Pass<'_> {
    fn render<const MODE: u8>(&self, band: bands::Band<'_>) -> bool {
        let mut dirty = false;
        let last = band.y + band.rgb.len() / self.width - 1;
        for d in self.draws {
            let [x0, x1, y0, y1] = d.scissor;
            let y0 = band.y.max(y0 as usize);
            let y1 = last.min(y1 as usize);
            if y0 > y1 {
                continue;
            }
            let Triangle { a, b, c, .. } = d.tri;
            let edges = [(b, c), (c, a), (a, b)];
            let dx = edges.map(|(p, q)| i64::from(p.y - q.y) * 16);
            let bias = edges.map(|(p, q)| i64::from(!(q.y < p.y || (q.y == p.y && q.x > p.x))));
            for y in y0..=y1 {
                let weights = edges.map(|(p, q)| edge(p, q, x0 * 16 + 8, y as i32 * 16 + 8));
                let span = covered_span(weights, dx, bias, x1 - x0 + 1);
                if span.is_empty() {
                    continue;
                }
                let x = (x0 + span.start) as usize;
                let n = span.len();
                let at = (y - band.y) * self.stride + x;
                let pos = (y - band.y) * self.width + x;
                let color = band.color[at..at + n].as_flattened_mut();
                let rgb = band.rgb[pos..pos + n].as_flattened_mut();
                let z = band.depth[at..at + n].as_flattened_mut();
                let mut w = std::array::from_fn(|i| weights[i] + span.start as i64 * dx[i]);
                let full = n & !3;
                // SAFETY: Compiled only on little-endian AArch64 with NEON.
                if full > 0 {
                    dirty |= unsafe {
                        self.shader
                            .shade::<MODE>(&d.tri, w, dx, color, rgb, z)
                            .into_iter()
                            .any(|lane| lane != 0)
                    };
                }
                if full < n {
                    // Pad the final vector locally. Never read or publish a
                    // neighbor outside coverage, even at a band boundary.
                    for i in 0..3 {
                        w[i] += full as i64 * dx[i];
                    }
                    let mut rgba = [0; 16];
                    let mut scan = [0; 12];
                    let mut zs = [0; 16];
                    let size = n - full;
                    rgba[..size * 4].copy_from_slice(&color[full * 4..]);
                    scan[..size * 3].copy_from_slice(&rgb[full * 3..]);
                    zs[..size * 4].copy_from_slice(&z[full * 4..]);
                    // SAFETY: Local vectors are fully initialized. Only
                    // covered lanes participate in the dirty flag.
                    dirty |= unsafe {
                        self.shader
                            .shade::<MODE>(&d.tri, w, dx, &mut rgba, &mut scan, &mut zs)[..size]
                            .iter()
                            .any(|&lane| lane != 0)
                    };
                    color[full * 4..].copy_from_slice(&rgba[..size * 4]);
                    rgb[full * 3..].copy_from_slice(&scan[..size * 3]);
                    z[full * 4..].copy_from_slice(&zs[..size * 4]);
                }
            }
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gs::{FGE, Vertex};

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
    fn tiled_framebuffer_only_draws_match_scalar_including_zero_alpha() {
        for format in [0x13, 0x14] {
            for blend in [false, true] {
                let (mut gs, mut r, mut tri) = scene();
                gs.state.depth.data.resize(320 * 237 * 4, 0);
                gs.state.depth.test[0] = 0x31001;
                r.test = gs.state.depth.test[0];
                r.prim = if blend { 0x5b } else { 0x1b };
                r.blend = 0x44;
                r.layout = 0x8000;
                r.tex = (r.tex & !(63 << 20)) | (format << 20);
                tri.flat = false;
                tri.a.color = [160, 80, 130, 0];
                tri.b.color = [128, 90, 240, 0];
                tri.c.color = [100, 130, 80, 121];
                let mut reference = gs.clone();
                reference.rasterize_cpu::<GENERAL>(tri, &r);
                assert!(queue::<GENERAL>(&mut gs, tri, &r));
                let draws = std::mem::take(&mut gs.worker_draws);
                assert!(draw(&mut gs, &draws));
                assert!(gs.pixels == reference.pixels);
                assert!(gs.state.vram == reference.state.vram);
                assert!(gs.state.depth.data == reference.state.depth.data);
            }
        }
    }

    #[test]
    fn small_clipped_triangles_share_one_dispatch_in_submission_order() {
        let (mut gs, r, mut tri) = scene();
        gs.scissor = [8, 39, 9, 32];
        let mut reference = gs.clone();
        for i in 0..12 {
            tri.last = [237, 83, i * 9, 100];
            reference.rasterize_cpu::<LINEAR_OVER>(tri, &r);
            assert!(queue::<LINEAR_OVER>(&mut gs, tri, &r));
        }
        let draws = std::mem::take(&mut gs.worker_draws);
        assert!(!draw(&mut gs, &draws[..1]));
        assert!(draw(&mut gs, &draws));
        assert!(gs.dirty);
        assert!(gs.pixels == reference.pixels);
        assert!(gs.state.vram == reference.state.vram);
        assert!(gs.state.depth.data == reference.state.depth.data);
    }

    #[test]
    fn wide_overlays_require_both_work_and_height() {
        assert_eq!(overlay_lanes((1 << 22) - 1, 384), 4);
        assert_eq!(overlay_lanes(1 << 24, 127), 4);
        assert_eq!(overlay_lanes(1 << 22, 128), 8);
    }

    #[test]
    fn parallel_overlays_match_ordered_draws_at_clamped_edges_and_in_gaps() {
        let (mut gs, r, mut tri) = scene();
        let mut reference = gs.clone();
        // Exercise the wide pool, including a partial final band.
        for i in 0..144 {
            let i = i % 24;
            tri.last = [237, 83, i * 9, if i % 3 == 0 { 0 } else { i * 10 }];
            gs.scissor = match i % 3 {
                0 => [3, 154, 1, 236],
                1 => [174, 315, 1, 236],
                _ => [18, 150, 12, 185],
            };
            reference.scissor = gs.scissor;
            reference.rasterize_cpu::<LINEAR_OVER>(tri, &r);
            assert!(queue::<LINEAR_OVER>(&mut gs, tri, &r));
        }
        let draws = std::mem::take(&mut gs.worker_draws);
        let work = draws
            .iter()
            .map(|d| {
                let [l, h, t, b] = d.scissor;
                ((h - l + 1) * (b - t + 1)) as usize
            })
            .sum();
        assert_eq!(overlay_lanes(work, 236), 8);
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
        assert!(!overlay::eligible(&tri, &r, gs.state.depth.buffer[0]));
        gs.state.depth.buffer[0] = 1 << 32;
        tri.b.stq[2] = 0.0f32.to_bits();
        assert!(!overlay::eligible(&tri, &r, gs.state.depth.buffer[0]));
        tri.b.stq[2] = 1.0f32.to_bits();
        r.base = 0;
        r.tex &= !0x3fff;
        let mut reference = gs.clone();
        for _ in 0..16 {
            assert!(queue::<LINEAR_OVER>(&mut gs, tri, &r));
            reference.rasterize_cpu::<LINEAR_OVER>(tri, &r);
        }
        let draws = std::mem::take(&mut gs.worker_draws);
        assert!(!draw(&mut gs, &draws));
        gs.worker_draws = draws;
        drain(&mut gs);
        assert_eq!(gs.pixels, reference.pixels);
        assert_eq!(gs.state.vram, reference.state.vram);
    }

    #[test]
    fn fogged_indexed_batches_match_scalar_color_alpha_and_depth() {
        for (format, fog, flat) in [
            (0x13, [0, 137, 255], true),
            (0x14, [0; 3], false),
            (0x1b, [255; 3], false),
            (0x1b, [0, 137, 255], false),
        ] {
            let (mut gs, _, mut tri) = scene();
            let st = &mut gs.state;
            st.prim = 0x1b | FGE;
            st.fog_color = [12, 241, 79];
            st.depth.test[0] = 0x5010d;
            st.depth.buffer[0] = 0;
            st.depth.data = (0..80_000u32)
                .flat_map(|i| (i % 21).to_le_bytes())
                .collect();
            st.tex0 = (st.tex0 & !(63 << 20)) | (format << 20);
            if format == 0x1b {
                // Indices below the framebuffer, palette above it.
                gs.frame[0] |= 8;
                st.tex0 &= !0x3fff;
                st.clamp[0] = 10 | (255 << 14) | (63 << 34);
            }
            let target = gs.target();
            let r = Raster::new(&gs.state, target);
            [tri.a.fog, tri.b.fog, tri.c.fog] = fog;
            tri.flat = flat;
            tri.a.color = [255, 1, 63, 0];
            tri.b.color = [12, 233, 192, 171];
            tri.b.stq[2] = 0.72f32.to_bits();
            let mut reference = gs.clone();
            reference.rasterize_cpu::<GENERAL>(tri, &r);
            assert!(queue::<INDEXED_OPAQUE>(&mut gs, tri, &r));
            let draws = std::mem::take(&mut gs.worker_draws);
            assert!(draw(&mut gs, &draws));
            assert!(gs.dirty && reference.dirty);
            assert!(gs.pixels == reference.pixels);
            assert!(gs.state.vram == reference.state.vram);
            assert!(gs.state.depth.data == reference.state.depth.data);
        }
    }

    #[test]
    fn overlapping_fogged_indices_fall_back_to_scalar_fog() {
        let (mut gs, _, mut tri) = scene();
        gs.frame[0] |= 8;
        gs.state.prim = 0x13 | FGE;
        gs.state.fog_color = [109, 65, 33];
        gs.state.tex0 = (gs.state.tex0 & !((63 << 20) | 0x3fff)) | (0x1b << 20);
        gs.state.clamp[0] = 10 | (255 << 14) | (127 << 34);
        gs.state.depth.test[0] = 0x5000d;
        gs.state.depth.data.resize(320 * 237 * 4, 0);
        let target = gs.target();
        let r = Raster::new(&gs.state, target);
        tri.a.fog = 0;
        let mut reference = gs.clone();
        reference.rasterize_cpu::<GENERAL>(tri, &r);
        assert!(queue::<INDEXED_OPAQUE>(&mut gs, tri, &r));
        let draws = std::mem::take(&mut gs.worker_draws);
        assert!(!draw(&mut gs, &draws));
        gs.draw_cpu_list(&draws);
        assert!(gs.pixels == reference.pixels);
        assert!(gs.state.vram == reference.state.vram);
    }

    fn compare<const MODE: u8>(test: u32, masked: bool) {
        let (mut gs, mut r, mut tri) = scene();
        let zbuf = (u64::from(masked) << 32) | (2 << 24) | 1;
        gs.state.depth.buffer[0] = zbuf;
        gs.state.depth.test[0] = test;
        gs.state.depth.data = (0..80_000u32)
            .flat_map(|i| (i % 32).to_le_bytes())
            .collect();
        r.test = test;
        if matches!(MODE, INDEXED_CLAMP | RGBA_OVER) {
            r.clamp = 10 | (127 << 14) | (63 << 34);
        } else if MODE == INDEXED_REPEAT {
            r.clamp = 15 | (127 << 4) | (127 << 24);
        } else if MODE == INDEXED_OVER {
            r.clamp = 1;
        } else if MODE == INDEXED_OPAQUE {
            r.tex = (r.tex & !(63 << 20)) | (0x14 << 20);
        } else if MODE == INDEXED_SUBTRACT {
            r.clamp = 0;
        }
        tri.flat = MODE == RGBA_OVER;
        tri.a.color = [220, 73, 15, 255];
        tri.b.color = [30, 143, 200, 7];
        tri.c.color = [18, 25, 240, 127];
        tri.a.stq[2] = 0.8f32.to_bits();
        tri.c.stq[2] = 1.6f32.to_bits();
        let mut serial = gs.clone();
        for i in 0..7 {
            tri.a.z = 0x10000 + i * 5;
            tri.b.z = 0x10018 - i;
            tri.c.z = 0x10012 + i * 3;
            tri.a.stq[0] = (i as f32 * 0.1).to_bits();
            assert!(queue::<MODE>(&mut gs, tri, &r));
            serial.rasterize_cpu::<MODE>(tri, &r);
        }
        // Later register writes must not change the queued depth mapping.
        gs.state.depth.buffer[0] = 0;
        let draws = std::mem::take(&mut gs.worker_draws);
        assert!(draw(&mut gs, &draws));
        assert_eq!(gs.dirty, serial.dirty);
        assert!(gs.pixels == serial.pixels, "scanout mode {MODE}");
        assert!(gs.state.vram == serial.state.vram, "color mode {MODE}");
        assert!(
            gs.state.depth.data == serial.state.depth.data,
            "depth mode {MODE}"
        );
    }

    #[test]
    fn depth_and_gouraud_batches_match_ordered_fragments() {
        compare::<INDEXED_ADD>(0x5000d, true);
        compare::<INDEXED_SUBTRACT>(0x7000d, true);
        compare::<LINEAR_OVER>(0x5078b, false);
        compare::<INDEXED_OPAQUE>(0x7010d, false);
        compare::<INDEXED_CLAMP>(0x31001, false);
        compare::<INDEXED_REPEAT>(0x3000d, false);
        compare::<INDEXED_OVER>(0x5000d, false);
        compare::<RGBA_OVER>(0x7000d, false);
    }

    #[test]
    fn rejected_single_pixel_does_not_publish_padding_lanes() {
        let (mut gs, r, mut tri) = scene();
        // Only the first lane is covered, and Q vanishes exactly there.
        tri.a.x = 0;
        tri.a.y = 0;
        tri.b.x = 1024;
        tri.b.y = 0;
        tri.c.x = 0;
        tri.c.y = 512;
        tri.area = edge(tri.a, tri.b, tri.c.x, tri.c.y);
        tri.a.stq[2] = (-8.0f32).to_bits();
        tri.b.stq[2] = 1016.0f32.to_bits();
        tri.c.stq[2] = tri.a.stq[2];
        gs.scissor = [0, 0, 0, 0];
        assert!(queue::<LINEAR_OVER>(&mut gs, tri, &r));
        let pass = Pass {
            draws: &gs.worker_draws,
            width: 1,
            stride: 1,
            shader: Shader {
                raster: r,
                source: &gs.state.vram,
                indices: &gs.state.vram,
                cache: None,
                z_mask: u32::MAX,
                write_z: false,
            },
        };
        let mut color = [[12; 4]];
        let mut rgb = [[34; 3]];
        let band = bands::Band {
            y: 0,
            color: &mut color,
            rgb: &mut rgb,
            depth: &mut [[0; 4]],
        };
        assert!(!pass.render::<LINEAR_OVER>(band));
        assert_eq!(color, [[12; 4]]);
        assert_eq!(rgb, [[34; 3]]);
    }

    #[test]
    fn wrapped_depth_or_overlapping_palette_falls_back_before_drawing() {
        let (mut gs, mut r, mut tri) = scene();
        tri.flat = false;
        gs.state.depth.data.resize(1 << 22, 0);
        for buf in [511, 0] {
            gs.state.depth.buffer[0] = buf;
            if buf == 0 {
                r.tex &= !(0x3fff << 37);
            }
            for _ in 0..6 {
                assert!(queue::<LINEAR_OVER>(&mut gs, tri, &r));
            }
            let draws = std::mem::take(&mut gs.worker_draws);
            assert!(!draw(&mut gs, &draws));
            assert!(!gs.dirty);
        }
    }
}
