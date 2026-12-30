//! Only the mixer can change the voice envelopes and reverb delay lines
//! between SPU register accesses. Keep AutoDMA, sample times and IRQs on the
//! IOP and send the sampled stereo inputs, in order, to a single mixer.
use super::{Sound, Spu, Voices};
use std::sync::mpsc::{self, Receiver, SyncSender};

const BLOCK: usize = 64;

#[derive(Default)]
struct Mix {
    voices: Voices,
    spu: Spu,
    volumes: [u16; 8],
    pcm: Vec<[i16; 2]>,
}

impl Mix {
    fn run(&mut self) {
        for pair in &mut self.pcm {
            let voices = self.voices.mix(&mut self.spu, &self.volumes);
            add(pair, voices);
        }
    }
}

fn add(pair: &mut [i16; 2], voices: [i32; 2]) {
    for (pcm, voice) in pair.iter_mut().zip(voices) {
        *pcm = (i32::from(*pcm) + voice).clamp(-32768, 32767) as i16;
    }
}

pub(super) struct Mixer {
    tx: SyncSender<Box<Mix>>,
    rx: Receiver<Box<Mix>>,
    spare: Option<Box<Mix>>,
    next: Vec<[i16; 2]>,
}

impl Mixer {
    pub(super) fn start() -> std::io::Result<Self> {
        let (tx, input) = mpsc::sync_channel::<Box<Mix>>(1);
        let (out, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("ps2-spu2".into())
            .spawn(move || {
                for mut mix in input {
                    mix.run();
                    if out.send(mix).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            tx,
            rx,
            spare: Some(Box::default()),
            next: Vec::with_capacity(BLOCK),
        })
    }

    fn collect(&mut self, samples: &mut Vec<i16>, muted: bool) -> Box<Mix> {
        if let Some(spare) = self.spare.take() {
            return spare;
        }
        let mut mix = self.rx.recv().expect("SPU2 mixer disconnected");
        if !muted {
            let len = mix.pcm.len().min((96000 - samples.len()) / 2);
            samples.extend_from_slice(mix.pcm[..len].as_flattened());
        }
        mix.pcm.clear();
        mix
    }
}

impl Sound {
    pub(crate) fn enable_worker(&mut self) {
        if self.mixer.is_none() {
            self.mixer = Mixer::start().ok();
        }
    }

    pub(super) fn mix_sample(&mut self, mut pair: [i16; 2]) {
        if let Some(worker) = &mut self.mixer {
            worker.next.push(pair);
            if worker.next.len() == BLOCK {
                let first = worker.spare.is_some();
                let mut mix = worker.collect(&mut self.samples, self.muted);
                if first {
                    std::mem::swap(&mut mix.voices, &mut self.voices);
                    std::mem::swap(&mut mix.spu.ram, &mut self.spu.ram);
                    // The IOP still reads AutoDMA gains and channel enables.
                    mix.spu.regs.clone_from(&self.spu.regs);
                    mix.volumes = self.volumes;
                }
                std::mem::swap(&mut mix.pcm, &mut worker.next);
                worker.tx.send(mix).expect("SPU2 mixer disconnected");
            }
        } else {
            let voices = self.voices.mix(&mut self.spu, &self.volumes);
            add(&mut pair, voices);
            if !self.muted && self.samples.len() < 96000 {
                self.samples.extend(pair);
            }
        }
    }

    // A partial block is cheaper to finish locally. Restore the exact sample
    // boundary before register reads, RAM transfers and host observations.
    pub(crate) fn sync_mixer(&mut self) {
        let Some(worker) = &mut self.mixer else {
            return;
        };
        if worker.spare.is_none() {
            let mut mix = worker.collect(&mut self.samples, self.muted);
            std::mem::swap(&mut self.voices, &mut mix.voices);
            std::mem::swap(&mut self.spu.ram, &mut mix.spu.ram);
            std::mem::swap(&mut self.spu.regs, &mut mix.spu.regs);
            worker.spare = Some(mix);
        }
        for mut pair in worker.next.drain(..) {
            let voices = self.voices.mix(&mut self.spu, &self.volumes);
            add(&mut pair, voices);
            if !self.muted && self.samples.len() < 96000 {
                self.samples.extend(pair);
            }
        }
    }
}
