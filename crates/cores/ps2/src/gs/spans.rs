//! Scanline paths for compositing screen-space layers.
use super::{Depth, Graphics, GsState, Raster, SUBTRACT_SOURCE, Sprite, Triangle, blend_pixel};

// The native GS often receives a full-screen copy as a series of narrow
// strips. Batch unblended 1:1 reads or additive sprites with read-only depth.
// No destination row may alias the source, even across separate strips.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Graphics {
    pub(super) fn queue_blit(&mut self, sprite: Sprite) -> bool {
        #[cfg(all(target_feature = "neon", target_endian = "little"))]
        if super::neon::additive::eligible(self, &sprite) {
            if self.worker_blits.len() >= 512
                || self
                    .worker_blits
                    .first()
                    .is_some_and(|s| s.raster != sprite.raster || s.zbuf != sprite.zbuf)
            {
                self.flush_blits();
            }
            self.worker_blits.push(sprite);
            return true;
        }
        let r = sprite.raster;
        let Some((base, stride, mask)) = r.target else {
            return false;
        };
        let [x0, y0, x1, y1] = sprite.bounds;
        if !sprite.linear
            || self.sample_offset != (0, 0)
            || r.prim & 0x70 != 0x10
            || mask & 0xffffff == 0xffffff
            || r.test != 0x30000
            || sprite.zbuf >> 32 == 0
            || sprite.color != [128; 4]
            || r.tex >> 20 & 63 > 1
            || r.clamp & 15 != 5
            || i64::from(sprite.uv[1].0) - i64::from(sprite.uv[0].0)
                != i64::from(sprite.rect[2] - sprite.rect[0])
            || x1 as usize > stride
            || (x1 - x0) * (y1 - y0) < 4096
            || base + 4 * stride * y1 as usize > r.base
            || r.base > self.state.vram.len()
            || sprite.u_at(x0, 0).checked_add((x1 - x0 - 1) * 16).is_none()
        {
            return false;
        }
        if self.worker_blits.len() >= 64
            || self
                .worker_blits
                .first()
                .is_some_and(|s| s.raster != r || s.bounds[1] != y0 || s.bounds[3] != y1)
        {
            self.flush_blits();
        }
        self.worker_blits.push(sprite);
        true
    }

    #[inline]
    pub(super) fn flush_blits(&mut self) {
        let Some(first) = self.worker_blits.first() else {
            return;
        };
        #[cfg(all(target_feature = "neon", target_endian = "little"))]
        if first.raster.prim & 0x40 != 0 {
            super::neon::additive::draw(self);
            self.worker_blits.clear();
            return;
        }
        let (base, stride, mask) = first.raster.target.unwrap();
        let [_, y0, _, y1] = first.bounds.map(|x| x as usize);
        let width = self.width;
        let (dst, tex) = self.state.vram.split_at_mut(first.raster.base);
        let target = super::bands::Band {
            y: y0,
            color: &mut dst.as_chunks_mut::<4>().0[base / 4 + y0 * stride..base / 4 + y1 * stride],
            rgb: &mut self.pixels.as_chunks_mut::<3>().0[y0 * width..y1 * width],
            depth: &mut [],
        };
        // The read-only slice starts at the common texture base. Each
        // band replays the strips in order, including any overlapping X.
        let mut r = first.raster;
        r.base = 0;
        let draws = &self.worker_blits;
        super::bands::render(target, stride, width, |band| {
            for s in draws {
                let [x0, _, x1, _] = s.bounds.map(|x| x as usize);
                let start = s.u_at(x0 as i32, 0);
                // queue_blit guarantees 1:1 horizontal steps and clamp on both
                // axes. Only take contiguous source rows that need no X clamp.
                #[cfg(all(target_feature = "neon", target_endian = "little"))]
                let direct = mask == 0xff00_0000
                    && start >= 0
                    && start & 15 == 0
                    && (start >> 4) as usize + (x1 - x0) <= 1 << ((r.tex >> 26) & 15);
                for (i, (out, line)) in band
                    .color
                    .chunks_mut(stride)
                    .zip(band.rgb.chunks_mut(width))
                    .enumerate()
                {
                    let v = s.v_at((band.y + i) as i32, 0);
                    #[cfg(all(target_feature = "neon", target_endian = "little"))]
                    if direct {
                        let src = tex.as_chunks::<4>().0;
                        let row = |y| {
                            let offset = r.coord(y, 1) * r.stride + (start >> 4) as usize;
                            src.get(offset..offset + (x1 - x0))
                        };
                        if let (Some(top), Some(bottom)) = (row(v >> 4), row((v >> 4) + 1)) {
                            super::neon::vertical_copy(
                                &mut out[x0..x1],
                                &mut line[x0..x1],
                                top,
                                bottom,
                                (v & 15) as u8,
                            );
                            continue;
                        }
                    }
                    let column = |x| {
                        Raster::column(
                            r.sample(tex, x, v >> 4),
                            r.sample(tex, x, (v >> 4) + 1),
                            (v & 15) as u64,
                        )
                    };
                    let mut left = column(start >> 4);
                    for (j, (d, p)) in out[x0..x1].iter_mut().zip(&mut line[x0..x1]).enumerate() {
                        let right = column((start >> 4) + j as i32 + 1);
                        let c = Raster::mix_columns(left, right, (start & 15) as u64);
                        left = right;
                        *d = ((u32::from_le_bytes(*d) & mask) | (c & !mask)).to_le_bytes();
                        p.copy_from_slice(&c.to_le_bytes()[..3]);
                    }
                }
            }
            true
        });
        self.worker_blits.clear();
    }
}

impl Graphics {
    // Precompute horizontal sampling once per sprite. Overlapping
    // surfaces still need ordered reads. Z must be read-only.
    pub(super) fn blend_scaled_rgb(&mut self, sprite: &Sprite, (dx, dy): (i32, i32)) -> bool {
        let r = &sprite.raster;
        let Some((base, stride, 0)) = r.target else {
            return false;
        };
        let [x0, y0, x1, y1] = sprite.bounds.map(|v| v as usize);
        let alpha = sprite.color[3];
        let format = r.tex >> 20 & 63;
        let indexed = format == 0x13;
        let texture_alpha = indexed || (format == 0 && r.tex & (1 << 34) != 0);
        let ztest = r.test >> 16 & 7;
        if r.prim & 0x50 != 0x50
            || !r.uses_source_over()
            || (!indexed && (format > 1 || sprite.color[..3] != [128; 3]))
            || r.clamp & 15 != 5
            || !(1..=128).contains(&alpha)
            || !matches!(ztest, 3 | 5)
            || (r.test & 1 != 0 && r.test & 0x3fff != 0xd && r.test & 0x300f != 0x1001)
            || !Depth::write_masked(r.test, sprite.zbuf)
            || x1 - x0 < 8
            || y1 - y0 < 4
            || base + 4 * ((y1 - 1) * stride + x1) > r.base
        {
            return false;
        }
        let (depth_start, z) = self.state.depth.address(r.ctx, y0 * stride + x0, sprite.z);
        // Let the pixel path handle wrapping or partially backed buffers.
        let depth = if ztest == 5 {
            let len = (y1 - y0 - 1) * stride + x1 - x0;
            let Some(data) = self
                .state
                .depth
                .data
                .get(depth_start..depth_start + 4 * len)
            else {
                return false;
            };
            Some(data.as_chunks::<4>().0)
        } else {
            None
        };
        let w = 1usize << ((r.tex >> 26) & 15);
        let h = 1usize << ((r.tex >> 30) & 15);
        // Expand magnified PSMT8 once, before filtering. Both indices and
        // palette must remain immutable throughout the sprite.
        let expanded;
        let (dst, tex, pitch) = if indexed {
            let palette = (r.tex >> 37 & 0x3fff) as usize * 256;
            if base + 4 * ((y1 - 1) * stride + x1) > palette
                || w * h > (64 * 1024).min((x1 - x0) * (y1 - y0))
            {
                return false;
            }
            let vram = &self.state.vram;
            expanded = (0..w * h)
                .map(|i| r.sample_at(vram, i % w, i / w))
                .collect::<Vec<_>>();
            (
                self.state.vram.as_chunks_mut::<4>().0,
                expanded.as_slice(),
                w,
            )
        } else {
            let Some((dst, tex)) = self
                .state
                .vram
                .as_chunks_mut::<4>()
                .0
                .split_at_mut_checked(r.base / 4)
            else {
                return false;
            };
            if (h - 1) * r.stride + w > tex.len() {
                return false;
            }
            (dst, &tex[..], r.stride)
        };
        let xs: Vec<_> = (x0..x1)
            .map(|x| {
                let u = sprite.u_at(x as i32, dx);
                (
                    r.coord(u >> 4, 0),
                    r.coord((u >> 4) + 1, 0),
                    (u & 15) as u64,
                )
            })
            .collect();
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        let quads: Option<Vec<_>> = if texture_alpha && depth.is_none() {
            xs.as_chunks::<4>()
                .0
                .iter()
                .map(|group| super::neon::ScaledQuad::new(group, w))
                .collect()
        } else {
            None
        };
        let draw_row = |y: usize, out: &mut [[u8; 4]], pixels: &mut [[u8; 3]]| {
            let v = sprite.v_at(y as i32, dy);
            let row = |j| r.coord(j, 1) * pitch;
            let a = row(v >> 4);
            let b = row((v >> 4) + 1);
            let fy = (v & 15) as u64;
            let offset = (y - y0) * stride;
            let zs = depth.map(|data| &data[offset..offset + xs.len()]);
            let scalar_start = 0;
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            ))]
            let scalar_start = if let Some(groups) = &quads {
                let rows = [&tex[a..a + w], &tex[b..b + w]];
                for ((group, dst), rgb) in groups
                    .iter()
                    .zip(out.as_chunks_mut::<4>().0)
                    .zip(pixels.as_chunks_mut::<4>().0)
                {
                    group.draw(rows, v, sprite.color, dst, rgb);
                }
                groups.len() * 4
            } else {
                scalar_start
            };
            for (i, &(l, m, fx)) in xs.iter().enumerate().skip(scalar_start) {
                if zs.is_some_and(|zs| z < u32::from_le_bytes(zs[i])) {
                    continue;
                }
                let left = Raster::column(tex[a + l], tex[b + l], fy);
                let right = Raster::column(tex[a + m], tex[b + m], fy);
                let mut src = Raster::mix_columns(left, right, fx).to_le_bytes();
                if texture_alpha {
                    for (channel, tint) in src.iter_mut().zip(sprite.color) {
                        *channel = ((u16::from(*channel) * u16::from(tint)) >> 7).min(255) as u8;
                    }
                    blend_pixel(&mut out[i], src);
                    pixels[i].copy_from_slice(&out[i][..3]);
                } else {
                    Raster::blend_rgb(&mut out[i], src, alpha, u64::from(alpha), &mut pixels[i]);
                }
            }
        };
        let width = self.width;
        let pixels = self.pixels.as_chunks_mut::<3>().0;
        // Tall narrow strips can also amortize dispatch. Require at least
        // two bands and keep enhanced sample planes on their own workers.
        if (y1 - y0) * xs.len() >= 8 * 1024
            && y1 - y0 > super::bands::HEIGHT
            && self.sample_offset == (0, 0)
            && self.samples.is_none()
            && stride >= x1
            && base / 4 + y1 * stride <= dst.len()
        {
            let band = super::bands::Band {
                y: y0,
                color: &mut dst[base / 4 + y0 * stride..base / 4 + y1 * stride],
                rgb: &mut pixels[y0 * width..y1 * width],
                depth: &mut [],
            };
            super::bands::render(band, stride, width, |band| {
                for (i, (out, line)) in band
                    .color
                    .chunks_mut(stride)
                    .zip(band.rgb.chunks_mut(width))
                    .enumerate()
                {
                    draw_row(band.y + i, &mut out[x0..x1], &mut line[x0..x1]);
                }
                true
            });
        } else {
            for y in y0..y1 {
                let at = base / 4 + y * stride + x0;
                let pos = y * width + x0;
                draw_row(
                    y,
                    &mut dst[at..at + xs.len()],
                    &mut pixels[pos..pos + xs.len()],
                );
            }
        }
        true
    }
}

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
// For indexed overlays also require V to be constant across the row.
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
        // With fixed UVs and blending, zero vertex alpha rejects every
        // texel. Keep the solid path's RGB refresh even for rejected pixels.
        let transparent = raster.prim & 0x140 == 0x140 && flat && tri.last[3] == 0;
        if raster.prim & 16 == 0 || transparent {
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
        // A stretched, indexed overlay can cover many pixels
        // with the same filtered texel. Only reuse it for disjoint buffers.
        let end = base + 4 * (y1 as usize * stride + x1 as usize + 1);
        if write_z
            || raster.prim & 0x140 != 0x140
            || (raster.blend != 0x48 && !raster.uses_source_over())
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
                // Reuse the modulated source up to the next 1/16-texel
                // boundary. Source-over still needs each destination color.
                let tex =
                    raster.bilinear::<{ super::GENERAL }>(ram, (u as i32).saturating_sub(8), v);
                let color = std::array::from_fn(|k| {
                    ((u16::from(tex[k]) * u16::from(src[k])) >> 7).min(255) as u8
                });
                Self::fill(
                    &mut ram.as_chunks_mut::<4>().0[pos + i..pos + end],
                    raster,
                    color,
                );
                num += du * (end - i) as i64;
                i = end;
            }
        } else {
            let dst = &mut ram.as_chunks_mut::<4>().0[pos..pos + pixels.len()];
            Self::fill(dst, raster, src);
        }
        let dst = &ram.as_chunks::<4>().0[pos..pos + pixels.len()];
        for (p, d) in pixels.iter_mut().zip(dst) {
            p.copy_from_slice(&d[..3]);
        }
    }

    #[inline]
    fn fill(dst: &mut [[u8; 4]], raster: &Raster, src: [u8; 4]) {
        let alpha = i32::from(src[3]);
        if alpha == 0 && (raster.test & 1 != 0 || raster.prim & 64 != 0) {
            // A rejected fragment still refreshes the RGB mirror.
        } else if raster.prim & 64 == 0 || (alpha == 128 && raster.uses_source_over()) {
            dst.fill(src);
        } else if matches!(raster.blend, 0x48 | SUBTRACT_SOURCE) {
            let sign = if raster.blend == 0x48 { 1 } else { -1 };
            let delta = src.map(|v| ((sign * i32::from(v) * alpha) >> 7) as i16);
            for d in dst {
                for k in 0..3 {
                    d[k] = (i16::from(d[k]) + delta[k]).clamp(0, 255) as u8;
                }
                d[3] = src[3];
            }
        } else {
            for d in dst {
                blend_pixel(d, src);
            }
        }
    }
}

impl Graphics {
    // A projected RGB layer can sample pixels it has already written.
    // Keep the exact scanline and pixel order, but specialize the depth,
    // interpolation and blend equations once per triangle.
    pub(super) fn draw_projected_rgb(
        &mut self,
        tri: Triangle,
        r: &Raster,
        dx: [i64; 3],
        bias: [i64; 3],
    ) -> bool {
        let Some((base, stride, 0)) = r.target else {
            return false;
        };
        let Triangle { a, b, c, area, .. } = tri;
        // Q=1 and constant Z can be factored out only if their
        // weighted sums are exact in f32 and f64 respectively.
        if r.prim & 0x178 != 0x58
            || !r.linear
            || !r.uses_source_over()
            || r.test != 0x71001
            || r.tex >> 20 & 63 != 0
            || r.tex & (1 << 34) != 0
            || r.clamp & 15 != 10
            || tri.flat
            || a.z != b.z
            || b.z != c.z
            || area > 1 << 24
            || area * i64::from(a.z) > 1 << 53
            || ![a, b, c].iter().all(|v| {
                v.color[..3] == [128; 3] && v.color[3] <= 128 && v.stq[2] == 1f32.to_bits()
            })
        {
            return false;
        }
        let [x0, x1, y0, y1] = self.scissor;
        let (start, z) = self.state.depth.address(r.ctx, y0 as usize * stride, a.z);
        let end = start + 4 * ((y1 - y0) as usize * stride + x1 as usize + 1);
        if end > self.state.depth.data.len().min(1 << 22) {
            return false;
        }
        let depth = self.state.depth.data[start..end].as_chunks::<4>().0;
        let pixels = self.pixels.as_chunks_mut::<3>().0;
        let ram = self.state.vram.as_chunks_mut::<4>().0;
        let sizes = r.st_scale();
        let recip = super::color_reciprocal(area);
        let edges = [(b, c), (c, a), (a, b)];
        let px = x0 * 16 + 8 + self.sample_offset.0;
        for y in y0..=y1 {
            let py = y * 16 + 8 + self.sample_offset.1;
            let mut weights = edges.map(|(p, q)| super::edge(p, q, px, py));
            let span = super::covered_span(weights, dx, bias, x1 - x0 + 1);
            if span.is_empty() {
                continue;
            }
            self.dirty = true;
            for i in 0..3 {
                weights[i] += i64::from(span.start) * dx[i];
            }
            let x = (x0 + span.start) as usize;
            let at = base / 4 + y as usize * stride + x;
            let zs = (y - y0) as usize * stride + x;
            let line = y as usize * self.width + x;
            let dst = &mut pixels[line..line + span.len()];
            for (j, p) in dst.iter_mut().enumerate() {
                let [w0, w1, w2] = weights;
                for i in 0..3 {
                    weights[i] += dx[i];
                }
                if z <= u32::from_le_bytes(depth[zs + j]) {
                    continue;
                }
                let alpha = super::color_quotient(
                    w0 * i64::from(a.color[3])
                        + w1 * i64::from(b.color[3])
                        + w2 * i64::from(c.color[3]),
                    area,
                    recip,
                );
                if alpha == 0 {
                    p.copy_from_slice(&ram[at + j][..3]);
                    continue;
                }
                let uv = |k: usize| {
                    let sum = w0 as f32 * f32::from_bits(a.stq[k])
                        + w1 as f32 * f32::from_bits(b.stq[k])
                        + w2 as f32 * f32::from_bits(c.stq[k]);
                    ((sum / area as f32 * sizes[k]).floor() as i32).saturating_sub(8)
                };
                let (u, v) = (uv(0), uv(1));
                // Region-clamped RGB has the same taps as RGBA. The
                // vertex supplies alpha, so the stored alpha is ignored.
                let color = r.bilinear::<{ super::RGBA_OVER }>(ram.as_flattened(), u, v);
                Raster::blend_rgb(&mut ram[at + j], color, alpha, u64::from(alpha), p);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{GENERAL, Vertex, edge};
    use super::*;

    #[cfg(all(
        target_os = "macos",
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    #[test]
    fn overlapping_additive_sprites_match_scalar_depth_clamp_and_tail() {
        let mut gs = Graphics::new();
        gs.width = 64;
        gs.pixels.resize(64 * 48 * 3, 77);
        let st = &mut gs.state;
        st.prim = 0x56;
        st.filter[0] = 32;
        st.clamp[0] = 5;
        st.blend[0] = 0x48;
        st.depth.test[0] = 0x7000d;
        st.depth.buffer[0] = (1 << 32) | (1 << 24);
        st.tex0 = 64 | (1 << 14) | (0x13 << 20) | (6 << 26) | (6 << 30) | (1 << 34) | (96 << 37);
        st.vram = (0..(96 * 256 + 1024))
            .map(|i| (i * 31 + i / 7) as u8)
            .collect();
        st.depth.data = (0u32..64 * 48)
            .flat_map(|i| (i % 7).to_le_bytes())
            .collect();
        let mut sprite = Sprite {
            raster: Raster::new(st, Some((0, 64, 0))),
            bounds: [1, 2, 60, 42],
            rect: [16, 32, 960, 672],
            uv: [(-8, 0), (1100, 1140)],
            frame: 1 << 16,
            zbuf: st.depth.buffer[0],
            z: 0x1000004,
            color: [160, 70, 98, 60],
            fog: 255,
            linear: true,
            rendered: false,
        };
        let mut reference = gs.clone();
        for i in 0..6 {
            sprite.bounds[0] = 1 + i;
            sprite.color[3] = (1 + i * 46) as u8;
            assert!(gs.queue_blit(sprite));
            reference.draw_sprite(sprite);
        }
        assert_eq!(gs.worker_blits.len(), 6);
        gs.flush_blits();
        assert!(gs.pixels == reference.pixels);
        assert!(gs.state.vram == reference.state.vram);
        assert!(gs.state.depth.data == reference.state.depth.data);
        let mut alias = sprite;
        alias.raster.base = 0;
        assert!(!gs.queue_blit(alias));
        sprite.zbuf = 0;
        assert!(!gs.queue_blit(sprite));
    }

    #[test]
    fn projected_rgb_reads_previous_pixels_in_draw_order() {
        let mut gs = Graphics::new();
        gs.width = 128;
        gs.pixels.resize(128 * 96 * 3, 77);
        gs.scissor = [1, 126, 0, 95];
        let st = &mut gs.state;
        st.prim = 0x5b;
        st.filter[0] = 32;
        st.blend[0] = 0x44;
        st.clamp[0] = 10 | (127 << 14) | (95 << 34);
        st.tex0 = (2 << 14) | (7 << 26) | (7 << 30);
        st.depth.test[0] = 0x71001;
        st.vram = (0..128 * 96 * 4).map(|i| (i * 23 + i / 11) as u8).collect();
        st.depth.data = (0u32..128 * 96)
            .flat_map(|i| (i % 5).to_le_bytes())
            .collect();
        let r = Raster::new(st, Some((0, 128, 0)));
        let mut reference = gs.clone();
        // Doubling all STQ components preserves the projected texel
        // coordinates but forces the generic perspective path.
        for (g, q) in [(&mut gs, 1.0f32), (&mut reference, 2.0)] {
            let vertex = |x, y, alpha| Vertex {
                x,
                y,
                z: 4,
                uv: (0, 0),
                fog: 255,
                color: [128, 128, 128, alpha],
                stq: [(x as f32 - 20.) / 2048. * q, (y as f32 - 3.) / 2048. * q, q]
                    .map(f32::to_bits),
            };
            let a = vertex(0, 0, 128);
            let b = vertex(2048, 0, 0);
            let c = vertex(0, 1536, 0);
            let tri = Triangle {
                a,
                b,
                c,
                area: edge(a, b, c.x, c.y),
                last: c.color,
                flat: false,
            };
            g.rasterize_cpu::<GENERAL>(tri, &r);
        }
        assert!(gs.dirty && reference.dirty);
        assert!(gs.pixels == reference.pixels);
        assert!(gs.state.vram == reference.state.vram);
        assert!(gs.state.depth.data == reference.state.depth.data);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn overlapping_strips_run_in_order_before_local_copy() {
        for (format, mask) in [
            (0, 0),
            (1, 0xff00_00ffu32),
            (0, 0xff00_0000),
            (1, 0xff00_0000),
        ] {
            let mut gs = Graphics::new();
            gs.width = 320;
            gs.pixels.resize(320 * 100 * 3, 77);
            let st = &mut gs.state;
            st.prim = 0x116;
            st.tex0 = 1280 | (2 << 14) | (format << 20) | (7 << 26) | (7 << 30) | (1 << 34);
            st.filter[0] = 32;
            st.clamp[0] = 5;
            st.depth.test[0] = 0x30000;
            st.depth.buffer[0] = 1 << 32;
            st.vram = (0..(1280 * 256 + 128 * 128 * 4))
                .map(|x| (x * 23 + x / 7) as u8)
                .collect();
            let mut strip = Sprite {
                raster: Raster::new(st, Some((0, 320, mask))),
                rect: [0, 0, 1024, 1600],
                bounds: [0, 3, 64, 97],
                uv: [(0, 0), (1024, 2048)],
                frame: (5 << 16) | (u64::from(mask) << 32),
                zbuf: 1 << 32,
                z: 0,
                color: [128; 4],
                fog: 255,
                linear: true,
                rendered: false,
            };
            let mut serial = gs.clone();
            if mask == 0xff00_0000 {
                // Integral U, 63 columns including a three-pixel tail. The
                // second strip still uses fractional U and overlaps this one.
                strip.bounds[0] = 1;
                strip.uv = [(8, -80), (1032, 2144)];
            }
            assert!(gs.queue_blit(strip));
            serial.draw_sprite(strip);
            strip.rect = [512, 0, 1536, 1600];
            strip.bounds = [32, 3, 96, 97];
            strip.uv = [(1028, 0), (2052, 2048)];
            assert!(gs.queue_blit(strip));
            serial.draw_sprite(strip);
            assert_eq!(gs.worker_blits.len(), 2);
            for g in [&mut gs, &mut serial] {
                g.state.upload = 15 | (1200 << 32);
                g.state.extent = 64 | (1 << 32);
                g.register(0x53, 2).unwrap();
            }
            assert!(gs.worker_blits.is_empty());
            assert!(gs.pixels == serial.pixels);
            assert!(gs.state.vram == serial.state.vram);
            assert!(gs.state.depth.data == serial.state.depth.data);
            let mut masked = strip;
            masked.raster.target = Some((0, 320, 0xffffff));
            masked.frame = (5 << 16) | (0xffffff << 32);
            assert!(!gs.queue_blit(masked));
            strip.raster.base = 0;
            assert!(!gs.queue_blit(strip));
        }
    }

    #[test]
    fn banded_sprite_matches_serial_rows_at_nonzero_origin() {
        let mut gs = Graphics::new();
        gs.width = 512;
        gs.pixels.resize(512 * 300 * 3, 77);
        let st = &mut gs.state;
        st.prim = 0x156;
        st.tex0 = 2560 | (2 << 14) | (7 << 26) | (7 << 30) | (1 << 34);
        st.filter[0] = 32;
        st.clamp[0] = 5;
        st.blend[0] = 0x44;
        st.depth.test[0] = 0x3000d;
        st.depth.buffer[0] = 1 << 32;
        st.vram = (0..(2560 * 256 + 128 * 128 * 4))
            .map(|x| (x * 23 + x / 7) as u8)
            .collect();
        let sprite = Sprite {
            raster: Raster::new(st, Some((0, 512, 0))),
            rect: [0, 0, 8192, 4800],
            bounds: [7, 3, 510, 296],
            uv: [(-16, 0), (2048, 2048)],
            frame: 8 << 16,
            zbuf: 1 << 32,
            z: 30,
            color: [128, 128, 128, 81],
            fog: 0,
            linear: true,
            rendered: false,
        };
        let mut serial = gs.clone();
        assert!(gs.blend_scaled_rgb(&sprite, (0, 0)));
        // Keep the reference below the band dispatch threshold.
        for top in (3..296).step_by(8) {
            assert!(serial.blend_scaled_rgb(
                &Sprite {
                    bounds: [7, top, 510, (top + 8).min(296)],
                    ..sprite
                },
                (0, 0)
            ));
        }
        assert!(gs.pixels == serial.pixels);
        assert!(gs.state.vram == serial.state.vram);
    }

    #[test]
    fn scaled_rgb_matches_clipped_sprites_with_read_only_depth() {
        for (uv, offset, alpha) in [
            ([(0, 0), (240, 112)], (0, 0), 128),
            ([(-8, -30), (320, 190)], (-4, 4), 64),
            ([(291, 174), (-12, -3)], (4, -4), 37),
        ] {
            let mut gs = Graphics::new();
            gs.pixels.fill(53);
            gs.sample_offset = offset;
            let st = &mut gs.state;
            st.prim = 0x156;
            st.tex0 = 16 | (1 << 20) | (4 << 26) | (3 << 30);
            st.filter[0] = 32;
            st.clamp[0] = 5;
            st.blend[0] = 0x44;
            st.depth.test[0] = 0x5000d;
            st.depth.buffer[0] = (1 << 32) | (1 << 24);
            st.depth.data = (0..1024u32)
                .flat_map(|i| (i % 3 + 40).to_le_bytes())
                .collect();
            st.vram = (0..4608).map(|i| (i * 47 + i / 23) as u8).collect();
            let sprite = Sprite {
                raster: Raster::new(st, Some((0, 64, 0))),
                rect: [-23, -9, 573, 192],
                bounds: [2, 1, 35, 12],
                uv,
                frame: 1 << 16,
                zbuf: st.depth.buffer[0],
                z: 0xff000029, // Z24 compares as 41, including equal samples.
                color: [128, 128, 128, alpha],
                fog: 0,
                linear: true,
                rendered: false,
            };
            let mut reference = gs.clone();
            assert!(gs.blend_scaled_rgb(&sprite, offset));
            // Single-column clipping forces ordered per-pixel interpolation.
            for x in 2..35 {
                reference.draw_sprite(Sprite {
                    bounds: [x, 1, x + 1, 12],
                    ..sprite
                });
            }
            assert_eq!(gs.pixels, reference.pixels);
            assert_eq!(gs.state.vram, reference.state.vram);
            assert_eq!(gs.state.depth.data, reference.state.depth.data);

            let mut alias = sprite;
            alias.raster.base = 256;
            assert!(!gs.blend_scaled_rgb(&alias, offset));
            gs.state.depth.data.resize(512, 0);
            assert!(!gs.blend_scaled_rgb(&sprite, offset));
        }
    }

    #[test]
    fn scaled_rgba_matches_ordered_samples_with_alpha_and_clipped_edges() {
        for (test, alpha, uv) in [
            (0x31001, 128, [(-8, -16), (248, 128)]),
            (0x3000d, 64, [(248, 128), (-8, -16)]),
            (0x31001, 32, [(0, 0), (880, 112)]),
            (0x51001, 97, [(0, 0), (240, 112)]),
        ] {
            let mut gs = Graphics::new();
            gs.pixels.fill(53);
            let st = &mut gs.state;
            st.prim = 0x156;
            st.tex0 = 16 | (4 << 26) | (3 << 30) | (1 << 34);
            st.filter[0] = 32;
            st.clamp[0] = 5;
            st.blend[0] = 0x44;
            st.depth.test[0] = test;
            if test == 0x3000d {
                st.depth.buffer[0] = 1 << 32;
            }
            if test == 0x51001 {
                st.depth.data = (0..1024u32).flat_map(|i| (i % 3).to_le_bytes()).collect();
            }
            st.vram = (0..4608).map(|i| (i * 47 + i / 23) as u8).collect();
            for (i, texel) in st.vram[4096..]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                texel[3] = [0, 0, 1, 127, 128, 129, 254, 255][i % 8];
            }
            let sprite = Sprite {
                raster: Raster::new(st, Some((0, 64, 0))),
                rect: [0, 0, 560, 208],
                bounds: [1, 0, 34, 13],
                uv,
                frame: 1 << 16,
                zbuf: st.depth.buffer[0],
                z: 1,
                color: [128, 128, 128, alpha],
                fog: 0,
                linear: true,
                rendered: false,
            };
            let mut reference = gs.clone();
            assert!(gs.blend_scaled_rgb(&sprite, (0, 0)));
            for x in 1..34 {
                reference.draw_sprite(Sprite {
                    bounds: [x, 0, x + 1, 13],
                    ..sprite
                });
            }
            assert_eq!(gs.pixels, reference.pixels);
            assert_eq!(gs.state.vram, reference.state.vram);
            assert_eq!(gs.state.depth.data, reference.state.depth.data);
            let mut writes_z = sprite;
            writes_z.raster.test = 0x3000d;
            writes_z.zbuf = 0;
            assert!(!gs.blend_scaled_rgb(&writes_z, (0, 0)));
        }
    }

    #[test]
    fn magnified_indexed_sprites_match_ordered_palette_reads() {
        for (tiled, test, color, uv) in [
            (false, 0x3000d, [90, 128, 128, 2], [(-11, 7), (258, 146)]),
            (true, 0x3000d, [240, 32, 201, 128], [(258, 146), (-11, 7)]),
            (false, 0x5000d, [20, 173, 221, 57], [(13, 1), (217, 95)]),
        ] {
            let mut gs = Graphics::new();
            gs.pixels.fill(53);
            let st = &mut gs.state;
            st.prim = 0x56;
            st.tex0 = 16 | (2 << 14) | (0x13 << 20) | (4 << 26) | (3 << 30) | (48 << 37);
            if tiled {
                st.pitches.insert(16, 0x8000);
            }
            st.filter[0] = 32;
            st.clamp[0] = 5;
            st.blend[0] = 0x44;
            st.depth.test[0] = test;
            st.depth.buffer[0] = 1 << 32;
            st.depth.data = (0..1024u32).flat_map(|i| (i % 3).to_le_bytes()).collect();
            st.vram = (0..(48 * 256 + 1024))
                .map(|i| (i * 47 + i / 23) as u8)
                .collect();
            let sprite = Sprite {
                raster: Raster::new(st, Some((0, 64, 0))),
                rect: [-27, -8, 619, 220],
                bounds: [2, 1, 35, 12],
                uv,
                frame: 1 << 16,
                zbuf: st.depth.buffer[0],
                z: 1,
                color,
                fog: 0,
                linear: true,
                rendered: false,
            };
            let mut reference = gs.clone();
            assert!(gs.blend_scaled_rgb(&sprite, (0, 0)));
            // Single-column clipping forces the ordered scalar path.
            for x in 2..35 {
                reference.draw_sprite(Sprite {
                    bounds: [x, 1, x + 1, 12],
                    ..sprite
                });
            }
            assert!(gs.pixels == reference.pixels);
            assert!(gs.state.vram == reference.state.vram);
            assert!(gs.state.depth.data == reference.state.depth.data);

            let mut alias = sprite;
            alias.raster.tex &= !(0x3fff << 37);
            assert!(!gs.blend_scaled_rgb(&alias, (0, 0)));
            alias = sprite;
            alias.raster.base = 256;
            assert!(!gs.blend_scaled_rgb(&alias, (0, 0)));
        }
    }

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
    fn transparent_fixed_uv_refreshes_rgb_without_writing_vram() {
        let mut gs = Graphics::new();
        gs.scissor = [0, 31, 0, 7];
        gs.state.prim = 0x154;
        gs.state.blend[0] = 0x44;
        gs.state.filter[0] = 32;
        gs.state.tex0 = (0x14 << 20) | (1 << 34) | 8 | (12 << 37);
        gs.state.vram = vec![71; 4096].into();
        let vertex = |x, y| Vertex {
            x,
            y,
            uv: (x, y),
            color: [128, 96, 255, 0],
            stq: [0; 3],
            fog: 0,
            z: 3,
        };
        let (a, b, c) = (vertex(0, 0), vertex(512, 0), vertex(0, 128));
        let tri = Triangle {
            a,
            b,
            c,
            area: edge(a, b, c.x, c.y),
            last: c.color,
            flat: true,
        };
        let mut r = Raster::new(&gs.state, Some((0, 32, 0)));
        let layer = |r: &Raster| Layer::new(tri, r, [-2048, 2048, 0], (31, 7), 0);
        assert!(matches!(layer(&r), Some(Layer::Solid)));
        let mut reference = gs.clone();
        gs.rasterize_clipped::<GENERAL>(tri, &r);
        for x in [0, 16] {
            reference.scissor = [x, x + 15, 0, 7];
            reference.rasterize_clipped::<GENERAL>(tri, &r);
        }
        assert!(gs.dirty);
        assert_eq!(&gs.pixels[..3], &[71; 3]);
        assert_eq!(gs.pixels, reference.pixels);
        assert_eq!(gs.state.vram, reference.state.vram);
        assert!(gs.state.vram.iter().all(|&v| v == 71));

        // Zero alpha can write black with D=zero. Projected UVs can
        // discard Q=0 before refreshing RGB. Both need the pixel path.
        r.blend = super::super::SCALED_DIFFERENCE;
        assert!(layer(&r).is_none());
        r.blend = 0x44;
        r.prim &= !0x100;
        assert!(layer(&r).is_none());
    }

    #[test]
    fn clipped_gradients_and_stretched_textures_match_pixel_path() {
        for (prim, blend) in [
            (0x4c, 0x42),
            (0x4c, 0x44),
            (0x4c, 0x48),
            (0x15c, 0x48),
            (0x15c, 0x44),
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
