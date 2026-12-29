//! A 2x1 or 2x2 sample grid, with independent color and Z for each sample.
//! Only the native GS handles guest readback and save states. Workers consume
//! the same ordered GIF stream while the EE continues to run.
use super::Graphics;
use crate::RenderScale;
use std::sync::{
    Arc,
    mpsc::{self, Receiver, SyncSender},
};

#[derive(Clone, Copy)]
pub(super) enum Command {
    Gif(u128),
    Vertex {
        stq: [u32; 3],
        rgba: [u8; 4],
        xyz: u64,
        kick: bool,
    },
    Write(u32, u64, usize),
    ReadImage,
    ResetFifo,
    Present,
}

type Batch = Arc<Vec<Command>>;
const BATCH_SIZE: usize = 2048;
// A large filtered primitive can keep the native worker busy while
// the EE submits a burst of GIF packets. Allow up to 16 MiB of command
// payload per queue. Workers share batches by Arc. Native readback and
// field boundaries still fence the native queue.
const QUEUE_BATCHES: usize = 256;

// Each native job owns the complete GS while the EE continues. A barrier
// returns ownership without copying VRAM or depth. No worker owns its sender.
enum Job {
    Start(Box<Graphics>),
    Draw(Batch),
    Sync(mpsc::Sender<(Box<Graphics>, Result<(), String>)>),
}

// Track only packet boundaries in the producer. Leave tag validation,
// register latches and all errors to the GS workers. An in-flight packet
// from a snapshot or synchronous transfer stays raw until the next fence.
#[derive(Clone, Copy, Default)]
struct Packets {
    words: usize,
    vertices: bool,
}

impl Packets {
    fn append(&mut self, pending: &mut Vec<Command>, word: u128) {
        if self.words == 0 {
            let loops = word as usize & 0x7fff;
            let n = (word >> 60) as usize & 15;
            let registers = loops * if n == 0 { 16 } else { n };
            let format = word >> 58 & 3;
            self.words = match format {
                0 => registers,
                1 => registers.div_ceil(2),
                _ => loops,
            };
            // PACKED ST, RGBAQ, XYZF2. Ignore unused register selectors.
            self.vertices = format == 0 && n == 3 && (word >> 64) & 0xfff == 0x412;
        } else {
            self.words -= 1;
            if self.vertices
                && self.words.is_multiple_of(3)
                && let [.., Command::Gif(st), Command::Gif(color)] = pending.as_slice()
            {
                // If the triple crosses a batch boundary, fewer than two
                // words remain here and both batches use the raw path.
                let (xyz, kick) = super::packed_xyz(word, 4);
                let cmd = Command::Vertex {
                    stq: super::packed_stq(*st),
                    rgba: super::packed_rgba(*color),
                    xyz,
                    kick,
                };
                pending.truncate(pending.len() - 2);
                pending.push(cmd);
                return;
            }
        }
        pending.push(Command::Gif(word));
    }
}

impl Graphics {
    fn draw_command(&mut self, cmd: Command) -> Result<(), String> {
        match cmd {
            Command::Gif(word) => self.push(word),
            Command::Vertex {
                stq,
                rgba,
                xyz,
                kick,
            } => {
                self.stq = stq;
                self.color = [rgba[0], rgba[1], rgba[2]];
                self.state.alpha = rgba[3];
                self.register(if kick { 4 } else { 12 }, xyz)?;
                self.remaining -= 1;
                Ok(())
            }
            _ => unreachable!("only GIF data is asynchronous"),
        }?;
        self.check_metal()
    }
}

fn native_worker(input: Receiver<Job>) {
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
                        result = batch.iter().try_for_each(|&cmd| gs.draw_command(cmd));
                    }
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

#[derive(Clone)]
pub(crate) struct Feed {
    senders: Vec<SyncSender<Batch>>,
    pending: Vec<Command>,
    pub(crate) stale: bool,
    native: SyncSender<Job>,
    pub(super) batching: bool,
    busy: bool,
    packets: Option<Packets>,
}

impl Feed {
    pub(crate) fn start() -> std::io::Result<Self> {
        let (native_tx, input) = mpsc::sync_channel(QUEUE_BATCHES);
        std::thread::Builder::new()
            .name("ps2-gs-native".into())
            .spawn(move || native_worker(input))?;
        Ok(Self {
            senders: Vec::new(),
            pending: Vec::with_capacity(BATCH_SIZE),
            stale: false,
            native: native_tx,
            batching: false,
            busy: false,
            packets: None,
        })
    }

    fn flush(&mut self) -> Batch {
        let batch = Arc::new(std::mem::replace(
            &mut self.pending,
            Vec::with_capacity(BATCH_SIZE),
        ));
        for sender in &self.senders {
            let _ = sender.send(Arc::clone(&batch));
        }
        batch
    }

    fn submit_gif(&mut self) -> Result<(), String> {
        let batch = self.flush();
        self.native
            .send(Job::Draw(batch))
            .map_err(|_| DISCONNECTED.into())
    }

    pub(super) fn record(&mut self, cmd: Command) {
        // Synchronous commands already executed on the native GS.
        if self.senders.is_empty() {
            return;
        }
        self.pending.push(cmd);
        if self.pending.len() == BATCH_SIZE || matches!(cmd, Command::Present) {
            self.flush();
        }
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
        // boundaries. The first word and 2x packet decoding use push().
        if let Some(feed) = self
            .feed
            .as_mut()
            .filter(|f| f.batching && f.busy && f.senders.is_empty())
        {
            let mut rest = words;
            while !rest.is_empty() {
                let n = rest.len().min(BATCH_SIZE - feed.pending.len());
                feed.pending
                    .extend(rest[..n].iter().copied().map(Command::Gif));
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

    pub(super) fn queue_gif(&mut self, word: u128) -> Result<(), String> {
        let feed = self.feed.as_mut().unwrap();
        if !feed.busy {
            // Flush earlier synchronous commands to the sample workers only.
            if !feed.pending.is_empty() {
                feed.flush();
            }
            // Only these registers are observed by the EE between fences.
            // GIF commands cannot change them. MMIO stays synchronous.
            feed.busy = true;
            feed.packets = (self.remaining == 0 && !feed.senders.is_empty()).then(Packets::default);
            let mut shell = Self::empty();
            shell.busdir = self.busdir;
            shell.frames = self.frames;
            shell.field_ticks = self.field_ticks;
            shell.feed = self.feed.take();
            let gs = Box::new(std::mem::replace(self, shell));
            let feed = self.feed.as_ref().unwrap();
            feed.native.send(Job::Start(gs)).map_err(|_| DISCONNECTED)?;
        }
        let feed = self.feed.as_mut().unwrap();
        if let Some(packets) = &mut feed.packets {
            packets.append(&mut feed.pending, word);
        } else {
            feed.pending.push(Command::Gif(word));
        }
        if feed.pending.len() == BATCH_SIZE {
            feed.submit_gif()?;
        }
        Ok(())
    }

    fn check_metal(&self) -> Result<(), String> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.metal_fault {
            return Err("Metal GS command failed".into());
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

fn render(
    mut gs: Graphics,
    input: Receiver<Batch>,
    output: SyncSender<Vec<u8>>,
) -> Result<(), String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        gs.metal_worker = true;
    }
    for batch in input {
        for &cmd in batch.iter() {
            match cmd {
                Command::Gif(_) | Command::Vertex { .. } => gs.draw_command(cmd)?,
                Command::Write(p, data, size) => gs.write(p, data, size)?,
                Command::ReadImage => {
                    gs.read_image()?;
                }
                Command::ResetFifo => gs.reset_fifo()?,
                Command::Present => {
                    gs.present();
                    gs.check_metal()?;
                    if output.send(gs.pixels.to_vec()).is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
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
        let mut feed = Feed::start()?;
        // Offsets in GS 12.4 fixed point, relative to the native sample.
        let offsets: &[_] = match scale {
            RenderScale::Horizontal2x => &[(-4, 0), (4, 0)],
            RenderScale::Double => &[(-4, -4), (4, -4), (-4, 4), (4, 4)],
            RenderScale::Native => unreachable!("native rendering uses no sample workers"),
        };
        for &offset in offsets {
            let mut gs = native.clone();
            gs.sample_offset = offset;
            let (send, input) = mpsc::sync_channel(QUEUE_BATCHES);
            let (output, recv) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("ps2-gs".into())
                .spawn(move || {
                    if let Err(e) = render(gs, input, output) {
                        eprintln!("PS2 2x rendering stopped: {e}");
                    }
                })?;
            feed.senders.push(send);
            outputs.push(recv);
        }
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
            native.record(Command::Present);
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
    fn shared_vertices_match_raw_gif_at_every_batch_split() {
        let tag = (0xf412u128 << 64) | (3 << 60) | (3 << 47) | (1 << 46) | 4;
        let mut words = vec![
            // An odd REGLIST consumes two words. Ignore its unused half.
            (0xfffu128 << 64) | (3 << 60) | (1 << 58) | 1,
            tag,
            tag,
            tag,
        ];
        for (x, y, adc) in [(0, 0, 0), (160, 0, 0), (0, 160, 0), (80, 80, 1)] {
            words.extend([
                0x1234_5678_9abc_def0_7654_3210,
                (128 << 96) | (170 << 64) | (12 << 32) | 233,
                x | (y << 32) | (0xabc123 << 68) | (0x92 << 100) | (adc << 111),
            ]);
        }
        let mut raw = Graphics::new();
        for &word in &words {
            raw.push(word).unwrap();
        }
        for split in 0..=words.len() {
            let mut gs = Graphics::new();
            let mut packets = Packets::default();
            let mut vertices = 0;
            for chunk in [&words[..split], &words[split..]] {
                let mut batch = Vec::new();
                for &word in chunk {
                    packets.append(&mut batch, word);
                }
                for cmd in batch {
                    vertices += usize::from(matches!(cmd, Command::Vertex { .. }));
                    gs.draw_command(cmd).unwrap();
                }
            }
            assert!(vertices >= 3);
            gs.finish().unwrap();
            assert_eq!(gs.state.index, 0);
            assert_eq!(gs.pixels, raw.pixels);
            assert_eq!(gs.stq, raw.stq);
            assert_eq!(gs.color, raw.color);
            assert_eq!(gs.state.alpha, raw.state.alpha);
            assert_eq!(gs.strip[0].z, raw.strip[0].z);
            assert_eq!(gs.strip[0].z, 0xabc123);
            assert_eq!(gs.strip[0].fog, 0x92);
            assert_eq!(gs.state.fog, raw.state.fog);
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
