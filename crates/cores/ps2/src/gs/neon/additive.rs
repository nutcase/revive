//! Bilinear PSMT8 sprites with additive blending and read-only Z.
//! Replay each band in submission order. Texture and CLUT are immutable
//! until the next transfer, target change or incompatible draw.
use super::{INDEXED_ADD, Repeat8, blend_pixels, modulate};
use crate::gs::{Depth, Graphics, Sprite, bands};
use std::arch::aarch64::*;

pub(in crate::gs) fn eligible(gs: &Graphics, s: &Sprite) -> bool {
    let r = &s.raster;
    let Some((base, stride, 0)) = r.target else {
        return false;
    };
    let [x0, y0, x1, y1] = s.bounds.map(|v| v as usize);
    let w = 1usize << (r.tex >> 26 & 15);
    let h = 1usize << (r.tex >> 30 & 15);
    let palette = (r.tex >> 37 & 0x3fff) as usize * 256;
    let end = base + 4 * stride * y1;
    let (zstart, _) = Depth::address_in(s.zbuf, 0, 0);
    s.linear
        && r.linear
        && gs.sample_offset == (0, 0)
        && r.prim & 0x70 == 0x50
        && r.blend == 0x48
        && r.test == 0x7000d
        && s.zbuf >> 32 != 0
        && r.tex >> 20 & 63 == 0x13
        && r.layout & 0x8000 == 0
        && r.clamp & 15 == 5
        && w == r.stride
        && w * h <= 65536
        && x1 >= x0 + 4
        && y1 > y0
        && gs.width <= stride
        && end <= r.base.min(palette)
        && r.base + w * h <= gs.state.vram.len()
        && palette + 1024 <= gs.state.vram.len()
        && zstart + 4 * stride * y1 <= gs.state.depth.data.len().min(1 << 22)
}

pub(in crate::gs) fn draw(gs: &mut Graphics) {
    let first = &gs.worker_blits[0];
    let r = &first.raster;
    let (base, stride, _) = r.target.unwrap();
    let width = gs.width;
    let mut top = usize::MAX;
    let mut bottom = 0;
    let mut work = 0;
    let mut total_width = 0;
    for s in &gs.worker_blits {
        let [x0, y0, x1, y1] = s.bounds;
        work += ((x1 - x0) * (y1 - y0)) as usize;
        total_width += (x1 - x0) as usize;
        top = top.min(y0 as usize);
        bottom = bottom.max(y1 as usize);
    }
    if work < 8192
        || !gs
            .texture
            .prepare_for_draws(r, &gs.state.vram, width, bottom - 1, true)
    {
        let saved = (gs.state.depth.test, gs.state.depth.buffer);
        gs.state.depth.test[r.ctx] = r.test;
        gs.state.depth.buffer[r.ctx] = first.zbuf;
        let draws = std::mem::take(&mut gs.worker_blits);
        for &sprite in &draws {
            gs.draw_sprite(sprite);
        }
        gs.worker_blits = draws;
        (gs.state.depth.test, gs.state.depth.buffer) = saved;
        return;
    }
    let tex = &gs.texture;
    let (zstart, mask) = Depth::address_in(first.zbuf, 0, u32::MAX);
    let depth = gs.state.depth.data[zstart..].as_chunks::<4>().0;
    let last_u = ((1 << tex.shift) - 1) * 16;
    let last_v = (((tex.taps.len() >> tex.shift) - 1) * 16) as i32;
    // Clamping the fixed-point coordinate gives zero weight to wrapped
    // neighbors at either edge. Cache X across scanlines and bands.
    let mut columns = Vec::with_capacity(total_width);
    let draws: Vec<_> = gs
        .worker_blits
        .iter()
        .map(|s| {
            let start = columns.len();
            for x in s.bounds[0]..s.bounds[2] {
                columns.push(s.u_at(x, 0).clamp(0, last_u));
            }
            (s, start..columns.len(), s.z & mask)
        })
        .collect();
    let target = bands::Band {
        y: top,
        color: &mut gs.state.vram.as_chunks_mut::<4>().0
            [base / 4 + top * stride..base / 4 + bottom * stride],
        rgb: &mut gs.pixels.as_chunks_mut::<3>().0[top * width..bottom * width],
        depth: &mut [],
    };
    bands::render(target, stride, width, |band| {
        let end = band.y + band.color.len() / stride;
        for (s, range, z) in &draws {
            let [x0, y0, x1, y1] = s.bounds.map(|v| v as usize);
            for y in y0.max(band.y)..y1.min(end) {
                let dst = (y - band.y) * stride;
                let rgb = (y - band.y) * width;
                let v = s.v_at(y as i32, 0).clamp(0, last_v);
                // SAFETY: The module is only built with NEON on little-endian AArch64.
                unsafe {
                    row(
                        tex,
                        &columns[range.clone()],
                        v,
                        s.color,
                        *z,
                        &depth[y * stride + x0..y * stride + x1],
                        &mut band.color[dst + x0..dst + x1],
                        &mut band.rgb[rgb + x0..rgb + x1],
                    );
                }
            }
        }
        true
    });
}

#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
fn row(
    tex: &Repeat8,
    u: &[i32],
    v: i32,
    color: [u8; 4],
    z: u32,
    depth: &[[u8; 4]],
    dst: &mut [[u8; 4]],
    rgb: &mut [[u8; 3]],
) {
    let tint = vreinterpretq_u8_u32(vdupq_n_u32(u32::from_le_bytes(color)));
    let mut i = 0;
    while i + 4 <= u.len() {
        let zs = &depth[i..i + 4];
        // SAFETY: Four initialized little-endian depth values occupy 16 bytes.
        let pass = vcgtq_u32(vdupq_n_u32(z), unsafe { vld1q_u32(zs.as_ptr().cast()) });
        if vmaxvq_u32(pass) != 0 {
            let sample = tex.sample(u[i..i + 4].try_into().unwrap(), [v; 4]);
            // SAFETY: Four RGBA samples occupy 16 bytes.
            let src = modulate(unsafe { vld1q_u8(sample.as_ptr().cast()) }, tint);
            blend_pixels::<INDEXED_ADD>(
                dst[i..i + 4].as_flattened_mut().try_into().unwrap(),
                rgb[i..i + 4].as_flattened_mut().try_into().unwrap(),
                src,
                pass,
                0,
            );
        }
        i += 4;
    }
    for j in i..u.len() {
        if z <= u32::from_le_bytes(depth[j]) {
            continue;
        }
        let x = u[j];
        let taps = tex.taps[((v as usize >> 4) << tex.shift) + (x as usize >> 4)];
        let mut src = crate::gs::Raster::mix4(x, v, taps);
        for (c, t) in src.iter_mut().zip(color) {
            *c = ((u16::from(*c) * u16::from(t)) >> 7).min(255) as u8;
        }
        if src[3] != 0 {
            for k in 0..3 {
                dst[j][k] = (u16::from(dst[j][k]) + ((u16::from(src[k]) * u16::from(src[3])) >> 7))
                    .min(255) as u8;
            }
            dst[j][3] = src[3];
        }
        rgb[j].copy_from_slice(&dst[j][..3]);
    }
}
