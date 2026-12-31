//! Untextured GS lines. The native decoder assembles vertices once, but
//! coverage and depth tests belong to each display sample independently.
use super::{Graphics, Op, Raster, Vertex};

#[derive(Clone, Copy)]
pub(super) struct Line {
    a: Vertex,
    b: Vertex,
    raster: Raster,
    zbuf: u64,
    clip: [i32; 4],
}

impl Graphics {
    pub(super) fn line(&mut self, a: Vertex, b: Vertex) {
        if a.x == b.x && a.y == b.y {
            return;
        }
        let [left, right, top, bottom] = self.scissor;
        // The scissor can extend past VRAM even when the line fits.
        // Bound all sample planes (offsets up to 4/16 pixel). On the
        // minor axis AA1 also reaches ceil((position - 8) / 16).
        let vertical = (b.y - a.y).abs() >= (b.x - a.x).abs();
        let sample = if self.samples.is_some() { 4 } else { 0 };
        let aa = if self.state.prim & 0x80 != 0 { 7 } else { 0 };
        // The major axis includes the start pixel and excludes the end.
        let upper = |from: i32, to: i32, major: bool| {
            if major {
                ((from.max(to) + sample) >> 4) - i32::from(to > from)
            } else {
                (from.max(to) + sample + aa) >> 4
            }
        };
        let xmax = upper(a.x, b.x, !vertical);
        let ymax = upper(a.y, b.y, vertical);
        let right = right.min(self.width as i32 - 1).min(xmax);
        let bottom = bottom
            .min((self.pixels.len() / 3 / self.width) as i32 - 1)
            .min(ymax);
        if left > right || top > bottom {
            return;
        }
        self.flush_metal();
        let target = self.target_for_bounds(right as usize + 1, bottom as usize + 1);
        let raster = Raster::new(&self.state, target);
        let line = Line {
            a,
            b,
            raster,
            zbuf: self.state.depth.buffer[raster.ctx],
            clip: [left, right, top, bottom],
        };
        if self.samples.is_some() {
            self.record(Op::Line(Box::new(line)));
        }
        self.draw_line(&line);
    }

    pub(super) fn draw_line(&mut self, line: &Line) {
        let Line {
            a,
            b,
            mut raster,
            zbuf,
            clip: [left, right, top, bottom],
        } = *line;
        let vertical = (b.y - a.y).abs() >= (b.x - a.x).abs();
        let (ox, oy) = self.sample_offset;
        // Walk the major axis from the first vertex, excluding the end.
        // Clip the iteration range without changing interpolation endpoints.
        let axes = |x, y| if vertical { (y, x) } else { (x, y) };
        let (start, p) = axes(a.x, a.y);
        let (end, q) = axes(b.x, b.y);
        let (lo, min) = axes(left, top);
        let (hi, max) = axes(right, bottom);
        let (major, minor) = axes(ox, oy);
        let step = (end - start).signum();
        let length = i64::from((end - start).abs());
        let first = (start - major) >> 4;
        let last = (end - major) >> 4;
        let (mut i, stop) = if step > 0 {
            (first.max(lo), last.min(hi + 1))
        } else {
            (first.min(hi), last.max(lo - 1))
        };
        let aa = raster.prim & 0x80 != 0;
        let blend = raster.prim & 0x40 != 0;
        let ctx = raster.ctx;
        let depth = &mut self.state.depth;
        let saved = (depth.test[ctx], depth.buffer[ctx]);
        depth.test[ctx] = raster.test;
        depth.buffer[ctx] = zbuf;
        if aa {
            // AA1 line samples participate in Z testing but never write Z.
            depth.buffer[ctx] |= 1 << 32;
            raster.prim |= 0x40;
        }
        let pixels = self.pixels.as_chunks_mut::<3>().0;
        while (stop - i) * step > 0 {
            let t = i64::from((i * 16 + 8 + major - start) * step).clamp(0, length);
            let mix = |x: u32, y: u32| (i64::from(x) * (length - t) + i64::from(y) * t) / length;
            let byte = |x: u8, y: u8| mix(x.into(), y.into()) as u8;
            let z = mix(a.z, b.z) as u32;
            let fog = byte(a.fog, b.fog);
            let tint = if raster.prim & 8 != 0 {
                std::array::from_fn(|k| byte(a.color[k], b.color[k]))
            } else {
                b.color
            };
            // Retain subpixel precision even for negative slopes. AA1
            // splits coverage between the two adjacent sample centers.
            let pos = i64::from(p - minor) * length + i64::from(q - p) * t;
            let pitch = 16 * length;
            let center = pos - 8 * length;
            let row = if aa {
                center.div_euclid(pitch)
            } else {
                pos.div_euclid(pitch)
            } as i32;
            let fraction = center.rem_euclid(pitch);
            for j in 0..=i32::from(aa) {
                let other = row + j;
                if !(min..=max).contains(&other) {
                    continue;
                }
                let mut color = tint;
                if aa {
                    let weight = if j == 0 { pitch - fraction } else { fraction };
                    if weight == 0 {
                        continue;
                    }
                    // With ABE set the GS substitutes coverage only for
                    // opaque (0x80) alpha. Otherwise retain the vertex alpha.
                    if !blend || tint[3] == 128 {
                        color[3] = (weight * 128 / pitch).min(127) as u8;
                    }
                }
                let (x, y) = axes(i, other);
                let pixel = &mut pixels[y as usize * self.width + x as usize];
                self.state.draw::<false>(
                    &raster,
                    (x as usize, y as usize, z, fog),
                    pixel,
                    color,
                    0,
                    0,
                );
                self.dirty = true;
            }
            i += step;
        }
        (self.state.depth.test[ctx], self.state.depth.buffer[ctx]) = saved;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RenderScale;
    use crate::gs::{Display2x, WIDTH};

    fn xyz(x: u64, y: u64, z: u64) -> u64 {
        (z << 32) | ((y * 16 + 8) << 16) | (x * 16 + 8)
    }

    #[test]
    fn short_line_on_last_vram_page_keeps_color_and_depth() {
        let mut gs = Graphics::new();
        gs.register(0x4c, (1 << 16) | 511).unwrap();
        gs.register(0x47, 0x70000).unwrap();
        gs.register(0, 1).unwrap();
        for (z, color) in [(10, 0x80000080), (9, 0x80008000)] {
            gs.register(1, color).unwrap();
            gs.register(5, xyz(60, 31, z)).unwrap();
            gs.register(5, xyz(64, 31, z)).unwrap();
        }
        assert_eq!(gs.state.vram.len(), 1 << 22);
        assert_eq!(
            &gs.state.vram[(1 << 22) - 16..],
            &[128, 0, 0, 128].repeat(4)
        );
        assert_eq!(&gs.pixels[(31 * WIDTH + 60) * 3..][..3], &[128, 0, 0]);
    }

    #[test]
    fn descending_diagonal_keeps_its_gradient_across_the_scissor() {
        let mut gs = Graphics::new();
        gs.register(0x40, 1 | (3 << 16) | (4 << 48)).unwrap();
        gs.register(0, 9).unwrap();
        gs.register(1, 0x80000080).unwrap();
        gs.register(5, xyz(4, 0, u32::MAX.into())).unwrap();
        gs.register(1, 0x80800000).unwrap();
        gs.register(5, xyz(0, 4, 0)).unwrap();
        let pixels = gs.pixels.as_chunks::<3>().0;
        assert_eq!(pixels[4], [0; 3]);
        assert_eq!(pixels[WIDTH + 3], [96, 0, 32]);
        assert_eq!(pixels[2 * WIDTH + 2], [64, 0, 64]);
        assert_eq!(pixels[3 * WIDTH + 1], [32, 0, 96]);
        assert_eq!(pixels[4 * WIDTH], [0; 3]);
    }

    #[test]
    fn strip_skips_adc_and_blends_the_shared_endpoint_once() {
        let mut gs = Graphics::new();
        gs.register(0, 0x42).unwrap();
        gs.register(0x42, 0x48).unwrap();
        gs.register(1, 0x80000040).unwrap();
        gs.register(5, xyz(0, 4, 0)).unwrap();
        gs.register(13, xyz(4, 4, 0)).unwrap();
        gs.register(5, xyz(4, 1, 0)).unwrap();
        gs.register(5, xyz(1, 1, 0)).unwrap();
        for (index, pixel) in gs.pixels.as_chunks::<3>().0.iter().enumerate() {
            let (x, y) = (index % WIDTH, index / WIDTH);
            let lit = (x == 4 && (2..=4).contains(&y)) || (y == 1 && (2..=4).contains(&x));
            assert_eq!(*pixel, if lit { [64, 0, 0] } else { [0; 3] }, "({x},{y})");
        }
        gs.register(0, 1).unwrap();
        gs.register(5, xyz(0, 0, 0)).unwrap();
        gs.register(13, xyz(6, 0, 0)).unwrap();
        assert!(gs.strip.is_empty());
        assert!(gs.pixels[..WIDTH * 3].iter().all(|&x| x == 0));
    }

    #[test]
    fn clipped_aa_lines_test_depth_without_overwriting_it() {
        let mut gs = Graphics::new();
        gs.register(0x4c, 5 << 16).unwrap();
        gs.register(0x47, 0x70000).unwrap();
        gs.register(0x42, 0x44).unwrap();
        gs.register(0x40, 1 | (3 << 16) | (2 << 48)).unwrap();
        gs.register(0, 1).unwrap();
        gs.register(1, 0x80000080).unwrap();
        gs.register(5, xyz(2, 0, 10)).unwrap();
        gs.register(5, xyz(2, 3, 10)).unwrap();
        let depth = gs.state.depth.data.clone();
        gs.register(0, 0xc9).unwrap();
        gs.register(1, 0x40008000).unwrap();
        // ABE keeps non-opaque vertex alpha. Z=10 fails at the crossing.
        gs.register(5, xyz(0, 1, 0)).unwrap();
        gs.register(5, xyz(4, 1, 20)).unwrap();
        assert_eq!(gs.state.depth.data, depth);
        assert_eq!(gs.state.depth.buffer[0], 0);
        let row = &gs.pixels.as_chunks::<3>().0[WIDTH..WIDTH + 5];
        assert_eq!(row, &[[0; 3], [0, 64, 0], [128, 0, 0], [0, 64, 0], [0; 3]]);
        assert_eq!(
            &gs.state.vram[4 * (WIDTH + 3)..4 * (WIDTH + 4)],
            &[0, 64, 0, 64]
        );
    }

    #[test]
    fn aa_lines_replay_in_each_display_plane() {
        for scale in [RenderScale::Horizontal2x, RenderScale::Double] {
            let mut gs = Graphics::new();
            let mut display = Display2x::start(&mut gs, scale).unwrap();
            // PACKED XYZ2, followed by a change of PRIM before presentation.
            for word in [
                (14u128 << 64) | (1 << 60) | 2,
                (1 << 64) | 0x80000080,
                (0x42 << 64) | 0x44,
                (5 << 64) | (1 << 60) | (0xc9 << 47) | (1 << 46) | 2,
                (16 << 32) | 8,
                (16 << 32) | 72,
                (14 << 64) | (1 << 60) | 1,
                6,
            ] {
                gs.push(word).unwrap();
            }
            display.field(&mut gs, true).unwrap();
            display.collect(&mut gs).unwrap();
            let intensity = |y: usize| display.rgb[(y * display.width + 2) * 3];
            if scale == RenderScale::Double {
                assert_eq!(
                    [intensity(0), intensity(1), intensity(2), intensity(3)],
                    [32, 96, 96, 32]
                );
            } else {
                assert_eq!([intensity(0), intensity(1)], [64, 64]);
            }
        }
    }
}
