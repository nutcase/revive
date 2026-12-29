//! A 2x2 sample grid, with independent color and Z for each sample.
//! Only the native GS handles guest readback and save states. Workers consume
//! the same ordered GIF stream while the EE continues to run.
use super::Graphics;
use std::sync::{
    Arc,
    mpsc::{self, Receiver, SyncSender},
};

#[derive(Clone, Copy)]
pub(super) enum Command {
    Gif(u128),
    Write(u32, u64, usize),
    ReadImage,
    ResetFifo,
    Present,
}

type Batch = Arc<Vec<Command>>;
const BATCH_SIZE: usize = 2048;
// Let the EE finish bursts of GIF DMA while workers process a large
// primitive. The shared queue holds at most 2 MiB of command payload.
const QUEUE_BATCHES: usize = 32;

// Each native job owns the complete GS while the EE continues. A barrier
// returns ownership without copying VRAM or depth. No worker owns its sender.
enum Job {
    Start(Box<Graphics>),
    Draw(Batch),
    Sync(mpsc::Sender<(Box<Graphics>, Result<(), String>)>),
}

fn native_worker(input: Receiver<Job>) {
    while let Ok(Job::Start(mut gs)) = input.recv() {
        let mut result = Ok(());
        for job in &input {
            match job {
                Job::Draw(batch) => {
                    // Preserve the first error and return the actual GS even
                    // on failure. Later commands cannot retire past the fault.
                    if result.is_ok() {
                        result = batch.iter().try_for_each(|&cmd| match cmd {
                            Command::Gif(word) => gs.push(word),
                            _ => unreachable!("only GIF data is asynchronous"),
                        });
                    }
                }
                Job::Sync(reply) => {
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
        feed.pending.push(Command::Gif(word));
        if feed.pending.len() == BATCH_SIZE {
            feed.submit_gif()?;
        }
        Ok(())
    }

    pub(crate) fn sync_native(&mut self) -> Result<(), String> {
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
    for batch in input {
        for &cmd in batch.iter() {
            match cmd {
                Command::Gif(word) => gs.push(word)?,
                Command::Write(p, data, size) => gs.write(p, data, size)?,
                Command::ReadImage => {
                    gs.read_image()?;
                }
                Command::ResetFifo => gs.reset_fifo()?,
                Command::Present => {
                    gs.present();
                    if output.send(gs.pixels.clone()).is_err() {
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
    outputs: Vec<Receiver<Vec<u8>>>,
    pub rgb: Vec<u8>,
    pub width: usize,
    pub generation: u64,
}

impl Display2x {
    pub(crate) fn start(native: &mut Graphics) -> std::io::Result<Self> {
        let mut outputs = Vec::new();
        let mut feed = Feed::start()?;
        // Offsets in GS 12.4 fixed point, relative to the native sample.
        for offset in [(-4, -4), (4, -4), (-4, 4), (4, 4)] {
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
            outputs,
            rgb: Vec::new(),
            width: 0,
            generation: 0,
        })
    }

    pub(crate) fn finish(&mut self, native: &mut Graphics) -> Option<()> {
        native.record(Command::Present);
        native.feed.as_mut()?.stale = false;
        let w = native.width;
        self.width = w * 2;
        self.rgb.resize(native.pixels.len() * 4, 0);
        for (row, pair) in self.outputs.as_chunks::<2>().0.iter().enumerate() {
            let left = pair[0].recv().ok()?;
            let right = pair[1].recv().ok()?;
            for ((dst, a), b) in self
                .rgb
                .chunks_exact_mut(w * 6)
                .skip(row)
                .step_by(2)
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
    fn native_gs_keeps_fifo_order_across_batches_and_reset() {
        let mut gs = Graphics::new();
        let _display = Display2x::start(&mut gs).unwrap();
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
        gs.state.vram = vec![0, 0, 0, 128, 192, 0, 0, 128];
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
