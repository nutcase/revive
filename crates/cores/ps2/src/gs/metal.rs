//! Apple Silicon compute path for bilinear sprites and dependent triangles.
use super::{Graphics, INDEXED_CLAMP, RGBA_OVER, Raster, Triangle};
use std::ffi::{c_char, c_void};
use std::ptr::NonNull;
use std::sync::OnceLock;

unsafe extern "C" {
    fn revive_gs_create(source: *const c_char) -> *mut c_void;
    fn revive_gs_destroy(handle: *mut c_void);
    fn revive_gs_submit(
        handle: *mut c_void,
        ram: *mut c_void,
        depth: *mut c_void,
        pixels: *mut c_void,
        params: *const u32,
        tiles: *const u32,
        vertices: *const u32,
        batch: *const u32,
    ) -> bool;
    fn revive_gs_collect(handle: *mut c_void) -> i32;
}

struct Renderer {
    handle: NonNull<c_void>,
    deferred: std::cell::Cell<usize>,
    indexed: std::cell::Cell<usize>,
    triangles: std::cell::Cell<usize>,
    rendered: std::cell::Cell<usize>,
}
impl Renderer {
    fn new() -> Option<Self> {
        const SOURCE: &str = concat!(include_str!("sprite.metal"), "\0");
        // SAFETY: static, NUL-terminated shader source. The handle is retained.
        NonNull::new(unsafe { revive_gs_create(SOURCE.as_ptr().cast()) }).map(|handle| Self {
            handle,
            deferred: Default::default(),
            indexed: Default::default(),
            triangles: Default::default(),
            rendered: Default::default(),
        })
    }

    fn layout(gs: &Graphics, r: &Raster, rect: [i32; 4], (u, v): (i32, i32)) -> Option<[u32; 12]> {
        let Some((base, stride, mask)) = r.target else {
            return None;
        };
        let [left, top, right, bottom] = rect;
        if left < 0 || top < 0 || right <= left || bottom <= top || gs.width > u32::MAX as usize {
            return None;
        }
        let [x, y, end, bottom] = rect.map(|n| n as usize);
        let (w, h) = (end - x, bottom - y);
        if mask & 0xffffff == 0xffffff
            || u & 15 == 0
            || end > stride
            || end > gs.width
            || !r.can_filter_row(&gs.state, u, w)
        {
            return None;
        }
        let sx = (u >> 4) as usize;
        let sy = r.coord(v >> 4, 1);
        // The kernel reads a contiguous rectangle plus a one-texel border.
        // Wrap, repeat and clamp discontinuities need the CPU sampler.
        if sx + w >= r.stride || (1..=h).any(|i| r.coord((v >> 4) + i as i32, 1) != sy + i) {
            return None;
        }
        let src = r.base + (sy * r.stride + sx) * 4;
        let src_end = src + (h * r.stride + w + 1) * 4;
        let dst = base + (y * stride + x) * 4;
        let dst_end = dst + ((h - 1) * stride + w) * 4;
        if bottom > gs.pixels.len() / 3 / gs.width {
            return None;
        }
        let rgb = (y * gs.width + x) * 3;
        let ram = &gs.state.vram;
        if src_end > ram.len() || dst_end > ram.len() || (src < dst_end && dst < src_end) {
            return None;
        }
        let implicit = r.tex & (1 << 20) != 0 || r.tex & (1 << 34) == 0;
        let params = [
            w as u32,
            h as u32,
            stride as u32,
            gs.width as u32,
            r.stride as u32,
            (u & 15) as u32,
            (v & 15) as u32,
            mask,
            implicit as u32,
            (src / 4) as u32,
            (dst / 4) as u32,
            (rgb / 3) as u32,
        ];
        Some(params)
    }

    fn busy(gs: &mut Graphics, value: bool) {
        gs.state.vram.set_busy(value);
        gs.state.depth.data.set_busy(value);
        gs.pixels.set_busy(value);
    }

    fn submit(&self, gs: &mut Graphics, b: &Batch, mesh: &Mesh) -> bool {
        if gs.metal_fault {
            return false;
        }
        let ram = &gs.state.vram;
        let params = if b.indexed() {
            let r = b.raster.unwrap();
            let pal = (r.tex >> 37 & 0x3fff) as usize * 256;
            let bytes = (r.coord(i32::MAX, 1) + 1).next_multiple_of(4) * r.stride;
            if mesh.vertices.is_empty() || r.base + bytes > ram.len() || pal + 1024 > ram.len() {
                return false;
            }
            [0; 12]
        } else {
            let Some(params) = Self::layout(gs, &b.sprite, b.rect, b.uv) else {
                return false;
            };
            params
        };
        let [w, h, n] = [mesh.params[0], mesh.params[1], mesh.params[4]].map(|v| v as usize);
        assert_eq!(mesh.vertices.len(), n);
        assert_eq!(mesh.tiles.len(), w.div_ceil(32) * h.div_ceil(16));
        let handle = self.handle.as_ptr();
        const CAPACITY: usize = 4 * 1024 * 1024;
        // SAFETY: the renderer owns a live device. Metal retains all three
        // buffers and copies the command arrays before returning. No CPU
        // slice can be obtained until collect has fenced the command.
        let submitted = unsafe {
            let Some(ram) = gs.state.vram.promote(handle, CAPACITY) else {
                return false;
            };
            let Some(depth) = gs.state.depth.data.promote(handle, CAPACITY) else {
                return false;
            };
            let Some(rgb) = gs.pixels.promote(handle, gs.pixels.len()) else {
                return false;
            };
            revive_gs_submit(
                handle,
                ram.as_ptr(),
                depth.as_ptr(),
                rgb.as_ptr(),
                params.as_ptr(),
                mesh.tiles.as_ptr().cast(),
                mesh.vertices.as_ptr().cast(),
                mesh.params.as_ptr(),
            )
        };
        if submitted {
            Self::busy(gs, true);
        }
        submitted
    }

    fn collect(&self, gs: &mut Graphics, b: &Batch, count: usize) -> bool {
        // SAFETY: paired with a successful submit on this worker.
        let result = unsafe { revive_gs_collect(self.handle.as_ptr()) };
        Self::busy(gs, false);
        let ok = result >= 0;
        gs.metal_fault |= !ok;
        gs.dirty |= result > 0;
        if ok {
            self.triangles.set(self.triangles.get() + count);
            if b.indexed() {
                self.indexed.set(self.indexed.get() + count);
            }
            self.deferred.set(self.deferred.get() + b.deferred.len());
            self.rendered.set(self.rendered.get() + 1);
        }
        ok
    }

    #[cfg(test)]
    fn draw(
        &self,
        gs: &mut Graphics,
        r: &Raster,
        rect: [i32; 4],
        uv: (i32, i32),
        mesh: &mut Mesh,
    ) -> bool {
        let b = Batch::new(*r, rect, uv);
        self.submit(gs, &b, mesh) && self.collect(gs, &b, mesh.vertices.len())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        if std::env::var_os("REVIVE_PS2_METAL_STATS").is_some() {
            eprintln!(
                "PS2 Metal batches: {}, triangles: {}, indexed: {}, decoded ahead: {}",
                self.rendered.get(),
                self.triangles.get(),
                self.indexed.get(),
                self.deferred.get()
            );
        }
        // SAFETY: release the single retained reference returned by create.
        unsafe { revive_gs_destroy(self.handle.as_ptr()) }
    }
}

// A worker owns one in-flight command buffer. The first raster describes
// either an indexed texture or a sprite sampled by the following triangles.
#[derive(Clone)]
pub(super) struct Batch {
    sprite: Raster,
    rect: [i32; 4],
    uv: (i32, i32),
    raster: Option<Raster>,
    tris: Vec<Triangle>,
    deferred: Vec<Deferred>,
    clear: Option<Clear>,
    upload: Option<(usize, Vec<u8>)>,
    // Submitted triangle count. Zero means a sprite alone.
    pending: Option<usize>,
    // CPU triangles after a GPU-only sprite need the original registers.
    registers: Option<([i32; 4], u32, u64)>,
}

// The decoder may run ahead while the GPU owns the shared buffers. No
// deferred command reads VRAM until the preceding result is published.
#[derive(Clone)]
struct Deferred {
    draw: fn(&mut Graphics, Triangle, &Raster),
    tri: Triangle,
    raster: Raster,
    scissor: [i32; 4],
    zbuf: u64,
}
// An untextured clear needs only the latched color, frame and depth
// state. Replay it before the next sprite resolves its source page.
#[derive(Clone)]
struct Clear {
    rect: [i32; 4],
    z: u32,
    scissor: [i32; 4],
    frame: [u64; 2],
    color: [u8; 3],
    prim: u64,
    alpha: u8,
    fog: u8,
    test: [u32; 2],
    buffer: [u64; 2],
}
impl Clear {
    fn capture(gs: &Graphics, rect: [i32; 4], z: u32) -> Self {
        Self {
            rect,
            z,
            scissor: gs.scissor,
            frame: gs.frame,
            color: gs.color,
            prim: gs.state.prim,
            alpha: gs.state.alpha,
            fog: gs.state.fog,
            test: gs.state.depth.test,
            buffer: gs.state.depth.buffer,
        }
    }
    fn restore(&self, gs: &mut Graphics) {
        gs.scissor = self.scissor;
        gs.frame = self.frame;
        gs.color = self.color;
        gs.state.prim = self.prim;
        gs.state.alpha = self.alpha;
        gs.state.fog = self.fog;
        gs.state.depth.test = self.test;
        gs.state.depth.buffer = self.buffer;
    }
}
impl Batch {
    pub(super) fn upload(&mut self, start: usize, bytes: &[u8]) -> bool {
        if self.pending.is_none() || self.clear.is_some() || !self.deferred.is_empty() {
            return false;
        }
        let (base, data) = self.upload.get_or_insert_with(|| (start, Vec::new()));
        if *base + data.len() != start || data.len() + bytes.len() > 65536 {
            return false;
        }
        data.extend_from_slice(bytes);
        true
    }
    fn in_flight(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn clear(&mut self, gs: &Graphics, rect: [i32; 4], z: u32) -> bool {
        if self.clear.is_some()
            || !self.deferred.is_empty()
            || gs.state.prim & (super::FGE | 0x50) != 0
        {
            return false;
        }
        self.clear = Some(Clear::capture(gs, rect, z));
        true
    }
    pub(super) fn start(&mut self, gs: &mut Graphics, before_draw: bool) -> bool {
        if !before_draw && self.tris.is_empty() {
            return true;
        }
        if self.pending.is_none() {
            self.submit(gs);
        }
        self.pending.is_some()
    }
    pub(super) fn defer<const MODE: u8>(
        &mut self,
        tri: Triangle,
        raster: &Raster,
        scissor: [i32; 4],
        zbuf: u64,
    ) -> bool {
        if self.deferred.len() >= 8192 {
            return false;
        }
        self.deferred.push(Deferred {
            draw: Graphics::rasterize_cpu::<MODE>,
            tri,
            raster: *raster,
            scissor,
            zbuf,
        });
        true
    }

    fn new(sprite: Raster, rect: [i32; 4], uv: (i32, i32)) -> Self {
        Self {
            sprite,
            rect,
            uv,
            raster: None,
            tris: vec![],
            deferred: vec![],
            clear: None,
            upload: None,
            pending: None,
            registers: None,
        }
    }
    fn indexed(&self) -> bool {
        self.sprite.tex >> 20 & 63 == 0x13
    }
    fn submit(&mut self, gs: &mut Graphics) {
        if self.pending.is_some() {
            return;
        }
        // A short strip sampling a small sprite rarely amortizes two
        // encoders and a fence. Keep it together on the CPU, but allow
        // large blits even when they have no dependent triangles.
        let [x, y, end, bottom] = self.rect;
        let short = if self.indexed() {
            self.tris.len() < 10
        } else {
            self.tris.len() < 16 && (end - x) * (bottom - y) <= 256 * 256
        };
        if short {
            return;
        }
        let mesh = self.mesh(gs).unwrap_or_default();
        if GPU.with(|gpu| gpu.as_ref().is_some_and(|gpu| gpu.submit(gs, self, &mesh))) {
            if let Some(r) = self.raster {
                self.registers = Some((
                    gs.scissor,
                    gs.state.depth.test[r.ctx],
                    gs.state.depth.buffer[r.ctx],
                ));
            }
            self.pending = Some(mesh.vertices.len());
        }
    }

    pub(super) fn append(&mut self, tri: Triangle, r: &Raster) -> bool {
        if self.pending.is_some()
            || self.tris.len() >= 64
            || self.raster.is_some_and(|old| old != *r)
        {
            return false;
        }
        if self.indexed() {
            if *r != self.sprite {
                return false;
            }
            self.raster = Some(*r);
            self.tris.push(tri);
            return true;
        }
        let (base, stride, _) = self.sprite.target.unwrap();
        let [x, y, end, bottom] = self.rect;
        if r.base != base
            || r.stride != stride
            || !r.linear
            || (r.test >> 16) != 5
            || r.coord(i32::MIN, 0) < x as usize
            || r.coord(i32::MAX, 0) >= end as usize
            || r.coord(i32::MIN, 1) < y as usize
            || r.coord(i32::MAX, 1) >= bottom as usize
            || (r.clamp >> 4 & 1023) > (r.clamp >> 14 & 1023)
            || (r.clamp >> 24 & 1023) > (r.clamp >> 34 & 1023)
        {
            return false;
        }
        self.raster = Some(*r);
        self.tris.push(tri);
        true
    }

    pub(super) fn finish(mut self, gs: &mut Graphics) {
        self.submit(gs);
        let pending = self.pending.take();
        let ok =
            pending.is_some_and(|m| GPU.with(|gpu| gpu.as_ref().unwrap().collect(gs, &self, m)));
        // Failed commands may already have modified VRAM. Never replay them.
        if gs.metal_fault {
            return;
        }
        if !ok && !self.indexed() {
            let [x, y, end, bottom] = self.rect.map(|v| v as usize);
            for j in y..bottom {
                let start = (j * gs.width + x) * 3;
                let pixels = gs.pixels[start..start + (end - x) * 3].as_chunks_mut().0;
                let uv = (self.uv.0, self.uv.1.wrapping_add(((j - y) * 16) as i32));
                assert!(self.sprite.bilinear_row(&mut gs.state, pixels, (x, j), uv));
            }
        }

        if let Some(r) = self.raster
            && pending.unwrap_or(0) == 0
        {
            let saved = (
                gs.scissor,
                gs.state.depth.test[r.ctx],
                gs.state.depth.buffer[r.ctx],
            );
            if let Some(regs) = self.registers {
                (
                    gs.scissor,
                    gs.state.depth.test[r.ctx],
                    gs.state.depth.buffer[r.ctx],
                ) = regs;
            }
            let indexed = self.indexed();
            for tri in self.tris {
                if indexed {
                    gs.rasterize_cpu::<INDEXED_CLAMP>(tri, &r)
                } else {
                    gs.rasterize_cpu::<RGBA_OVER>(tri, &r)
                }
            }
            (
                gs.scissor,
                gs.state.depth.test[r.ctx],
                gs.state.depth.buffer[r.ctx],
            ) = saved;
        }
        if let Some((at, bytes)) = self.upload {
            gs.state.vram[at..at + bytes.len()].copy_from_slice(&bytes);
        }
        if let Some(clear) = self.clear {
            let saved = Clear::capture(gs, [0; 4], 0);
            clear.restore(gs);
            let [x0, y0, x1, y1] = clear.rect;
            gs.rectangle(x0, y0, x1, y1, clear.z);
            saved.restore(gs);
        }
        if !self.deferred.is_empty() {
            let saved = (gs.scissor, gs.state.depth.test, gs.state.depth.buffer);
            for cmd in self.deferred {
                gs.scissor = cmd.scissor;
                gs.state.depth.test[cmd.raster.ctx] = cmd.raster.test;
                gs.state.depth.buffer[cmd.raster.ctx] = cmd.zbuf;
                (cmd.draw)(gs, cmd.tri, &cmd.raster);
            }
            (gs.scissor, gs.state.depth.test, gs.state.depth.buffer) = saved;
        }
    }

    fn mesh(&self, gs: &Graphics) -> Option<Mesh> {
        let r = self.raster?;
        let (base, stride, _) = r.target?;
        let (tex, pitch, _) = self.sprite.target?;
        let [sx, sy, ex, ey] = self.rect;
        let [left, right, top, bottom] = gs.scissor;
        let mut x0 = i32::MAX;
        let mut y0 = i32::MAX;
        let mut x1 = 0;
        let mut y1 = 0;
        let mut vertices = Vec::with_capacity(self.tris.len());
        let sizes = r.st_scale();
        for tri in &self.tris {
            let mut words = [0; 22];
            let mut max_z = 0;
            for (v, slot) in [tri.a, tri.b, tri.c]
                .into_iter()
                .zip(words.chunks_exact_mut(7))
            {
                let [s, t, q] = v.stq.map(f32::from_bits);
                if !((1e-12..1e12).contains(&q)
                    && (s / q * sizes[0]).abs() < 1e9
                    && (t / q * sizes[1]).abs() < 1e9)
                {
                    return None;
                }
                max_z = max_z.max(v.z);
                x0 = x0.min(v.x >> 4);
                y0 = y0.min(v.y >> 4);
                x1 = x1.max(v.x >> 4);
                y1 = y1.max(v.y >> 4);
                slot.copy_from_slice(&[
                    v.x as u32,
                    v.y as u32,
                    v.z,
                    v.stq[0],
                    v.stq[1],
                    v.stq[2],
                    u32::from_le_bytes(if tri.flat { tri.last } else { v.color }),
                ]);
            }
            // Bound both edge products and floating-point Z roundoff.
            if max_z > 1 << 20 || tri.area > i32::MAX as i64 {
                return None;
            }
            words[21] = tri.area as u32;
            vertices.push(words);
        }
        x0 = x0.max(left);
        y0 = y0.max(top);
        x1 = x1.min(right).min(gs.width as i32 - 1);
        y1 = y1
            .min(bottom)
            .min((gs.pixels.len() / 3 / gs.width) as i32 - 1);
        if x1 < x0 || y1 < y0 || x0 < 0 || y0 < 0 || x1 as usize >= stride {
            return None;
        }
        let (dx, dy) = gs.sample_offset;
        let px = x0 * 16 + 8 + dx;
        let py = y0 * 16 + 8 + dy;
        for t in &self.tris {
            for a in [t.a, t.b, t.c] {
                if (a.x - px).abs() > 32767
                    || (a.y - py).abs() > 32767
                    || (a.x - (x1 * 16 + 8 + dx)).abs() > 32767
                    || (a.y - (y1 * 16 + 8 + dy)).abs() > 32767
                {
                    return None;
                }
            }
            // Also bound edge-vector differences for off-screen vertices.
            for (a, b) in [(t.a, t.b), (t.b, t.c), (t.c, t.a)] {
                if (a.x - b.x).abs() > 32767 || (a.y - b.y).abs() > 32767 {
                    return None;
                }
            }
        }
        let (x, y, w, h) = (
            x0 as usize,
            y0 as usize,
            (x1 - x0 + 1) as usize,
            (y1 - y0 + 1) as usize,
        );
        let start = base + 4 * (y * stride + x);
        let end = start + 4 * ((h - 1) * stride + w);
        if end > gs.state.vram.len()
            || (self.indexed() && (end > r.base || end > (r.tex >> 37 & 0x3fff) as usize * 256))
            || (!self.indexed()
                && end > tex + 4 * (sy as usize * pitch + sx as usize)
                && start < tex + 4 * ((ey as usize - 1) * pitch + ex as usize))
        {
            return None;
        }
        let (depth, mask) = gs.state.depth.address(r.ctx, y * stride + x, u32::MAX);
        if gs.state.depth.buffer[r.ctx] >> 32 != 0
            || depth + 4 * ((h - 1) * stride + w) > gs.state.depth.data.len()
        {
            return None;
        }
        // One ordered bit set per 32x16 tile. Never split overlapping
        // primitives across lanes that could race on a destination pixel.
        let cols = w.div_ceil(32);
        let mut tiles = vec![[0u32; 2]; cols * h.div_ceil(16)];
        for (k, t) in self.tris.iter().enumerate() {
            let xs = [t.a.x, t.b.x, t.c.x].map(|v| (v >> 4) - x0);
            let ys = [t.a.y, t.b.y, t.c.y].map(|v| (v >> 4) - y0);
            let bounds = |a: [i32; 3], n: usize| {
                let first = (*a.iter().min().unwrap()).max(0) as usize;
                let end = (*a.iter().max().unwrap() + 1).clamp(0, n as i32) as usize;
                (first, end)
            };
            let (l, r) = bounds(xs, w);
            let (top, bottom) = bounds(ys, h);
            for ty in top / 16..bottom.div_ceil(16) {
                for tx in l / 32..r.div_ceil(32) {
                    tiles[ty * cols + tx][k / 32] |= 1 << (k % 32);
                }
            }
        }
        Some(Mesh {
            tiles,
            vertices,
            params: [
                w as u32,
                h as u32,
                px as u32,
                py as u32,
                self.tris.len() as u32,
                mask,
                sizes[0] as u32,
                sizes[1] as u32,
                r.coord(i32::MIN, 0) as u32,
                r.coord(i32::MIN, 1) as u32,
                r.coord(i32::MAX, 0) as u32,
                r.coord(i32::MAX, 1) as u32,
                sx as u32,
                sy as u32,
                r.stride as u32,
                if self.indexed() {
                    (r.base / 4) as u32
                } else {
                    (tex / 4 + sy as usize * pitch + sx as usize) as u32
                },
                if self.indexed() {
                    ((r.tex >> 37 & 0x3fff) * 64) as u32
                } else {
                    0
                },
                (start / 4) as u32,
                (depth / 4) as u32,
                stride as u32,
                (y * gs.width + x) as u32,
                gs.width as u32,
            ],
        })
    }
}

#[derive(Clone, Default)]
struct Mesh {
    vertices: Vec<[u32; 22]>,
    tiles: Vec<[u32; 2]>,
    params: [u32; 22],
}

thread_local! {static GPU: Option<Renderer> = Renderer::new();}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("REVIVE_PS2_METAL").as_deref() == Ok("1"))
}

pub(super) fn indexed(gs: &mut Graphics, r: &Raster, t: Triangle) -> bool {
    if !gs.metal_worker
        || !enabled()
        || !r.linear
        || r.test >> 16 != 3
        || !r.stride.is_multiple_of(128)
        || r.coord(i32::MAX, 0) >= r.stride
        || r.clamp >> 4 & 1023 > r.clamp >> 14 & 1023
        || r.clamp >> 24 & 1023 > r.clamp >> 34 & 1023
        || !GPU.with(|gpu| gpu.is_some())
    {
        return false;
    }
    // Reject off-screen triangles before they can fragment a batch.
    let [left, right, top, bottom] = gs.scissor;
    let vertices = [t.a, t.b, t.c];
    if vertices.iter().all(|v| v.x >> 4 < left)
        || vertices.iter().all(|v| v.x >> 4 > right)
        || vertices.iter().all(|v| v.y >> 4 < top)
        || vertices.iter().all(|v| v.y >> 4 > bottom)
    {
        return true;
    }
    // Primitive topology is already resolved into individual triangles.
    let mut normalized = *r;
    normalized.prim &= !15;
    let r = &normalized;
    if gs.metal_batch.as_ref().is_some_and(|b| b.in_flight()) {
        return false;
    }
    if let Some(b) = &mut gs.metal_batch
        && b.indexed()
        && b.append(t, r)
    {
        return true;
    }
    gs.flush_metal();
    let mut b = Batch::new(*r, [0; 4], (0, 0));
    b.append(t, r);
    gs.metal_batch = Some(Box::new(b));
    true
}

pub(super) fn sprite(gs: &mut Graphics, r: &Raster, rect: [i32; 4], uv: (i32, i32)) -> bool {
    if !gs.metal_worker
        || !enabled()
        || !GPU.with(|gpu| gpu.is_some())
        || Renderer::layout(gs, r, rect, uv).is_none()
    {
        return false;
    }
    // Admission proved that depth is disabled or ALWAYS with writes
    // masked. Later register changes must not affect replay of this sprite.
    let mut sprite = *r;
    sprite.test &= !(1 << 16);
    gs.metal_batch = Some(Box::new(Batch::new(sprite, rect, uv)));
    true
}

#[test]
fn metal_matches_cpu_rows_and_rejects_feedback() {
    let Some(gpu) = Renderer::new() else {
        assert_ne!(std::env::var("REVIVE_PS2_METAL").as_deref(), Ok("1"));
        return;
    };
    for (format, mask) in [(0, 0), (0, 0x7f010203), (1, 0xff000000)] {
        let mut gs = Graphics::new();
        gs.state.prim = 0x116;
        gs.state.tex0 = (format << 20) | (6 << 26) | (6 << 30) | (1 << 34);
        gs.state.vram = (0..32768).map(|i| (i * 37 + i / 256) as u8).collect();
        let mut cpu = gs.clone();
        let r = Raster::new(&gs.state, Some((16384, 64, mask)));
        let (u, v) = (15, 8);
        assert!(gpu.draw(&mut gs, &r, [1, 2, 56, 39], (u, v), &mut Mesh::default()));
        for y in 2..39 {
            let start = (y * cpu.width + 1) * 3;
            assert!(r.bilinear_row(
                &mut cpu.state,
                cpu.pixels[start..start + 55 * 3].as_chunks_mut().0,
                (1, y),
                (u, v + 16 * (y - 2) as i32)
            ));
        }
        assert_eq!(gs.state.vram, cpu.state.vram);
        assert_eq!(gs.pixels, cpu.pixels);
        let feedback = Raster::new(&gs.state, Some((0, 64, mask)));
        assert!(!gpu.draw(
            &mut gs,
            &feedback,
            [1, 2, 56, 39],
            (u, v),
            &mut Mesh::default()
        ));
        assert!(!gpu.draw(&mut gs, &r, [1, 2, 56, 39], (u, -8), &mut Mesh::default()));
    }
}

#[test]
fn shared_surfaces_survive_cpu_updates_and_roundtrip_as_bytes() {
    let Some(gpu) = Renderer::new() else {
        assert_ne!(std::env::var("REVIVE_PS2_METAL").as_deref(), Ok("1"));
        return;
    };
    let mut gs = Graphics::new();
    gs.state.prim = 0x116;
    gs.state.tex0 = (6 << 26) | (6 << 30) | (1 << 34);
    gs.state.vram.resize(32768, 0);
    gs.state.depth.data.resize(8192, 42);
    let r = Raster::new(&gs.state, Some((16384, 64, 0)));
    let mut addresses = None;
    for color in [17, 91] {
        gs.state.vram[..16384].fill(color);
        assert!(gpu.draw(&mut gs, &r, [0, 0, 32, 32], (8, 8), &mut Mesh::default()));
        assert_eq!(&gs.state.vram[16384..16388], &[color; 4]);
        assert_eq!(&gs.pixels[..3], &[color; 3]);
        let current = (
            gs.state.vram.as_ptr(),
            gs.state.depth.data.as_ptr(),
            gs.pixels.as_ptr(),
        );
        assert_eq!(*addresses.get_or_insert(current), current);
        gs.state.depth.data.resize(16384, 9);
        assert_eq!(gs.state.depth.data[8191], 42);
        assert_eq!(gs.state.depth.data[8192], 9);
    }
    for surface in [&gs.state.vram, &gs.state.depth.data, &gs.pixels] {
        let bytes = bincode::serialize(surface).unwrap();
        assert_eq!(bytes, bincode::serialize(&surface.to_vec()).unwrap());
        let restored: super::Storage = bincode::deserialize(&bytes).unwrap();
        assert_eq!(&restored, surface);
        let mut copy = surface.clone();
        copy[0] ^= 255;
        assert_ne!(copy[0], surface[0]);
    }
}

#[test]
fn filtered_sprite_and_ordered_triangles_match_cpu_at_a_fence() {
    use super::{Vertex, edge};
    if !GPU.with(|gpu| gpu.is_some()) {
        assert_ne!(std::env::var("REVIVE_PS2_METAL").as_deref(), Ok("1"));
        return;
    }
    for (offset, n) in [
        ((0, 0), 15),
        ((0, 0), 16),
        ((0, 0), 34),
        ((-4, -4), 34),
        ((4, 4), 34),
    ] {
        let mut gs = Graphics::new();
        gs.sample_offset = offset;
        gs.state.vram = (0..49152).map(|i| (i * 37 + i / 256) as u8).collect();
        gs.state.prim = 0x116;
        gs.state.tex0 = (6 << 26) | (6 << 30) | (1 << 34);
        let sprite = Raster::new(&gs.state, Some((16384, 64, 1)));
        let mut batch = Batch {
            sprite,
            rect: [0, 0, 63, 63],
            uv: (8, 8),
            raster: None,
            tris: vec![],
            deferred: vec![],
            clear: None,
            upload: None,
            pending: None,
            registers: None,
        };
        gs.state.tex0 |= 64;
        gs.state.prim = 0x54;
        gs.state.filter[0] = 32;
        gs.state.clamp[0] = 10 | (62 << 14) | (62 << 34);
        gs.state.depth.test[0] = 0x5000d;
        gs.state.depth.data = vec![0; 16384].into();
        gs.state.depth.data[260..264].copy_from_slice(&u32::MAX.to_le_bytes());
        let r = Raster::new(&gs.state, Some((32768, 64, 0)));
        let mut cpu = gs.clone();
        for y in 0..63 {
            let start = y * cpu.width * 3;
            assert!(sprite.bilinear_row(
                &mut cpu.state,
                cpu.pixels[start..start + 63 * 3].as_chunks_mut().0,
                (0, y),
                (8, 8 + y as i32 * 16)
            ));
        }
        let vertex = |x, y, z, stq: [f32; 3]| Vertex {
            x,
            y,
            z,
            stq: stq.map(f32::to_bits),
            color: [128; 4],
            fog: 255,
            uv: (0, 0),
        };
        for k in 0..n {
            let a = vertex(0, 0, k * 100, [0., 0., 1.]);
            let b = vertex(960, 16, 501 + k * 100, [0.8, 0., 0.9]);
            let c = vertex(16, 992, 900 + k * 100, [0., 1.1, 1.2]);
            let t = Triangle {
                a,
                b,
                c,
                area: edge(a, b, c.x, c.y),
                last: [128; 4],
                flat: true,
            };
            assert!(batch.append(t, &r));
            cpu.rasterize::<RGBA_OVER>(t, &r);
        }
        let counts = || {
            GPU.with(|gpu| {
                let g = gpu.as_ref().unwrap();
                (g.rendered.get(), g.triangles.get())
            })
        };
        let (draws, tris) = counts();
        gs.metal_batch = Some(Box::new(batch));
        gs.sync_native().unwrap();
        if n < 16 {
            assert_eq!(counts(), (draws, tris));
        } else {
            assert_eq!(counts(), (draws + 1, tris + n as usize));
        }
        assert_eq!(gs.pixels, cpu.pixels);
        assert_eq!(gs.state.vram, cpu.state.vram);
        assert_eq!(gs.state.depth.data, cpu.state.depth.data);
    }
}

#[test]
fn indexed_gouraud_upload_and_deferred_draw_retire_in_order() {
    use super::{Vertex, edge};
    if !GPU.with(|gpu| gpu.is_some()) {
        assert_ne!(std::env::var("REVIVE_PS2_METAL").as_deref(), Ok("1"));
        return;
    }
    let mut gs = Graphics::new();
    gs.state.prim = 0x5c;
    gs.state.tex0 = 64 | (2 << 14) | (0x13 << 20) | (7 << 26) | (6 << 30) | (1 << 34) | (96 << 37);
    gs.state.pitches.insert(64, 0x8000);
    gs.state.filter[0] = 32;
    gs.state.clamp[0] = 10 | (127 << 14) | (63 << 34);
    gs.state.depth.test[0] = 0x31001;
    gs.state.depth.data = vec![0; 16384].into();
    gs.state.vram = (0..25600).map(|i| (i * 37 + i / 256) as u8).collect();
    gs.scissor = [0, 63, 0, 63];
    let r = Raster::new(&gs.state, Some((0, 64, 0)));
    let mut cpu = gs.clone();
    let vertex = |x, y, z, stq: [f32; 3], color| Vertex {
        x,
        y,
        z,
        stq: stq.map(f32::to_bits),
        color,
        fog: 255,
        uv: (0, 0),
    };
    let a = vertex(0, 0, 100, [0., 0., 1.], [20, 78, 240, 64]);
    let b = vertex(6000, 0, 200, [1.5, 0., 0.6], [200, 123, 12, 128]);
    let c = vertex(0, 6000, 300, [0., 1.2, 1.2], [255, 36, 184, 80]);
    let tri = Triangle {
        a,
        b,
        c,
        area: edge(a, b, c.x, c.y),
        last: c.color,
        flat: false,
    };
    let mut batch = Batch::new(r, [0; 4], (0, 0));
    for i in 0..12 {
        // Exercise both mask words in the RGBA test above, and all three
        // indexed color paths here. The final triangle uses 32-bit sums.
        let mut tri = tri;
        if i % 3 != 0 {
            tri.b.x = 1024;
            tri.c.y = 1024;
            tri.area = edge(tri.a, tri.b, tri.c.x, tri.c.y);
            tri.flat = i % 3 == 1;
        }
        assert!(batch.append(tri, &r));
        cpu.rasterize_cpu::<INDEXED_CLAMP>(tri, &r);
    }
    let count = || GPU.with(|gpu| gpu.as_ref().unwrap().indexed.get());
    let before = count();
    gs.metal_batch = Some(Box::new(batch));
    gs.submit_metal(true);
    assert!(gs.metal_batch.as_ref().unwrap().in_flight());
    assert_eq!(before, count());
    for g in [&mut gs, &mut cpu] {
        g.register(0x50, 96 << 32).unwrap();
        g.register(0x52, 4 | 1 << 32).unwrap();
        g.register(0x53, 0).unwrap();
        g.push(1 | 2 << 58).unwrap();
        g.push(u128::MAX).unwrap();
        g.state.prim = 6;
        g.frame[0] = 1 << 16;
        g.color = [11, 22, 33];
        g.rectangle(0, 0, 128, 128, 10);
        g.rasterize::<INDEXED_CLAMP>(tri, &r);
        g.register(0x47, 0x10000).unwrap();
    }
    assert_eq!(before, count());
    gs.sync_native().unwrap();
    assert_eq!(count(), before + 12);
    assert_eq!(gs.state.depth.test, cpu.state.depth.test);
    assert_eq!(gs.state.vram, cpu.state.vram);
    assert_eq!(gs.pixels, cpu.pixels);
    assert_eq!(gs.state.depth.data, cpu.state.depth.data);
}
