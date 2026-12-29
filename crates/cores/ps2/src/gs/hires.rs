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

#[derive(Clone, Default)]
pub(crate) struct Feed {
    senders: Vec<SyncSender<Batch>>,
    pending: Vec<Command>,
    pub(crate) stale: bool,
}

impl Feed {
    pub(super) fn record(&mut self, cmd: Command) {
        if let Command::Write(p, data, _) = cmd {
            self.stale |=
                (p == 0x12001000 && data & 512 != 0) || matches!(p, 0x12000080 | 0x120000a0);
        }
        self.pending.push(cmd);
        if self.pending.len() == BATCH_SIZE || matches!(cmd, Command::Present) {
            let batch = Arc::new(std::mem::replace(
                &mut self.pending,
                Vec::with_capacity(BATCH_SIZE),
            ));
            for sender in &self.senders {
                // A disconnected worker is handled at the next scanout.
                let _ = sender.send(Arc::clone(&batch));
            }
        }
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
                Command::ResetFifo => gs.reset_fifo(),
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

pub(crate) struct Display2x {
    outputs: Vec<Receiver<Vec<u8>>>,
    pub rgb: Vec<u8>,
    pub width: usize,
    pub generation: u64,
}

impl Display2x {
    pub(crate) fn start(native: &mut Graphics) -> std::io::Result<Self> {
        let mut outputs = Vec::new();
        let mut feed = Feed::default();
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
        }
        self.generation = self.generation.wrapping_add(1);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
