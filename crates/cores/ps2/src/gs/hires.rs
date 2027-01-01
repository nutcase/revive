//! A 2x1 or 2x2 sample grid, with independent color and Z for each sample.
//! Only the native GS handles guest readback and save states. Workers consume
//! prepared primitives and transfers. Only the native worker decodes GIF.
use super::{Deferred, Graphics, Raster, Sprite, Triangle};
use crate::RenderScale;
use std::sync::{
    Arc,
    mpsc::{self, Receiver, SyncSender},
};

type Batch = Vec<u128>;
const BATCH_SIZE: usize = 2048;
// A large filtered primitive can keep the native worker busy while
// the EE submits a burst of GIF packets. Allow up to 8 MiB of command
// payload for the native worker. Native readback still fences the queue.
const QUEUE_BATCHES: usize = 256;

type FieldResult = Result<(Vec<u8>, u64), String>;

// The worker owns the complete GS between Start and Sync. Field returns
// only the display pixels and draw count, keeping VRAM and depth in place.
enum Job {
    Start(Box<Graphics>),
    Draw(Batch),
    Field(Vec<u8>, mpsc::Sender<FieldResult>),
    Sync(mpsc::Sender<(Box<Graphics>, Result<(), String>)>),
}

fn native_worker(input: Receiver<Job>) {
    crate::parallel::set_worker_qos();
    while let Ok(Job::Start(mut gs)) = input.recv() {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            gs.metal_worker = true;
        }
        let mut result = Ok(());
        for job in &input {
            match job {
                Job::Draw(batch) => {
                    // Preserve the first error and return the actual GS even
                    // on failure. Later commands cannot retire past the fault.
                    if result.is_ok() {
                        result = gs.consume_gif(&batch);
                    }
                }
                Job::Field(mut pixels, reply) => {
                    if result.is_ok() {
                        result = gs.finish_field();
                    }
                    // A full fence may discard this reply. Keep any error
                    // latched until Sync returns ownership to the EE.
                    let _ = reply.send(result.clone().map(|_| {
                        gs.pixels[..].clone_into(&mut pixels);
                        (pixels, gs.frames)
                    }));
                }
                Job::Sync(reply) => {
                    gs.flush_metal();
                    result = result.and(gs.check_metal());
                    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                    {
                        gs.metal_worker = false;
                    }
                    if reply.send((gs, result)).is_err() {
                        return;
                    }
                    break;
                }
                Job::Start(_) => unreachable!("GS is already owned by the worker"),
            }
        }
    }
}

const DISCONNECTED: &str = "Native GS worker disconnected";

// Keep one immutable display image and at most one outstanding field.
// Resets and resizes invalidate both before the next slice is exposed.
#[derive(Default)]
pub(crate) struct NativeScanout {
    pub(crate) width: usize,
    pub(crate) pixels: Vec<u8>,
    pending: Option<Receiver<FieldResult>>,
}

impl NativeScanout {
    pub(crate) fn clear(&mut self) {
        self.pending = None;
        self.width = 0;
    }

    pub(crate) fn valid(&self, gs: &Graphics) -> bool {
        self.width != 0 && gs.feed.as_ref().is_some_and(|feed| !feed.stale)
    }

    pub(crate) fn field(&mut self, gs: &mut Graphics) -> Result<(), String> {
        gs.start_native()?;
        gs.submit_pending_gif()?;
        // Retire the previous field even when the current one is idle.
        // Return its predecessor's buffer to the worker for reuse.
        let spare = if let Some(previous) = self.pending.take() {
            let (pixels, frames) = previous.recv().map_err(|_| DISCONNECTED)??;
            gs.frames = frames;
            std::mem::replace(&mut self.pixels, pixels)
        } else {
            Vec::new()
        };
        let (send, reply) = mpsc::channel();
        gs.feed
            .as_ref()
            .unwrap()
            .native
            .send(Job::Field(spare, send))
            .map_err(|_| DISCONNECTED)?;
        self.pending = Some(reply);
        gs.field_ticks = 0;
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Feed {
    pending: Batch,
    pub(crate) stale: bool,
    native: SyncSender<Job>,
    pub(super) batching: bool,
    busy: bool,
}

impl Feed {
    pub(crate) fn start() -> std::io::Result<Self> {
        let (native_tx, input) = mpsc::sync_channel(QUEUE_BATCHES);
        std::thread::Builder::new()
            .name("ps2-gs-native".into())
            .spawn(move || native_worker(input))?;
        Ok(Self {
            pending: Vec::with_capacity(BATCH_SIZE),
            stale: false,
            native: native_tx,
            batching: false,
            busy: false,
        })
    }

    fn submit_gif(&mut self) -> Result<(), String> {
        let batch = std::mem::replace(&mut self.pending, Vec::with_capacity(BATCH_SIZE));
        self.native
            .send(Job::Draw(batch))
            .map_err(|_| DISCONNECTED.into())
    }
}

impl Graphics {
    pub(crate) fn begin_slice(&mut self) {
        if let Some(feed) = &mut self.feed {
            feed.batching = true;
        }
    }

    pub(crate) fn end_batch(&mut self) -> Result<(), String> {
        if let Some(feed) = &mut self.feed {
            feed.batching = false;
        }
        self.sync_native()
    }

    pub(crate) fn push_gif_words(&mut self, words: &[u128]) -> Result<(), String> {
        // Native rendering consumes raw GIF words. Copy each contiguous
        // run into the current batch, preserving packet order across
        // boundaries. The first word starts the worker via push().
        if let Some(feed) = self.feed.as_mut().filter(|f| f.batching && f.busy) {
            let mut rest = words;
            while !rest.is_empty() {
                let n = rest.len().min(BATCH_SIZE - feed.pending.len());
                feed.pending.extend_from_slice(&rest[..n]);
                rest = &rest[n..];
                if feed.pending.len() == BATCH_SIZE {
                    feed.submit_gif()?;
                }
            }
            return Ok(());
        }
        for &word in words {
            self.push(word)?;
        }
        Ok(())
    }

    fn start_native(&mut self) -> Result<(), String> {
        let feed = self.feed.as_mut().unwrap();
        if !feed.busy {
            // Only these registers are observed by the EE between fences.
            // GIF commands cannot change them. MMIO stays synchronous.
            feed.busy = true;
            let mut shell = Self::empty();
            shell.busdir = self.busdir;
            shell.frames = self.frames;
            shell.field_ticks = self.field_ticks;
            shell.feed = self.feed.take();
            let gs = Box::new(std::mem::replace(self, shell));
            let feed = self.feed.as_ref().unwrap();
            feed.native.send(Job::Start(gs)).map_err(|_| DISCONNECTED)?;
        }
        Ok(())
    }

    #[inline(always)]
    pub(super) fn queue_gif(&mut self, word: u128) -> Result<(), String> {
        if !self.feed.as_ref().unwrap().busy {
            self.start_native()?;
        }
        let feed = self.feed.as_mut().unwrap();
        feed.pending.push(word);
        if feed.pending.len() == BATCH_SIZE {
            feed.submit_gif()?;
        }
        Ok(())
    }

    // Append only when the entire DMA run fits without a submission.
    // Leave startup, synchronous decoding and any fallible send to push()
    // so the DMA registers still advance one accepted word at a time there.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[inline]
    pub(crate) fn try_queue_gif_dma(&mut self, words: &[[u8; 16]]) -> bool {
        let Some(feed) = &mut self.feed else {
            return false;
        };
        if !feed.batching || !feed.busy || words.len() >= BATCH_SIZE - feed.pending.len() {
            return false;
        }
        feed.pending
            .extend(words.iter().copied().map(u128::from_le_bytes));
        true
    }

    fn check_metal(&self) -> Result<(), String> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_fault {
            return Err("Metal GS command failed".into());
        }
        Ok(())
    }

    pub(crate) fn native_busy(&self) -> bool {
        self.feed.as_ref().is_some_and(|f| f.busy)
    }

    pub(crate) fn has_pending_gif(&self) -> bool {
        self.feed
            .as_ref()
            .is_some_and(|f| f.busy && !f.pending.is_empty())
    }

    pub(crate) fn submit_pending_gif(&mut self) -> Result<(), String> {
        if let Some(feed) = self
            .feed
            .as_mut()
            .filter(|f| f.busy && !f.pending.is_empty())
        {
            feed.submit_gif()?;
        }
        Ok(())
    }

    pub(crate) fn sync_native(&mut self) -> Result<(), String> {
        self.flush_metal();
        self.check_metal()?;
        let Some(feed) = self.feed.as_mut().filter(|f| f.busy) else {
            return Ok(());
        };
        if !feed.pending.is_empty() {
            feed.submit_gif()?;
        }
        let (send, reply) = mpsc::channel();
        feed.native
            .send(Job::Sync(send))
            .map_err(|_| DISCONNECTED)?;
        let (mut gs, result) = reply.recv().map_err(|_| DISCONNECTED)?;
        feed.busy = false;
        gs.field_ticks = self.field_ticks;
        gs.feed = self.feed.take();
        *self = *gs;
        result
    }
}

// Keep large drawing records out of the transfer stream. A batch is immutable
// after publication, including its Metal tile lists. Color and Z remain private
// to a plane so that reads from earlier render targets stay sample accurate.
#[derive(Clone)]
pub(super) enum Op {
    Write(u32, u64, usize),
    Transfer {
        upload: u64,
        pos: u64,
        extent: u64,
        direction: u64,
    },
    Image(u128),
    Upload {
        at: usize,
        bytes: Vec<u8>,
    },
    ReadImage,
    Grow(usize),
    Line(Box<super::line::Line>),
    Sprite(Box<Sprite>),
    Present,
}

enum Work {
    Ops(Vec<Op>),
    Triangles {
        draws: Vec<Deferred>,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        plan: std::sync::OnceLock<super::metal::Plan>,
    },
}

#[derive(Clone, Default)]
pub(crate) struct Samples {
    senders: Vec<SyncSender<Arc<Work>>>,
    ops: Vec<Op>,
    pub(super) draws: Vec<Deferred>,
}

impl Samples {
    fn publish(&self, work: Arc<Work>) {
        for sender in &self.senders {
            let _ = sender.send(work.clone());
        }
    }

    fn flush_ops(&mut self) {
        if !self.ops.is_empty() {
            let ops = std::mem::take(&mut self.ops);
            self.publish(Arc::new(Work::Ops(ops)));
        }
    }
}

impl Graphics {
    pub(super) fn share_triangle<const MODE: u8>(&mut self, tri: Triangle, raster: &Raster) {
        let [x0, x1, y0, y1] = self.triangle_bounds(tri);
        if x0 > x1 || y0 > y1 {
            return;
        }
        let s = self.samples.as_mut().unwrap();
        s.draws.push(Deferred {
            mode: MODE,
            draw: Graphics::rasterize_clipped::<MODE>,
            tri,
            raster: *raster,
            scissor: [x0, x1, y0, y1],
            zbuf: self.state.depth.buffer[raster.ctx],
        });
        if s.draws.len() == 2048 {
            self.flush_draws();
        }
    }

    // A Metal batch may be recording the upload for an in-flight pass.
    #[cfg(target_endian = "little")]
    fn can_copy_upload(&self) -> bool {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_batch.is_some() {
            return false;
        }
        // Sample workers replay strided uploads as individual IMAGE words.
        self.linear_upload() || (self.samples.is_none() && self.state.upload >> 56 & 63 == 0x13)
    }

    // Copy an IMAGE payload in one pass, skipping VRAM padding between
    // indexed rows. Consume the whole final qword but not the next GIF tag.
    fn consume_gif(&mut self, mut words: &[u128]) -> Result<(), String> {
        while let Some((&word, rest)) = words.split_first() {
            #[cfg(target_endian = "little")]
            if self.remaining != 0 && self.state.format == 2 && self.can_copy_upload() {
                self.flush_metal();
                self.check_metal()?;
                let count = words.len().min(self.remaining as usize);
                let n = (self.state.end - self.state.cursor).min(count * 16);
                // SAFETY: u128 has no padding, and on little-endian hosts
                // the native byte layout is identical to GIF wire order.
                let bytes = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), n) };
                if n != 0 {
                    if self.linear_upload() {
                        if self.samples.is_some() {
                            self.record_upload(bytes);
                        }
                        let at = self.state.cursor;
                        self.state.vram[at..at + n].copy_from_slice(bytes);
                        self.state.cursor += n;
                    } else {
                        self.state.upload_indexed(bytes)?;
                    }
                }
                self.remaining -= count as u16;
                words = &words[count..];
                continue;
            }
            self.push(word)?;
            self.check_metal()?;
            words = rest;
        }
        Ok(())
    }

    fn linear_upload(&self) -> bool {
        let st = &self.state;
        match st.upload >> 56 & 63 {
            0 | 2 | 10 | 0x14 => true,
            0x13 => (st.upload >> 48 & 63) * 64 <= (st.extent & 4095),
            _ => false,
        }
    }

    // Linear transfers dominate texture uploads. Resolve the destination once
    // and publish contiguous bytes instead of replaying a GIF word per 16 bytes.
    pub(super) fn record_image(&mut self, word: u128) {
        let st = &self.state;
        if !self.linear_upload() {
            return self.record(Op::Image(word));
        }
        let n = (st.end - st.cursor).min(16);
        if n == 0 {
            return;
        }
        self.record_upload(&word.to_le_bytes()[..n]);
    }

    fn record_upload(&mut self, payload: &[u8]) {
        let st = &self.state;
        let at = st.cursor;
        let samples = self.samples.as_mut().unwrap();
        if samples.draws.is_empty()
            && let Some(Op::Upload { at: start, bytes }) = samples.ops.last_mut()
            && *start + bytes.len() == at
            && bytes.len() + payload.len() <= 65536
        {
            bytes.extend_from_slice(payload);
            return;
        }
        let mut bytes = Vec::with_capacity((st.end - at).min(4096).max(payload.len()));
        bytes.extend_from_slice(payload);
        self.record(Op::Upload { at, bytes });
    }

    #[inline]
    pub(super) fn record(&mut self, op: Op) {
        let Some(s) = self.samples.as_ref() else {
            return;
        };
        if !s.draws.is_empty() {
            self.flush_draws();
        }
        let s = self.samples.as_mut().unwrap();
        // Let expensive blits run in parallel with the native draw. Batch
        // small sprites to avoid waking every worker for individual glyphs.
        let immediate = match &op {
            Op::Present => true,
            Op::Sprite(sp) => {
                let [x0, y0, x1, y1] = sp.bounds;
                (x1 - x0) * (y1 - y0) >= 4096
            }
            _ => false,
        };
        if matches!(s.ops.last(), Some(Op::Upload { .. })) {
            s.flush_ops();
        }
        s.ops.push(op);
        if immediate || s.ops.len() >= 2048 {
            s.flush_ops();
        }
    }

    pub(super) fn flush_draws(&mut self) {
        let s = self.samples.as_mut().unwrap();
        s.flush_ops();
        let draws = std::mem::take(&mut s.draws);
        let work = Arc::new(Work::Triangles {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            plan: std::sync::OnceLock::new(),
            draws,
        });
        // Keep the native plane on the CPU while display workers build
        // and submit the shared Metal plan. EE readback never waits for a
        // display GPU fence. The native draw also handles non-Metal hosts.
        s.publish(work.clone());
        let Work::Triangles { draws, .. } = &*work else {
            unreachable!()
        };
        self.draw_cpu_list(draws);
    }

    fn draw_list(&mut self, work: &Work) {
        let Work::Triangles {
            draws,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            plan,
        } = work
        else {
            unreachable!()
        };
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            if let Some(batch) = self.metal_batch.take() {
                batch.finish(self);
            }
            plan.get_or_init(|| super::metal::Plan::new(self, draws))
                .execute(self, draws);
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        self.draw_cpu_list(draws);
    }

    pub(super) fn draw_cpu_list(&mut self, list: &[Deferred]) {
        let saved = (self.scissor, self.state.depth.test, self.state.depth.buffer);
        for d in list {
            self.scissor = d.scissor;
            self.state.depth.test[d.raster.ctx] = d.raster.test;
            self.state.depth.buffer[d.raster.ctx] = d.zbuf;
            (d.draw)(self, d.tri, &d.raster);
        }
        (self.scissor, self.state.depth.test, self.state.depth.buffer) = saved;
    }
}

fn render(
    mut gs: Graphics,
    input: Receiver<Arc<Work>>,
    output: SyncSender<Vec<u8>>,
) -> Result<(), String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        gs.metal_worker = true;
        unsafe extern "C" {
            fn revive_gs_sample_qos();
        }
        // SAFETY: affects only this presentation worker, never the caller.
        if !super::metal::enabled() {
            unsafe { revive_gs_sample_qos() };
        }
    }
    for batch in input {
        let Work::Ops(ops) = &*batch else {
            gs.draw_list(&batch);
            gs.check_metal()?;
            continue;
        };
        for op in ops {
            match *op {
                Op::Write(p, data, size) => gs.write(p, data, size)?,
                Op::Transfer {
                    upload,
                    pos,
                    extent,
                    direction,
                } => {
                    gs.flush_metal();
                    gs.state.upload = upload;
                    gs.trxpos = pos;
                    gs.state.extent = extent;
                    gs.register(0x53, direction)?;
                }
                Op::Upload { at, ref bytes } => {
                    gs.flush_metal();
                    let end = at + bytes.len();
                    gs.state.vram[at..end].copy_from_slice(bytes);
                    gs.state.cursor = end;
                }
                Op::Image(word) => {
                    gs.state.format = 2;
                    gs.remaining = 1;
                    gs.push(word)?;
                }
                Op::ReadImage => {
                    gs.read_image()?;
                }
                Op::Grow(end) => {
                    gs.flush_metal();
                    gs.state.vram.resize(end, 0);
                }
                Op::Line(ref line) => {
                    gs.flush_metal();
                    gs.draw_line(line);
                }
                Op::Sprite(ref sprite) => {
                    gs.flush_metal();
                    let ctx = sprite.raster.ctx;
                    gs.state.depth.test[ctx] = sprite.raster.test;
                    gs.state.depth.buffer[ctx] = sprite.zbuf;
                    gs.draw_sprite(**sprite);
                }
                Op::Present => {
                    gs.present();
                    gs.check_metal()?;
                    if output.send(gs.pixels.to_vec()).is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }
    gs.flush_metal();
    gs.check_metal()
}

fn interleave_row(dst: &mut [u8], a: &[u8], b: &[u8]) {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    let (dst, a, b) = {
        let (out, tail) = dst.as_chunks_mut::<96>();
        let (left, l) = a.as_chunks::<48>();
        let (right, r) = b.as_chunks::<48>();
        for ((pixels, x), y) in out.iter_mut().zip(left).zip(right) {
            // SAFETY: Only compiled on targets with NEON enabled.
            unsafe { super::neon::interleave(pixels, x, y) };
        }
        (tail, l, r)
    };
    for ((pixel, l), r) in dst
        .as_chunks_mut::<6>()
        .0
        .iter_mut()
        .zip(a.as_chunks::<3>().0)
        .zip(b.as_chunks::<3>().0)
    {
        pixel[..3].copy_from_slice(l);
        pixel[3..].copy_from_slice(r);
    }
}

pub(crate) struct Display2x {
    pub scale: RenderScale,
    outputs: Vec<Receiver<Vec<u8>>>,
    pending: bool,
    pub rgb: Vec<u8>,
    pub width: usize,
    pub generation: u64,
}

impl Display2x {
    pub(crate) fn start(native: &mut Graphics, scale: RenderScale) -> std::io::Result<Self> {
        let mut outputs = Vec::new();
        let feed = Feed::start()?;
        let mut samples = Samples::default();
        // Offsets in GS 12.4 fixed point, relative to the native sample.
        let offsets: &[_] = match scale {
            RenderScale::Horizontal2x => &[(-4, 0), (4, 0)],
            RenderScale::Double => &[(-4, -4), (4, -4), (-4, 4), (4, 4)],
            RenderScale::Native => unreachable!("native rendering uses no sample workers"),
        };
        for &offset in offsets {
            let mut gs = native.clone();
            gs.sample_offset = offset;
            let (send, input) = mpsc::sync_channel(128);
            let (output, recv) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("ps2-gs".into())
                .spawn(move || {
                    if let Err(e) = render(gs, input, output) {
                        eprintln!("PS2 2x rendering stopped: {e}");
                    }
                })?;
            samples.senders.push(send);
            outputs.push(recv);
        }
        native.samples = Some(Box::new(samples));
        native.feed = Some(feed);
        Ok(Self {
            scale,
            outputs,
            pending: false,
            rgb: Vec::new(),
            width: 0,
            generation: 0,
        })
    }

    // Retire the preceding presentation even on a repeated field. Keep
    // only one in flight so a worker never blocks sending a second image.
    pub(crate) fn field(&mut self, native: &mut Graphics, drawn: bool) -> Option<()> {
        self.collect(native)?;
        if drawn {
            native.record(Op::Present);
            self.pending = true;
        }
        Some(())
    }

    pub(crate) fn collect(&mut self, native: &mut Graphics) -> Option<()> {
        let feed = native.feed.as_mut()?;
        if feed.stale {
            // A reset or resize invalidates both visible and queued pixels.
            self.width = 0;
            feed.stale = false;
            if std::mem::take(&mut self.pending) {
                for output in &self.outputs {
                    output.recv().ok()?;
                }
            }
            return Some(());
        }
        if !std::mem::take(&mut self.pending) {
            return Some(());
        }
        let w = native.width;
        self.width = w * 2;
        let rows = self.outputs.len() / 2;
        self.rgb.resize(native.pixels.len() * 2 * rows, 0);
        for (row, pair) in self.outputs.as_chunks::<2>().0.iter().enumerate() {
            let left = pair[0].recv().ok()?;
            let right = pair[1].recv().ok()?;
            for ((dst, a), b) in self
                .rgb
                .chunks_exact_mut(w * 6)
                .skip(row)
                .step_by(rows)
                .zip(left.chunks_exact(w * 3))
                .zip(right.chunks_exact(w * 3))
            {
                interleave_row(dst, a, b);
            }
        }
        self.generation = self.generation.wrapping_add(1);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaving_preserves_rgb_order_and_short_rows() {
        for width in [1, 15, 16, 17, 31, 32, 513] {
            let a: Vec<_> = (0..width * 3).map(|i| i as u8).collect();
            let b: Vec<_> = a.iter().map(|c| !c).collect();
            let mut pixels = vec![0; width * 6];
            interleave_row(&mut pixels, &a, &b);
            for (x, rgb) in pixels.as_chunks::<6>().0.iter().enumerate() {
                assert_eq!(&rgb[..3], &a[x * 3..x * 3 + 3]);
                assert_eq!(&rgb[3..], &b[x * 3..x * 3 + 3]);
            }
        }
    }

    #[test]
    fn split_gif_packets_keep_native_and_sample_planes_in_order() {
        let tag = (0xf412u128 << 64) | (3 << 60) | (3 << 47) | (1 << 46) | 4;
        let mut words = vec![tag];
        for (x, y, adc) in [(0, 0, 0), (160, 0, 0), (0, 160, 0), (80, 80, 1)] {
            words.extend([
                1u128 << 90,
                (128 << 96) | (170 << 64) | (12 << 32) | 233,
                x | (y << 32) | (0xabc123 << 68) | (0x92 << 100) | (adc << 111),
            ]);
        }
        // Follow the strip with a sprite and a linear transfer spanning two qwords.
        words.extend([
            (14 << 64) | (1 << 60) | 7,
            6,
            (1 << 64) | 0x80402010,
            (5 << 64) | (16 << 16) | 16,
            (5 << 64) | (32 << 16) | 32,
            (0x50 << 64) | (1 << 32),
            (0x52 << 64) | (1 << 32) | 7,
            (0x53 << 64),
            (2 << 58) | 2,
            0x12345678,
            0x99887766,
        ]);
        let mut native = Graphics::new();
        let mut display = Display2x::start(&mut native, RenderScale::Double).unwrap();
        let mut reference = Graphics::new();
        for word in &words {
            native.begin_slice();
            native.push(*word).unwrap();
            native.end_batch().unwrap();
            reference.push(*word).unwrap();
        }
        assert_eq!(reference.pixels, native.pixels);
        assert_eq!(reference.state.vram, native.state.vram);
        assert!(native.strip.is_empty());
        assert_ne!(&native.pixels[..3], &[0; 3]);
        display.field(&mut native, true).unwrap();
        display.collect(&mut native).unwrap();
        for (i, offset) in [(-4, -4), (4, -4), (-4, 4), (4, 4)].into_iter().enumerate() {
            let mut plane = Graphics::new();
            plane.sample_offset = offset;
            for word in &words {
                plane.push(*word).unwrap();
            }
            for (j, expected) in plane.pixels.chunks_exact(3).enumerate() {
                let x = 2 * (j % plane.width) + i % 2;
                let y = 2 * (j / plane.width) + i / 2;
                let at = 3 * (y * display.width + x);
                assert_eq!(&display.rgb[at..at + 3], expected);
            }
        }
    }

    #[test]
    fn image2_after_completed_upload_consumes_payload_before_next_tag() {
        let mut gs = Graphics::new();
        let ad = (14u128 << 64) | (1 << 60);
        // Complete a 256x256 PSMT8 transfer with a tightly packed payload.
        gs.consume_gif(&[
            ad | 3,
            (0x50 << 64) | 0x1304360000000000,
            (0x52 << 64) | (256 << 32) | 256,
            0x53 << 64,
            (2 << 58) | 4096,
        ])
        .unwrap();
        gs.consume_gif(&vec![u128::MAX; 4096]).unwrap();
        assert_eq!((gs.state.cursor, gs.state.end), (0x370000, 0x370000));
        let before = gs.state.vram.clone();
        // NLOOP=6. The nonzero NREG and register list don't affect IMAGE length.
        gs.consume_gif(&[0x000000003f8000003f80000000008006, ad | 1, 0x61 << 64])
            .unwrap();
        assert_eq!(gs.remaining, 4);
        assert_eq!(gs.csr & 2, 0);
        gs.consume_gif(&[0, 0, 0, 0, ad | 1, 0x61 << 64]).unwrap();
        assert_eq!(gs.remaining, 0);
        assert_eq!(gs.csr & 2, 2);
        assert_eq!(gs.state.cursor, 0x370000);
        assert!(gs.state.vram == before);
    }

    #[test]
    fn image2_uploads_partial_words_and_ignores_excess_data() {
        for format in [2u128, 3] {
            let mut gs = Graphics::new();
            gs.register(0x50, 0).unwrap();
            gs.register(0x52, (1 << 32) | 5).unwrap();
            gs.register(0x53, 0).unwrap();
            gs.push((format << 58) | 2).unwrap();
            gs.push(u128::MAX).unwrap();
            gs.push(0x44332211).unwrap();
            gs.push((format << 58) | 1).unwrap();
            gs.push(u128::MAX).unwrap();
            gs.finish().unwrap();
            assert_eq!(&gs.state.vram[..16], &[255; 16]);
            assert_eq!(&gs.state.vram[16..], &[0x11, 0x22, 0x33, 0x44]);
            assert_eq!(gs.state.cursor, 20);
        }
    }

    #[test]
    fn native_image_batches_match_word_uploads_across_packet_boundaries() {
        let ad = (14u128 << 64) | (1 << 60);
        // Both tight and padded PSMT8 rows, plus a partial final PSMCT32 word.
        for (format, width, height, words) in [(0x13, 64, 2, 8), (0x13, 19, 3, 4), (0, 9, 1, 3)] {
            let mut packet = vec![
                ad | 3,
                (0x50 << 64) | (format << 56) | (1 << 48),
                (0x52 << 64) | (height << 32) | width,
                0x53 << 64,
                (2 << 58) | (words + 1),
            ];
            packet.extend((0..words).map(|i| u128::MAX / 0xff * (i + 1)));
            packet.extend([u128::MAX, ad | 1, 0x61 << 64]);
            let mut serial = Graphics::new();
            for &word in &packet {
                serial.push(word).unwrap();
            }
            for split in 4..packet.len() {
                let mut native = Graphics::new();
                native.consume_gif(&packet[..split]).unwrap();
                native.consume_gif(&packet[split..]).unwrap();
                assert!(native.state.vram == serial.state.vram);
                assert_eq!(native.state.cursor, serial.state.cursor);
                assert_eq!(native.remaining, 0);
                assert_eq!(native.csr & 2, 2);
            }
        }
    }

    #[test]
    fn strided_indexed_batches_preserve_gaps_and_resume_mid_row() {
        let ad = (14u128 << 64) | (1 << 60);
        for width in [3usize, 17, 65, 127] {
            let mut gs = Graphics::new();
            let height = 19;
            let stride = 128;
            let start = 256 + 2 * stride + 1;
            let len = width * height;
            let mut expected = vec![0x5a; start + height * stride];
            gs.state.vram.resize(expected.len(), 0x5a);
            gs.consume_gif(&[
                ad | 4,
                (0x50 << 64) | (0x13 << 56) | (2 << 48) | (1 << 32),
                (0x51 << 64) | (2 << 48) | (1 << 32),
                (0x52 << 64) | ((height as u128) << 32) | width as u128,
                0x53 << 64,
                (2 << 58) | 2,
            ])
            .unwrap();
            #[cfg(target_endian = "little")]
            assert!(gs.can_copy_upload());
            let words = len.div_ceil(16);
            let payload: Vec<_> = (0..words)
                .map(|i| u128::from_le_bytes(std::array::from_fn(|j| (16 * i + j) as u8)))
                .collect();
            gs.consume_gif(&payload[..2]).unwrap();
            assert_eq!(gs.state.cursor, start + 32);
            // Continue under IMAGE2 and split the input again within its payload.
            gs.consume_gif(&[(3 << 58) | (words - 1) as u128, payload[2]])
                .unwrap();
            let mut tail = payload[3..].to_vec();
            tail.extend([u128::MAX, ad | 1, 0x61 << 64]);
            gs.consume_gif(&tail).unwrap();
            for i in 0..len {
                expected[start + i / width * stride + i % width] = i as u8;
            }
            assert_eq!(&gs.state.vram[..], &expected);
            assert_eq!(gs.state.cursor, start + len);
            assert_eq!(gs.remaining, 0);
            assert_eq!(gs.csr & 2, 2);
        }
    }

    #[test]
    fn strided_indexed_uploads_keep_image_words_for_sample_workers() {
        let mut gs = Graphics::new();
        gs.samples = Some(Box::default());
        gs.register(0x50, (0x13 << 56) | (1 << 48)).unwrap();
        gs.register(0x52, (2 << 32) | 11).unwrap();
        gs.register(0x53, 0).unwrap();
        let first = u128::from_le_bytes([1; 16]);
        let second = u128::from_le_bytes([2; 16]);
        gs.consume_gif(&[(2 << 58) | 2, first, second]).unwrap();
        assert!(matches!(
            gs.samples.as_ref().unwrap().ops.as_slice(),
            [.., Op::Image(a), Op::Image(b)] if *a == first && *b == second
        ));
        assert_eq!(&gs.state.vram[11..64], &[0; 53]);
        assert_eq!(&gs.state.vram[64..75], &[1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2]);
        assert_eq!(gs.state.cursor, 22);
    }

    #[test]
    fn indexed_image_batches_skip_padding_and_resume_at_next_tag() {
        let mut gs = Graphics::new();
        gs.samples = Some(Box::default());
        let ad = (14u128 << 64) | (1 << 60);
        gs.consume_gif(&[
            ad | 3,
            (0x50 << 64) | (0x13 << 56) | (1 << 48),
            (0x52 << 64) | (1 << 32) | 67,
            0x53 << 64,
            (2 << 58) | 6,
        ])
        .unwrap();
        gs.consume_gif(&[1, 2, 3]).unwrap();
        gs.consume_gif(&[4, 0x00cc_bbaa, u128::MAX, ad | 1, 0x61 << 64])
            .unwrap();
        assert_eq!(gs.remaining, 0);
        assert_eq!(gs.csr & 2, 2);
        assert_eq!(&gs.state.vram[64..67], &[0xaa, 0xbb, 0xcc]);
        let Some(Op::Upload { at, bytes }) = gs.samples.as_ref().unwrap().ops.last() else {
            panic!("expected contiguous indexed upload");
        };
        assert_eq!(*at, 0);
        assert_eq!(&bytes[..], &gs.state.vram[..67]);
    }

    #[test]
    fn shared_upload_is_visible_before_a_sprite_and_after_a_reset() {
        let mut gs = Graphics::new();
        let mut display = Display2x::start(&mut gs, RenderScale::Horizontal2x).unwrap();
        for red in [49u128, 123] {
            gs.write(0x12001000, 512, 8).unwrap();
            gs.begin_slice();
            let ad = (14u128 << 64) | (1 << 60);
            gs.push_gif_words(&[
                ad | 3,
                (0x50 << 64) | (1 << 32),
                (0x52 << 64) | (1 << 32) | 7,
                0x53 << 64,
                (2 << 58) | 2,
                0,
                red | 0x80000000,
                ad | 7,
                0x116,
                (6 << 64) | (1 << 14) | (3 << 26) | (1 << 34) | 1,
                (1 << 64) | 0x80808080,
                (3 << 64) | 64,
                5 << 64,
                (3 << 64) | 80 | (16 << 16),
                (5 << 64) | (16 << 16) | 16,
            ])
            .unwrap();
            gs.end_batch().unwrap();
            assert_eq!(gs.pixels[0], red as u8);
            display.field(&mut gs, true).unwrap();
            display.collect(&mut gs).unwrap();
            assert_eq!(&display.rgb[..6], &[red as u8, 0, 0, red as u8, 0, 0]);
        }
    }

    #[test]
    fn white_fogcol_does_not_stop_native_or_sample_workers() {
        let mut gs = Graphics::new();
        let mut display = Display2x::start(&mut gs, RenderScale::Double).unwrap();
        gs.begin_slice();
        let ad = (14u128 << 64) | (1 << 60);
        for word in [
            ad | 5,
            (0x3d << 64) | 0x00ff_ffff,
            6, // SPRITE with fog disabled
            (1 << 64) | 0x8040_2010,
            5 << 64,
            (5 << 64) | (16 << 16) | 16,
        ] {
            gs.push(word).unwrap();
        }
        gs.end_batch().unwrap();
        assert_eq!(&gs.pixels[..3], &[16, 32, 64]);
        display.field(&mut gs, true).unwrap();
        assert_eq!(display.width, 0);
        display.field(&mut gs, false).unwrap();
        for at in [0, 3, display.width * 3, display.width * 3 + 3] {
            assert_eq!(&display.rgb[at..at + 3], &[16, 32, 64]);
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn native_dma_only_appends_complete_runs_to_an_active_batch() {
        let mut gs = Graphics::new();
        let tag = (14u128 << 64) | (1 << 60) | 1;
        let finish = 0x61u128 << 64;
        let pair = [tag.to_le_bytes(), finish.to_le_bytes()];
        assert!(!gs.try_queue_gif_dma(&pair));
        gs.feed = Some(Feed::start().unwrap());
        gs.begin_slice();
        assert!(!gs.try_queue_gif_dma(&pair));
        gs.push(0).unwrap();
        assert!(gs.try_queue_gif_dma(&pair));
        assert_eq!(gs.feed.as_ref().unwrap().pending, [0, tag, finish]);

        // Filling the batch can fail on submission. Leave both words
        // to the caller, including when only the tag would fit.
        gs.push_gif_words(&vec![0; BATCH_SIZE - 5]).unwrap();
        for free in [2, 1] {
            assert!(!gs.try_queue_gif_dma(&pair));
            assert_eq!(gs.feed.as_ref().unwrap().pending.len(), BATCH_SIZE - free);
            gs.push(0).unwrap();
        }
        gs.end_batch().unwrap();
        assert_eq!(gs.read(0x1200_1000, 4).unwrap() & 2, 2);
    }

    #[test]
    fn native_bulk_words_preserve_partial_packets_across_batches() {
        let mut gs = Graphics::new();
        gs.feed = Some(Feed::start().unwrap());
        gs.begin_slice();
        let tag = (14u128 << 64) | (1 << 60) | 1;
        gs.push(tag).unwrap();
        let mut words = vec![0; BATCH_SIZE * 2];
        words[0] = 0x61 << 64;
        words[BATCH_SIZE - 2] = tag;
        words[BATCH_SIZE - 1] = 0x61 << 64;
        words[BATCH_SIZE * 2 - 1] = tag;
        gs.push_gif_words(&words).unwrap();
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 2, 2);
        gs.write(0x12001000, 2, 4).unwrap();
        gs.push_gif_words(&[0x61 << 64]).unwrap();
        gs.end_batch().unwrap();
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 2, 2);
    }

    #[test]
    fn native_gs_keeps_fifo_order_across_batches_and_reset() {
        let mut gs = Graphics::new();
        let _display = Display2x::start(&mut gs, RenderScale::Double).unwrap();
        gs.begin_slice();
        for _ in 0..BATCH_SIZE - 1 {
            gs.push(0).unwrap();
        }
        // Split a FINISH packet between a full batch and the final partial one.
        let tag = (14u128 << 64) | (1 << 60) | 1;
        gs.push(tag).unwrap();
        gs.push(0x61 << 64).unwrap();
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 2, 2);
        gs.write(0x12001000, 2, 4).unwrap();
        gs.push(tag).unwrap();
        gs.reset_fifo().unwrap();
        gs.finish().unwrap();
        gs.end_batch().unwrap();
        assert_eq!(gs.read(0x12001000, 4).unwrap() & 2, 0);
    }

    #[test]
    fn sprite_clears_cover_all_samples_and_filtered_textures_use_subpixels() {
        let mut gs = Graphics::new();
        gs.state.vram = vec![0, 0, 0, 128, 192, 0, 0, 128].into();
        gs.register(1, 0x80808080).unwrap();
        gs.register(6, (1 << 26) | (1 << 14)).unwrap();
        gs.register(0x14, 32).unwrap();
        gs.prim(0x116).unwrap();
        gs.state.uv0 = (16, 8);
        gs.state.uv = (32, 8);
        for (dx, expected) in [(-4, 48), (4, 144)] {
            gs.sample_offset = (dx, -4);
            gs.rectangle(0, 0, 16, 16, 0);
            assert_eq!(&gs.pixels[..3], &[expected, 0, 0]);
        }
        gs.prim(6).unwrap();
        gs.color = [42; 3];
        gs.sample_offset = (-4, -4);
        gs.rectangle(0, 0, 16, 16, 0);
        assert_eq!(&gs.pixels[..6], &[42, 42, 42, 0, 0, 0]);
    }
}
