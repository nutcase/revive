//! Scanline paths for compositing screen-space layers.
use super::{GsState, Raster, SUBTRACT_SOURCE, Triangle, blend_pixel};

impl Raster {
    // Magnifying an RGB surface by two reuses a pair of vertical sums
    // for two output pixels. Interpolate before blending, even at edges.
    pub(super) fn double_width_row(
        &self,
        st: &mut GsState,
        pixels: &mut [[u8; 3]],
        (x, y): (usize, usize),
        (u, v): (i32, i32),
        alpha: u8,
    ) -> bool {
        let Some((base, stride, 0)) = self.target else {
            return false;
        };
        let format = self.tex >> 20 & 63;
        if format > 1
            || (format == 0 && self.tex & (1 << 34) != 0)
            || self.clamp & 3 != 1
            || self.test & 1 != 0
            || (self.test & (1 << 16) != 0
                && (self.test >> 17 & 3 != 1 || st.depth.buffer[self.ctx] >> 32 == 0))
            || u > i32::MAX - 8 * pixels.len() as i32
            || alpha == 0
            || alpha > 128
            || (self.prim & 0x40 != 0 && !self.uses_source_over())
        {
            return false;
        }
        let n = pixels.len();
        let dst = base / 4 + y * stride + x;
        let ram = st.vram.as_chunks_mut::<4>().0;
        let row = |j| self.base / 4 + self.coord(j, 1) * self.stride;
        let (a, b) = (row(v >> 4), row((v >> 4) + 1));
        let min = self.coord(u >> 4, 0);
        let max = self.coord(((u + (n as i32 - 1) * 8) >> 4) + 1, 0);
        // Overlapping sources need ordered reads after each write.
        if [a, b]
            .into_iter()
            .any(|i| i + max >= ram.len() || (i + min < dst + n && i + max >= dst))
        {
            return false;
        }
        let fy = (v & 15) as u64;
        let column = |ram: &[[u8; 4]], i| {
            let i = self.coord(i, 0);
            Self::column(ram[a + i], ram[b + i], fy)
        };
        let weight = if self.prim & 0x40 != 0 {
            u64::from(alpha)
        } else {
            128
        };
        let mut left = column(ram, u >> 4);
        let mut right = column(ram, (u >> 4) + 1);
        let mut frac = (u & 15) as u64;
        let mut next = (u >> 4) + 2;
        for (i, pixel) in pixels.iter_mut().enumerate() {
            if frac >= 16 {
                left = right;
                right = column(ram, next);
                next += 1;
                frac -= 16;
            }
            let src = Self::mix_columns(left, right, frac);
            frac += 8;
            Self::blend_rgb(&mut ram[dst + i], src.to_le_bytes(), alpha, weight, pixel);
        }
        true
    }

    #[inline(always)]
    fn blend_rgb(d: &mut [u8; 4], src: [u8; 4], alpha: u8, weight: u64, pixel: &mut [u8; 3]) {
        let old = Self::expand(*d);
        let rgb = (old * (128 - weight) + Self::expand(src) * weight) >> 7;
        let out = (rgb as u32 & 0xff00ff) | ((rgb >> 24) as u32 & 0xff00);
        *d = (out | (u32::from(alpha) << 24)).to_le_bytes();
        pixel.copy_from_slice(&d[..3]);
    }
}

// A flat fill or vertical gradient has one color per scanline.
// For additive overlays also require V to be constant across the row.
pub(super) enum Layer {
    Solid,
    Indexed { du: i64 },
    Rgb { du: i64, dv: i64, write_z: bool },
}

impl Layer {
    pub(super) fn new(
        tri: Triangle,
        raster: &Raster,
        dx: [i64; 3],
        last_pixel: (i32, i32),
        zbuf: u64,
    ) -> Option<Self> {
        let (base, stride, 0) = raster.target? else {
            return None;
        };
        if raster.prim & super::FGE != 0
            || (raster.test & (1 << 16) != 0 && raster.test >> 17 & 3 != 1)
            || (raster.test & 1 != 0 && raster.test & 0x3fff != 0xd)
            || raster.blend == super::SCALED_DIFFERENCE
        {
            return None;
        }
        let Triangle {
            a,
            b,
            c,
            area,
            flat,
            ..
        } = tri;
        if !flat
            && (0..4).any(|k| {
                dx[0] * i64::from(a.color[k])
                    + dx[1] * i64::from(b.color[k])
                    + dx[2] * i64::from(c.color[k])
                    != 0
            })
        {
            return None;
        }
        let write_z = raster.test & (1 << 16) != 0 && zbuf >> 32 == 0;
        if raster.prim & 16 == 0 {
            return (!write_z).then_some(Self::Solid);
        }
        let (x1, y1) = last_pixel;
        let du = dx[0] * i64::from(a.uv.0) + dx[1] * i64::from(b.uv.0) + dx[2] * i64::from(c.uv.0);
        let dv = dx[0] * i64::from(a.uv.1) + dx[1] * i64::from(b.uv.1) + dx[2] * i64::from(c.uv.1);
        let format = raster.tex >> 20 & 63;
        if raster.prim & 0x140 == 0x140
            && raster.uses_source_over()
            && raster.linear
            && raster.clamp & 15 == 5
            && (format == 1 || (format == 0 && raster.tex & (1 << 34) == 0))
            && flat
            && tri.last[..3] == [128; 3]
            && (1..=128).contains(&tri.last[3])
        {
            return Some(Self::Rgb { du, dv, write_z });
        }
        // A stretched, indexed additive overlay can cover many pixels
        // with the same filtered texel. Only reuse it for disjoint buffers.
        let end = base + 4 * (y1 as usize * stride + x1 as usize + 1);
        if write_z
            || raster.prim & 0x140 != 0x140
            || raster.blend != 0x48
            || !raster.linear
            || !matches!(raster.tex >> 20 & 63, 0x13 | 0x14)
            || end > raster.base
            || end > (raster.tex >> 37 & 0x3fff) as usize * 256
            || du < 0
            || du >= area / 2
            || dv != 0
        {
            return None;
        }
        Some(Self::Indexed { du })
    }

    // RGB layers have constant, nonzero alpha and ZTST=ALWAYS. When
    // Z writes are enabled, preserve the exact per-pixel interpolation,
    // including rounding at large Z values on screen-sized triangles.
    pub(super) fn write_depth(
        &self,
        depth: &mut super::Depth,
        ctx: usize,
        tri: Triangle,
        mut weights: [i64; 3],
        dx: [i64; 3],
        range: std::ops::Range<usize>,
    ) {
        if !matches!(self, Self::Rgb { write_z: true, .. }) {
            return;
        }
        if tri.constant_depth() {
            depth.fill(ctx, range.start, tri.a.z, range.len());
            return;
        }
        for i in range {
            depth.store(Some(depth.address(ctx, i, tri.depth(weights))));
            for k in 0..3 {
                weights[k] += dx[k];
            }
        }
    }

    pub(super) fn draw(
        &self,
        ram: &mut [u8],
        raster: &Raster,
        tri: Triangle,
        weights: [i64; 3],
        src: [u8; 4],
        pos: usize,
        pixels: &mut [[u8; 3]],
    ) {
        let Triangle { a, b, c, area, .. } = tri;
        let sum = |s: i32, t: i32, u: i32| {
            weights[0] * i64::from(s) + weights[1] * i64::from(t) + weights[2] * i64::from(u)
        };
        if let Self::Rgb { du, dv, .. } = *self {
            let mut su = sum(a.uv.0, b.uv.0, c.uv.0);
            let mut sv = sum(a.uv.1, b.uv.1, c.uv.1);
            let ram = ram.as_chunks_mut::<4>().0;
            let xmax = (1 << ((raster.tex >> 26) & 15)) - 1;
            let ymax = (1 << ((raster.tex >> 30) & 15)) - 1;
            // Keep the taps ahead of each individual write for in-place effects.
            for (i, pixel) in pixels.iter_mut().enumerate() {
                let u = (su.div_euclid(area) as i32).saturating_sub(8);
                let v = (sv.div_euclid(area) as i32).saturating_sub(8);
                su += du;
                sv += dv;
                let x = |k: i32| ((u >> 4) + k).clamp(0, xmax) as usize;
                let row = |k: i32| {
                    raster.base / 4 + ((v >> 4) + k).clamp(0, ymax) as usize * raster.stride
                };
                let tap = |i: usize| ram.get(i).copied().unwrap_or_default();
                let color = Raster::mix4(
                    u,
                    v,
                    [
                        tap(row(0) + x(0)),
                        tap(row(0) + x(1)),
                        tap(row(1) + x(0)),
                        tap(row(1) + x(1)),
                    ],
                );
                Raster::blend_rgb(&mut ram[pos + i], color, src[3], u64::from(src[3]), pixel);
            }
            return;
        } else if let Self::Indexed { du } = *self {
            let mut num = sum(a.uv.0, b.uv.0, c.uv.0);
            let v = (sum(a.uv.1, b.uv.1, c.uv.1).div_euclid(area) as i32).saturating_sub(8);
            let mut i = 0;
            while i < pixels.len() {
                let u = num.div_euclid(area);
                let count = if du == 0 {
                    pixels.len()
                } else {
                    (((u + 1) * area - 1 - num) / du + 1) as usize
                };
                let end = (i + count).min(pixels.len());
                // Shading over black gives the additive contribution. Reuse
                // it until the next 1/16-texel boundary, with the same floor
                // division as the single-fragment path for negative UVs.
                let mut delta = [0; 3];
                if let Some(alpha) =
                    raster.shade::<true>(ram, &mut delta, src, (u as i32).saturating_sub(8), v, 0)
                {
                    for d in &mut ram.as_chunks_mut::<4>().0[pos + i..pos + end] {
                        for k in 0..3 {
                            d[k] = d[k].saturating_add(delta[k]);
                        }
                        d[3] = alpha;
                    }
                }
                num += du * (end - i) as i64;
                i = end;
            }
        } else {
            let dst = &mut ram.as_chunks_mut::<4>().0[pos..pos + pixels.len()];
            let alpha = i32::from(src[3]);
            if alpha == 0 && (raster.test & 1 != 0 || raster.prim & 64 != 0) {
                // A rejected fragment still refreshes the RGB mirror.
            } else if raster.prim & 64 == 0 || (alpha == 128 && raster.uses_source_over()) {
                dst.fill(src);
            } else if matches!(raster.blend, 0x48 | SUBTRACT_SOURCE) {
                let sign = if raster.blend == 0x48 { 1 } else { -1 };
                let delta = src.map(|v| ((sign * i32::from(v) * alpha) >> 7) as i16);
                for d in &mut *dst {
                    for k in 0..3 {
                        d[k] = (i16::from(d[k]) + delta[k]).clamp(0, 255) as u8;
                    }
                    d[3] = src[3];
                }
            } else {
                for d in &mut *dst {
                    blend_pixel(d, src);
                }
            }
        }
        let dst = &ram.as_chunks::<4>().0[pos..pos + pixels.len()];
        for (p, d) in pixels.iter_mut().zip(dst) {
            p.copy_from_slice(&d[..3]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{GENERAL, Graphics, Vertex, edge};
    use super::*;

    #[test]
    fn magnified_rgb_matches_ordered_reads_at_clamped_edges() {
        for (prim, alpha) in [(0x116, 128), (0x156, 32), (0x156, 93)] {
            for u in -16..16 {
                let mut st = GsState {
                    prim,
                    tex0: (1 << 20) | (4 << 26) | (2 << 30),
                    clamp: [5, 0],
                    vram: (0..1024).map(|i| (i * 71 + i / 3) as u8).collect(),
                    ..Default::default()
                };
                let mut reference = st.clone();
                let r = Raster::new(&st, Some((512, 64, 0)));
                let mut pixels = [[0; 3]; 35];
                assert!(r.double_width_row(&mut st, &mut pixels, (0, 0), (u, 11), alpha));
                for (x, pixel) in pixels.iter().enumerate() {
                    let mut expected = [0; 3];
                    reference.draw::<true>(
                        &r,
                        (x, 0, 0, 0),
                        &mut expected,
                        [128, 128, 128, alpha],
                        u + x as i32 * 8,
                        11,
                    );
                    assert_eq!(*pixel, expected);
                }
                assert_eq!(st.vram, reference.vram);
                let overlap = Raster::new(&st, Some((4, 64, 0)));
                assert!(!overlap.double_width_row(&mut st, &mut pixels, (0, 0), (u, 11), alpha));
            }
        }
    }

    #[test]
    fn clipped_gradients_and_stretched_textures_match_pixel_path() {
        for (prim, blend) in [
            (0x4c, 0x42),
            (0x4c, 0x44),
            (0x4c, 0x48),
            (0x15c, 0x48),
            (0x154, 0x44),
        ] {
            for offset in [(0, 0), (-4, 4), (4, -4)] {
                let mut gs = Graphics::new();
                gs.sample_offset = offset;
                gs.scissor = [3, 61, 1, 12];
                gs.state.prim = prim;
                gs.state.blend[0] = blend;
                gs.state.depth.test[0] = 0xd;
                gs.state.filter[0] = 32;
                gs.state.tex0 = (0x14 << 20) | (4 << 26) | (4 << 30) | (1 << 34) | 16 | (20 << 37);
                gs.state.vram = (0..8192).map(|i| (i * 47 + i / 37) as u8).collect();
                let vertex = |x, y, uv, color| Vertex {
                    x,
                    y,
                    uv,
                    color,
                    stq: [0; 3],
                    fog: 0,
                    z: 0,
                };
                let a = vertex(-8, 0, (-5, 1), [254, 8, 128, 19]);
                let b = vertex(1024, 0, (12, 1), a.color);
                let c = vertex(-8, 256, (-5, 235), [9, 228, 10, 172]);
                let (a, b, c) = if prim == 0x154 {
                    gs.state.depth.test[0] |= 3 << 16;
                    gs.state.depth.buffer[0] = if offset.0 == 0 { 1 << 32 } else { 2 << 24 };
                    gs.state.clamp[0] = 5;
                    gs.state.tex0 = (1 << 20) | (4 << 26) | (4 << 30) | 16;
                    let mut b = vertex(1024, 0, (325, 231), a.color);
                    if offset.0 > 0 {
                        b.z = 0xffff_fffe;
                    }
                    (a, b, vertex(-8, 256, (197, -41), [128, 128, 128, 73]))
                } else {
                    (a, b, c)
                };
                let tri = Triangle {
                    a,
                    b,
                    c,
                    area: edge(a, b, c.x, c.y),
                    last: c.color,
                    flat: prim == 0x154,
                };
                let r = Raster::new(&gs.state, Some((0, 64, 0)));
                assert!(
                    Layer::new(
                        tri,
                        &r,
                        [-4096, 4096, 0],
                        (61, 12),
                        gs.state.depth.buffer[0]
                    )
                    .is_some()
                );
                let mut reference = gs.clone();
                gs.rasterize_clipped::<GENERAL>(tri, &r);
                // Narrow tiles force the per-pixel implementation.
                for left in (3..=61).step_by(8) {
                    reference.scissor = [left, (left + 7).min(61), 1, 12];
                    reference.rasterize_clipped::<GENERAL>(tri, &r);
                }
                assert_eq!(gs.state.vram, reference.state.vram);
                assert_eq!(gs.pixels, reference.pixels);
                assert_eq!(gs.state.depth.data, reference.state.depth.data);
            }
        }
    }
}
