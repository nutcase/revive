//! One pixel owner per ordered tile list, independent of texture/test changes.
use super::{
    Deferred, GPU, Graphics, Raster, Renderer, Triangle, enabled, revive_gs_collect,
    revive_gs_submit,
};
use crate::gs::FGE;
use std::{ffi::c_void, ptr::NonNull};

unsafe extern "C" {
    fn revive_gs_geometry(
        renderer: *mut c_void,
        vertices: *const u32,
        vertex_bytes: usize,
        tiles: *const u32,
        tile_bytes: usize,
    ) -> *mut c_void;
    fn revive_gs_free(buffer: *mut c_void);
}

// SAFETY: after creation no CPU or GPU writer exists. Each submitting
// command buffer retains the immutable MTLBuffer until it retires.
struct Geometry(NonNull<c_void>);
unsafe impl Send for Geometry {}
unsafe impl Sync for Geometry {}
impl Drop for Geometry {
    fn drop(&mut self) {
        // SAFETY: releases the single reference owned by the shared plan.
        unsafe { revive_gs_free(self.0.as_ptr()) }
    }
}

pub(in crate::gs) fn queue<const MODE: u8>(gs: &mut Graphics, r: &Raster, t: Triangle) -> bool {
    if !enabled() || (gs.worker_draws.is_empty() && !GPU.with(Option::is_some)) {
        return false;
    }
    // Submit a full list while the worker decodes the next one.
    if gs.worker_draws.len() == 4096 {
        drain(gs);
    }
    gs.worker_draws.push(Deferred {
        mode: MODE,
        draw: Graphics::rasterize_cpu::<MODE>,
        tri: t,
        raster: *r,
        scissor: gs.scissor,
        zbuf: gs.state.depth.buffer[r.ctx],
    });
    true
}

pub(in crate::gs) fn drain(gs: &mut Graphics) {
    let mut list = std::mem::take(&mut gs.worker_draws);
    execute(gs, &list);
    list.clear();
    gs.worker_draws = list;
}

pub(in crate::gs) fn wait(gs: &mut Graphics) {
    if !gs.metal_pending {
        return;
    }
    // SAFETY: a stream is always retired by the submitting worker, including
    // before a GS handoff, a CPU fallback or access to a shared surface.
    let result =
        GPU.with(|gpu| unsafe { revive_gs_collect(gpu.as_ref().unwrap().handle.as_ptr()) });
    Renderer::busy(gs, false);
    gs.metal_pending = false;
    gs.dirty |= result > 0;
    gs.metal_fault |= result < 0;
}

pub(super) fn execute(gs: &mut Graphics, list: &[Deferred]) {
    Plan::new(gs, list).execute(gs, list);
}

// CPU gaps and GPU passes preserve GIF order. All sample locations use
// the same conservative tile coverage, including the native center.
pub(in crate::gs) struct Plan(Vec<(std::ops::Range<usize>, Prepared)>);

impl Plan {
    pub(in crate::gs) fn new(gs: &Graphics, list: &[Deferred]) -> Self {
        let mut passes = Vec::new();
        if enabled() && gs.metal_worker {
            let mut start = 0;
            while list.len() - start >= 16 {
                let mut n = 0;
                if let Some(mut pass) = Pass::new(&list[start]) {
                    for d in &list[start..] {
                        if !pass.push(gs, d) {
                            break;
                        }
                        n += 1;
                    }
                    if n >= 16
                        && let Some(prepared) = pass.prepare(gs)
                    {
                        passes.push((start..start + n, prepared));
                    }
                }
                start += n.max(1);
            }
        }
        Self(passes)
    }

    pub(in crate::gs) fn execute(&self, gs: &mut Graphics, list: &[Deferred]) {
        let mut start = 0;
        for (range, pass) in &self.0 {
            if start < range.start {
                wait(gs);
                if gs.metal_fault {
                    return;
                }
                gs.draw_cpu_list(&list[start..range.start]);
            }
            start = if pass.submit(gs) {
                range.end
            } else {
                range.start
            };
        }
        if start < list.len() {
            wait(gs);
            if !gs.metal_fault {
                gs.draw_cpu_list(&list[start..]);
            }
        }
    }
}

struct Prepared {
    shared: Option<Geometry>,
    params: [u32; 22],
    commands: Vec<[u32; 40]>,
    tiles: Vec<u32>,
    indexed: usize,
    depth_end: usize,
}

struct Pass {
    base: usize,
    stride: usize,
    zbase: usize,
    width: usize,
    height: usize,
    commands: Vec<[u32; 40]>,
    bounds: Vec<[usize; 4]>,
    entries: usize,
    indexed: usize,
    write_end: usize,
    texture_start: usize,
}
impl Pass {
    fn new(d: &Deferred) -> Option<Self> {
        let (base, stride, _) = d.raster.target?;
        let zbase = (d.zbuf as usize & 511) * 2048;
        Some(Self {
            base,
            stride,
            zbase,
            width: 0,
            height: 0,
            commands: vec![],
            bounds: vec![],
            entries: 0,
            indexed: 0,
            write_end: base,
            texture_start: 4194304,
        })
    }

    fn push(&mut self, gs: &Graphics, d: &Deferred) -> bool {
        let r = &d.raster;
        let Some((base, stride, mask)) = r.target else {
            return false;
        };
        if base != self.base
            || stride != self.stride
            || (d.zbuf as usize & 511) * 2048 != self.zbase
        {
            return false;
        }
        let t = d.tri;
        let [l, h, top, bottom] = d.scissor;
        let vs = [t.a, t.b, t.c];
        let x0 = l.max(t.a.x.min(t.b.x).min(t.c.x) >> 4);
        let y0 = top.max(t.a.y.min(t.b.y).min(t.c.y) >> 4);
        let x1 = h
            .min(t.a.x.max(t.b.x).max(t.c.x) >> 4)
            .min(gs.width as i32 - 1);
        let y1 = bottom
            .min(t.a.y.max(t.b.y).max(t.c.y) >> 4)
            .min((gs.pixels.len() / 3 / gs.width) as i32 - 1);
        if x0 > x1 || y0 > y1 {
            return true;
        }
        let (w, height) = (x1 as usize + 1, y1 as usize + 1);
        if w > stride || w > 2048 || height > 2048 || t.area > i32::MAX as i64 {
            return false;
        }
        // The CPU and GPU may interleave different textures, but no lane
        // can sample a word another lane in this pass might overwrite.

        let end = (height - 1) * stride + w;
        let limit = self.write_end.max(base + 4 * end);
        if limit > self.texture_start {
            return false;
        }
        if base + 4 * end > gs.state.vram.len()
            || (self.zbase + end) * 4 > gs.state.depth.data.len()
        {
            return false;
        }
        let textured = r.prim & 16 != 0;
        let format = (r.tex >> 20 & 63) as u32;
        let pal = (r.tex >> 37 & 16383) as usize * 256;
        if textured {
            if r.layout & 0x8000 != 0 && matches!(format, 19 | 20) && !r.stride.is_multiple_of(128)
            {
                return false;
            }
            if r.base >= base {
                self.texture_start = self.texture_start.min(r.base);
            }
            if format > 1 && pal >= base {
                self.texture_start = self.texture_start.min(pal);
            }
            let overlaps = |start: usize, len: usize| start < limit && base < start + len;
            if format > 1 && overlaps(pal, 1024) {
                return false;
            }
            if r.base < limit {
                let [x, y] = [0, 1].map(|i| r.coord(i32::MAX, i));
                let size = if r.layout & 0x8000 != 0 && matches!(format, 19 | 20) {
                    let pages_per_row = r.stride / 128;
                    let rows =
                        (y >> if format == 20 { 7 } else { 6 }) + (x >> 7) / pages_per_row + 1;
                    rows * pages_per_row * 8192
                } else {
                    let n = y * r.stride + x + 1;
                    match format {
                        19 => n,
                        20 => n.div_ceil(2),
                        _ => 4 * n,
                    }
                };
                if overlaps(r.base, size) {
                    return false;
                }
            }
        }
        let mut cmd = [0u32; 40];
        let scale = r.st_scale();
        for (v, a) in vs.into_iter().zip(cmd.chunks_exact_mut(7)) {
            let [s, tq, q] = v.stq.map(f32::from_bits);
            if textured
                && r.prim & 256 == 0
                && (!(1e-12..1e12).contains(&q)
                    || !((s / q * scale[0]).abs() < 1e9 && (tq / q * scale[1]).abs() < 1e9))
            {
                return false;
            }
            if v.z > 1 << 20
                && !(v.z == t.a.z && t.a.z == t.b.z && t.b.z == t.c.z && t.area <= 1 << 21)
            {
                return false;
            }
            if (v.x - (x0 * 16 + 8)).abs() > 32760
                || (v.y - (y0 * 16 + 8)).abs() > 32760
                || (v.x - (x1 * 16 + 8)).abs() > 32760
                || (v.y - (y1 * 16 + 8)).abs() > 32760
                || vs
                    .iter()
                    .any(|u| (v.x - u.x).abs() > 32767 || (v.y - u.y).abs() > 32767)
            {
                return false;
            }
            a.copy_from_slice(&[
                v.x as u32,
                v.y as u32,
                v.z,
                v.stq[0],
                v.stq[1],
                v.stq[2],
                u32::from_le_bytes(if t.flat { t.last } else { v.color }),
            ]);
            if r.prim & 256 != 0 {
                a[3] = v.uv.0 as u32;
                a[4] = v.uv.1 as u32;
            }
        }
        let zmask = match d.zbuf >> 24 & 15 {
            1 => 0xffffff,
            2 | 10 => 65535,
            _ => u32::MAX,
        };
        // Bits 0..8 mirror PRIM. The remaining bits describe the filtering,
        // palette, layout, depth mask and texture alpha latched at this draw.
        let flags = r.prim as u32 & 0x1ff
            | (r.linear as u32) << 9
            | (r.swap_palette as u32) << 10
            | ((r.layout & 0x8000 != 0) as u32) << 11
            | (crate::gs::Depth::write_masked(r.test, d.zbuf) as u32) << 12
            | ((r.tex >> 34 & 1) as u32) << 13;
        let fog = if r.prim & FGE != 0 {
            u32::from_le_bytes([t.a.fog, t.b.fog, t.c.fog, 0])
        } else {
            0
        };
        cmd[21..].copy_from_slice(&[
            t.area as u32,
            flags,
            r.test,
            r.blend as u32,
            mask,
            zmask,
            r.base as u32,
            pal as u32,
            r.stride as u32,
            format | ((r.tex >> 56 & 15) as u32) << 8,
            r.clamp as u32,
            (r.clamp >> 32) as u32,
            scale[0] as u32,
            scale[1] as u32,
            x0 as u32 | (y0 as u32) << 16,
            x1 as u32 | (y1 as u32) << 16,
            fog,
            u32::from_le_bytes([r.fog_color[0], r.fog_color[1], r.fog_color[2], 0]),
            0,
        ]);
        let bounds = [
            x0 as usize / 8,
            y0 as usize / 8,
            w.div_ceil(8),
            height.div_ceil(8),
        ];
        let count = (bounds[2] - bounds[0]) * (bounds[3] - bounds[1]);
        if self.entries + count > 524288 {
            return false;
        }
        self.write_end = limit;
        self.entries += count;
        self.bounds.push(bounds);
        self.commands.push(cmd);
        self.indexed += usize::from(textured && format > 1);
        self.width = self.width.max(w);
        self.height = self.height.max(height);
        true
    }
    fn prepare(self, gs: &Graphics) -> Option<Prepared> {
        // Skip dispatch for small strips or sparse batches. Entries count
        // triangle/tile intersections, including partial edge tiles.
        if self.commands.len() < 16 || self.entries < 3072 {
            return None;
        }
        let cols = self.width.div_ceil(8);
        let size = cols * self.height.div_ceil(8);
        let mut tiles = vec![0u32; size + 1 + self.entries];
        // Prefix offsets followed by command indices, in GIF order. Each
        // tile has its own variable-length list, without a 64-draw limit.
        let visit = |f: &mut dyn FnMut(usize, usize)| {
            for (k, &[l, t, r, b]) in self.bounds.iter().enumerate() {
                if (r - l) * (b - t) < 16 {
                    for y in t..b {
                        for x in l..r {
                            f(y * cols + x, k);
                        }
                    }
                    continue;
                }
                // The maximum of each linear edge function on an 8x8 tile
                // is at a corner. Include the full subpixel extent for all
                // sample offsets. Reject only strictly exterior tiles.
                let cmd = &self.commands[k];
                let [v0, v1, v2] =
                    [0, 7, 14].map(|i| (cmd[i] as i32 as i64, cmd[i + 1] as i32 as i64));
                let edges = [(v0, v1), (v1, v2), (v2, v0)].map(|((ax, ay), (bx, by))| {
                    let dx = bx - ax;
                    let dy = by - ay;
                    let x = l as i64 * 128 + if dy < 0 { 127 } else { 0 };
                    let y = t as i64 * 128 + if dx > 0 { 127 } else { 0 };
                    (dx * (y - ay) - dy * (x - ax), -dy * 128, dx * 128)
                });
                let mut row = edges.map(|e| e.0);
                for y in t..b {
                    let mut v = row;
                    for x in l..r {
                        if (v[0] | v[1] | v[2]) >= 0 {
                            f(y * cols + x, k);
                        }
                        for j in 0..3 {
                            v[j] += edges[j].1;
                        }
                    }
                    for j in 0..3 {
                        row[j] += edges[j].2;
                    }
                }
            }
        };
        visit(&mut |i, _| tiles[i + 1] += 1);
        tiles[0] = size as u32 + 1;
        for i in 1..=size {
            tiles[i] += tiles[i - 1];
        }
        tiles.truncate(tiles[size] as usize);
        let mut at = tiles[..size].to_vec();
        visit(&mut |i, k| {
            tiles[at[i] as usize] = k as u32;
            at[i] += 1;
        });
        let mut params = [0u32; 22];
        params[..11].copy_from_slice(&[
            self.width as u32,
            self.height as u32,
            0,
            0,
            self.commands.len() as u32,
            tiles.len() as u32,
            self.stride as u32,
            (self.base / 4) as u32,
            self.zbase as u32,
            gs.width as u32,
            gs.state.vram.len() as u32,
        ]);

        let shared = if gs.sample_offset != (0, 0) {
            GPU.with(|gpu| {
                let gpu = gpu.as_ref()?;
                // SAFETY: both input arrays live through the synchronous copy.
                NonNull::new(unsafe {
                    revive_gs_geometry(
                        gpu.handle.as_ptr(),
                        self.commands.as_ptr().cast(),
                        std::mem::size_of_val(self.commands.as_slice()),
                        tiles.as_ptr(),
                        std::mem::size_of_val(tiles.as_slice()),
                    )
                })
                .map(Geometry)
            })
        } else {
            None
        };
        Some(Prepared {
            shared,
            params,
            commands: self.commands,
            tiles,
            indexed: self.indexed,
            depth_end: self.zbase * 4 + self.write_end - self.base,
        })
    }
}

impl Prepared {
    fn submit(&self, gs: &mut Graphics) -> bool {
        if self.depth_end > gs.state.depth.data.len()
            || self.params[10] as usize != gs.state.vram.len()
        {
            return false;
        }
        let mut params = self.params;
        params[2] = (8 + gs.sample_offset.0) as u32;
        params[3] = (8 + gs.sample_offset.1) as u32;
        // A pending stream owns the surfaces until wait(). Append only
        // immutable passes on the same worker. Never reborrow busy Storage.
        if gs.metal_pending
            && let Some(geometry) = &self.shared
        {
            let queued = GPU.with(|gpu| {
                let Some(gpu) = gpu else { return false };
                let sprite = [0u32; 12];
                // SAFETY: the queue retains the original surfaces. The
                // bridge rejects a full queue or non-shareable predecessor
                // before encoding anything. The new geometry is retained.
                let ok = unsafe {
                    revive_gs_submit(
                        gpu.handle.as_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        sprite.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        params.as_ptr(),
                        true,
                        geometry.0.as_ptr(),
                    )
                };
                if ok {
                    self.count(gpu);
                }
                ok
            });
            if queued {
                return true;
            }
        }
        let tiles = &self.tiles;
        wait(gs);
        if gs.metal_fault {
            return false;
        }
        GPU.with(|gpu| {
            let Some(gpu) = gpu else { return false };
            let handle = gpu.handle.as_ptr();
            let sprite = [0u32; 12];
            // SAFETY: the encoder retains the shared geometry or copies
            // the 40-word records and tile indices before returning. No
            // surface slice is live between dispatch and collection.
            unsafe {
                let Some(ram) = gs.state.vram.promote(handle, 4194304) else {
                    return false;
                };
                let Some(z) = gs.state.depth.data.promote(handle, 4194304) else {
                    return false;
                };
                let Some(rgb) = gs.pixels.promote(handle, gs.pixels.len()) else {
                    return false;
                };
                if !revive_gs_submit(
                    handle,
                    ram.as_ptr(),
                    z.as_ptr(),
                    rgb.as_ptr(),
                    sprite.as_ptr(),
                    tiles.as_ptr(),
                    self.commands.as_ptr().cast(),
                    params.as_ptr(),
                    true,
                    self.shared
                        .as_ref()
                        .map_or(std::ptr::null_mut(), |g| g.0.as_ptr()),
                ) {
                    return false;
                }
                Renderer::busy(gs, true);
                gs.metal_pending = true;
            }
            self.count(gpu);
            true
        })
    }
    fn count(&self, gpu: &Renderer) {
        gpu.rendered.set(gpu.rendered.get() + 1);
        gpu.triangles.set(gpu.triangles.get() + self.commands.len());
        gpu.indexed.set(gpu.indexed.get() + self.indexed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gs::{GENERAL, Vertex, edge};

    fn scene() -> Graphics {
        let mut g = Graphics::new();
        g.scissor = [0, 127, 0, 127];
        g.state.vram = (0..196608)
            .map(|i| ((i * 37 + i / 256) % 256) as u8)
            .collect();
        g.state.depth.data.resize(65536, 0);
        g
    }

    fn draw(gs: &mut Graphics, i: u32) -> Deferred {
        let fmt = [0, 1, 0x13, 0x14, 0x1b, 0x24, 0x2c, 0x13][i as usize % 8];
        let state = &mut gs.state;
        state.prim = 0x1c
            | if i % 3 != 0 { 64 } else { 0 }
            | if i % 5 == 0 { 256 } else { 0 }
            | if i % 7 == 0 { 32 } else { 0 };
        state.tex0 =
            256 | (2 << 14) | (fmt << 20) | (7 << 26) | (6 << 30) | (1 << 34) | (640 << 37);
        state.pitches.insert(
            256,
            if i % 8 == 7 || i % 16 == 3 {
                0x8000
            } else {
                128
            },
        );
        state.filter[0] = if i % 3 == 1 { 0 } else { 32 };
        state.clamp[0] = [
            0,
            5,
            10 | (2 << 4) | (80 << 14) | (5 << 24) | (47 << 34),
            15 | (63 << 4) | (32 << 14) | (31 << 24),
        ][i as usize / 2 % 4];
        state.blend[0] = [0x44, 0x48, 0x42, 0x81][i as usize / 3 % 4];
        state.depth.test[0] = ((3 + (i % 3) * 2) << 16) | ((i % 8) * 2 + 1) | (43 << 4);
        state.fog_color = [17, 55, 91];
        let r = Raster::new(
            state,
            Some((0, 128, if i % 4 == 0 { 0xff00000f } else { 0 })),
        );
        let vertex = |x, y, z, u: i32, v: i32, fog| Vertex {
            x,
            y,
            z,
            uv: (u, v),
            fog,
            stq: [u as f32 / 2048., v as f32 / 1024., 1.0].map(f32::to_bits),
            color: [125, 99, fog, 128],
        };
        let a = vertex(0, 0, 100 + i, 1, 2, 83);
        let b = vertex(2032, 16, 202 + i, 2047, 1, 182);
        let c = vertex(0, 2032, 153 + i, 17, 1023, 240);
        let tri = Triangle {
            a,
            b,
            c,
            area: edge(a, b, c.x, c.y),
            flat: false,
            last: c.color,
        };
        Deferred {
            mode: GENERAL,
            draw: Graphics::rasterize_cpu::<GENERAL>,
            tri,
            raster: r,
            scissor: [0, 127, 0, 127 - (i % 9) as i32],
            zbuf: if i % 4 == 1 { 1 << 32 } else { 0 },
        }
    }

    #[test]
    fn ordered_mixed_state_tiles_match_cpu() {
        if !GPU.with(Option::is_some) {
            assert_ne!(std::env::var("REVIVE_PS2_METAL").as_deref(), Ok("1"));
            return;
        }
        let mut gs = scene();
        let mut cpu = gs.clone();
        for offset in [(0, 0), (-4, 4)] {
            gs.sample_offset = offset;
            cpu.sample_offset = offset;
            for start in [0, 16, 32, 48] {
                let mut pass = Pass::new(&draw(&mut gs, start)).unwrap();
                for i in start..start + 16 {
                    let d = draw(&mut gs, i);
                    assert!(pass.push(&gs, &d));
                    cpu.state.depth.test[0] = d.raster.test;
                    cpu.state.depth.buffer[0] = d.zbuf;
                    cpu.scissor = d.scissor;
                    (d.draw)(&mut cpu, d.tri, &d.raster);
                }
                assert!(pass.prepare(&gs).unwrap().submit(&mut gs));
                assert!(gs.metal_pending);
                gs.sync_native().unwrap();
                assert!(!gs.metal_pending);
                for (kind, a, b) in [
                    ("VRAM", &gs.state.vram, &cpu.state.vram),
                    ("depth", &gs.state.depth.data, &cpu.state.depth.data),
                    ("RGB", &gs.pixels, &cpu.pixels),
                ] {
                    assert_eq!(a.len(), b.len());
                    if let Some(at) = a.iter().zip(b.iter()).position(|(x, y)| x != y) {
                        panic!("{kind} at {at} after {start}: {} != {}", a[at], b[at]);
                    }
                }
                assert_eq!(gs.dirty, cpu.dirty);
            }
        }
    }

    #[test]
    fn one_geometry_buffer_serves_all_sample_offsets() {
        if !GPU.with(Option::is_some) {
            return;
        }
        let mut src = scene();
        src.sample_offset = (-4, -4);
        let list: Vec<_> = (0..16).map(|i| draw(&mut src, i)).collect();
        let mut pass = Pass::new(&list[0]).unwrap();
        for d in &list {
            assert!(pass.push(&src, d));
        }
        let prepared = pass.prepare(&src).unwrap();
        assert!(prepared.shared.is_some());
        // The bottom-right tile is outside every triangle, even for
        // samples nearest the top-left corner of the tile.
        assert_eq!(prepared.tiles[255], prepared.tiles[256]);
        for offset in [(-4, -4), (4, -4), (-4, 4), (4, 4)] {
            let mut gpu = src.clone();
            gpu.sample_offset = offset;
            let mut cpu = gpu.clone();
            // Cross the queue limit without an explicit CPU readback.
            for _ in 0..10 {
                cpu.draw_cpu_list(&list);
                assert!(prepared.submit(&mut gpu));
                assert!(gpu.metal_pending);
            }
            gpu.sync_native().unwrap();
            assert_eq!(gpu.pixels, cpu.pixels);
            assert_eq!(gpu.state.vram, cpu.state.vram);
            assert_eq!(gpu.state.depth.data, cpu.state.depth.data);
        }
        src.state.depth.data.resize(0, 0);
        assert!(!prepared.submit(&mut src));
    }

    #[test]
    fn feedback_and_later_target_expansion_split_passes() {
        let mut gs = scene();
        let mut d = draw(&mut gs, 0);
        let mut pass = Pass::new(&d).unwrap();
        d.raster.base = 0;
        assert!(!pass.push(&gs, &d));
        d.raster.base = 32768;
        d.scissor[3] = 63;
        let mut pass = Pass::new(&d).unwrap();
        assert!(pass.push(&gs, &d));
        d.raster.base = 65536;
        d.scissor[3] = 127;
        assert!(!pass.push(&gs, &d));
    }
}
