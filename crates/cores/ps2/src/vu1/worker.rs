//! Run VU1 microprograms on their own thread, in VIF1 order.
//! The worker owns the vector state and both VU1 memories until reclaimed,
//! so unpacks travel through the same queue as the programs reading them.
//! GIF output waits here for its turn. Later PATH2 and PATH3 words queue
//! behind it, and the GS receives exactly the synchronous sequence.
use super::Vu1;
use crate::{gs::Graphics, io::VifSetup};
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};

const MEMORY: usize = 16384;
// Absorb bursts of short microprograms without blocking the EE before
// it can forward completed packets to the GS. Bound spare buffers separately.
const QUEUED_JOBS: usize = 1024;
const RECYCLED_BUFFERS: usize = 256;
const QUEUED_WRITES: usize = 2048;
// Allow two 64K-word DMA bursts behind a slow microprogram. Count both
// deferred words and programs toward the backpressure threshold.
const QUEUED_OUTPUT: usize = 128 * 1024;
const DISCONNECTED: &str = "VU1 worker disconnected";

type Output = Result<Vec<u128>, String>;

struct Unit {
    vu: Vu1,
    micro: Vec<u8>,
    data: Vec<u8>,
}

enum Write {
    Word {
        micro: bool,
        at: u16,
        word: u32,
    },
    Vector {
        at: u16,
        bytes: [u8; 16],
    },
    Split {
        at: u16,
        next: u16,
        bytes: [u8; 16],
    },
    Packed {
        format: u8,
        offsets: [u16; 4],
        bytes: [u8; 16],
    },
}

impl Unit {
    fn apply(&mut self, writes: &[Write], blocks: &mut super::Blocks) {
        for write in writes {
            match *write {
                Write::Word { micro, at, word } => {
                    let dst = if micro {
                        if self.micro[at as usize..at as usize + 4] != word.to_le_bytes() {
                            blocks.invalidate();
                        }
                        &mut self.micro
                    } else {
                        &mut self.data
                    };
                    let at = usize::from(at);
                    dst[at..at + 4].copy_from_slice(&word.to_le_bytes());
                }
                Write::Split { at, next, bytes } => {
                    VifSetup::write_split(&mut self.data, at as usize, next as usize, bytes);
                }
                Write::Packed {
                    format,
                    offsets,
                    bytes,
                } => VifSetup::expand(&mut self.data, format, offsets, bytes),
                Write::Vector { at, bytes } => {
                    let at = usize::from(at);
                    self.data[at..at + 16].copy_from_slice(&bytes);
                }
            }
        }
    }
}

enum Job {
    Start(Box<Unit>),
    Write(Vec<Write>),
    Run {
        writes: Vec<Write>,
        start: Option<u16>,
        top: u16,
        itop: u16,
        output: SyncSender<Output>,
    },
    Sync(Sender<(Box<Unit>, Option<String>)>),
}

enum Path {
    Word(u128),
    Program {
        output: Receiver<Output>,
        // On the first program, count all synchronous words from this tick.
        initial_words: Option<usize>,
    },
}

fn worker(jobs: Receiver<Job>, recycle: SyncSender<Vec<Write>>) {
    crate::parallel::set_worker_qos();
    let mut blocks = super::Blocks::new(MEMORY / 8);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        blocks.native = crate::jit::micro::Engine::configured();
    }
    while let Ok(Job::Start(mut unit)) = jobs.recv() {
        blocks.invalidate();
        // Retire nothing past a fault. Every later program reports it too.
        let mut fault: Option<String> = None;
        for job in &jobs {
            match job {
                Job::Write(writes) => {
                    if fault.is_none() {
                        unit.apply(&writes, &mut blocks);
                    }
                }
                Job::Run {
                    mut writes,
                    start,
                    top,
                    itop,
                    output,
                } => {
                    if !writes.is_empty() {
                        if fault.is_none() {
                            unit.apply(&writes, &mut blocks);
                        }
                        writes.clear();
                        let _ = recycle.try_send(writes);
                    }
                    if fault.is_none() {
                        unit.vu.top = top;
                        unit.vu.itop = itop;
                        fault = unit
                            .vu
                            .execute::<true>(&unit.micro, &mut unit.data, start, &mut blocks)
                            .err();
                    }
                    let gif = std::mem::take(&mut unit.vu.gif);
                    // A VIF1 reset may already have dropped the receiver.
                    let _ = output.send(fault.clone().map_or(Ok(gif), Err));
                }
                Job::Sync(reply) => {
                    if reply.send((unit, fault)).is_err() {
                        return;
                    }
                    break;
                }
                Job::Start(_) => unreachable!("VU1 is already owned by the worker"),
            }
        }
    }
}

pub(crate) struct Worker {
    jobs: SyncSender<Job>,
    recycled: Receiver<Vec<Write>>,
    // The state and memories are away. Only VIF1 registers remain local.
    busy: bool,
    batching: bool,
    writes: Vec<Write>,
    // Programs started since the last device tick, each with its position
    // among the DIRECT words in Vu1::gif.
    started: Vec<(usize, Receiver<Output>)>,
    queue: VecDeque<Path>,
    // A nonblocking drain can pause between two programs from the same tick.
    tick_words: usize,
}

impl Worker {
    pub(crate) fn start() -> std::io::Result<Self> {
        let (jobs, input) = mpsc::sync_channel(QUEUED_JOBS);
        let (recycle, recycled) = mpsc::sync_channel(RECYCLED_BUFFERS);
        std::thread::Builder::new()
            .name("ps2-vu1".into())
            .spawn(move || worker(input, recycle))?;
        Ok(Self {
            jobs,
            recycled,
            busy: false,
            batching: false,
            writes: Vec::new(),
            started: Vec::new(),
            queue: VecDeque::new(),
            tick_words: 0,
        })
    }

    fn send(&self, job: Job) -> Result<(), String> {
        self.jobs.send(job).map_err(|_| DISCONNECTED.into())
    }

    fn flush_writes(&mut self) -> Result<(), String> {
        if self.writes.is_empty() {
            return Ok(());
        }
        let writes = std::mem::take(&mut self.writes);
        self.send(Job::Write(writes))
    }
}

impl VifSetup {
    pub(crate) fn begin_batch(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.batching = true;
        }
    }

    /// Queue an unpacked word if the worker owns the VU1 memories.
    #[inline]
    pub(crate) fn defer_write(
        &mut self,
        micro: bool,
        at: usize,
        word: u32,
    ) -> Result<bool, String> {
        debug_assert!(at <= MEMORY - 4);
        self.enqueue_write(Write::Word {
            micro,
            at: at as u16,
            word,
        })
    }

    #[inline(always)]
    pub(crate) fn defer_vector(&mut self, at: usize, word: u128) -> Result<bool, String> {
        debug_assert!(at <= MEMORY - 16);
        self.enqueue_write(Write::Vector {
            at: at as u16,
            bytes: word.to_le_bytes(),
        })
    }

    #[inline(always)]
    pub(crate) fn defer_split(
        &mut self,
        at: usize,
        next: usize,
        bytes: [u8; 16],
    ) -> Result<bool, String> {
        self.enqueue_write(Write::Split {
            at: at as u16,
            next: next as u16,
            bytes,
        })
    }

    pub(crate) fn defer_packed(
        &mut self,
        format: u8,
        offsets: [u16; 4],
        bytes: [u8; 16],
    ) -> Result<bool, String> {
        self.enqueue_write(Write::Packed {
            format,
            offsets,
            bytes,
        })
    }

    #[inline(always)]
    fn enqueue_write(&mut self, write: Write) -> Result<bool, String> {
        let Some(worker) = self.worker.as_mut().filter(|w| w.busy) else {
            return Ok(false);
        };
        if worker.writes.capacity() == 0 {
            worker.writes = worker.recycled.try_recv().unwrap_or_default();
        }
        worker.writes.push(write);
        if worker.writes.len() == QUEUED_WRITES {
            worker.flush_writes()?;
        }
        Ok(true)
    }

    /// Start a VU1 microprogram, on the worker while a slice is running.
    pub(crate) fn run_vu1(&mut self, start: Option<u16>) -> Result<(), String> {
        let worker = self
            .worker
            .as_mut()
            .filter(|w| w.busy || (w.batching && self.micro.len() == MEMORY));
        let Some(worker) = worker else {
            return self.vu.run(&self.micro, &mut self.data, start);
        };
        if !worker.busy {
            self.data.resize(MEMORY, 0);
            worker.send(Job::Start(Box::new(Unit {
                vu: Vu1 {
                    vf: std::mem::take(&mut self.vu.vf),
                    vi: self.vu.vi,
                    pc: self.vu.pc,
                    ..Default::default()
                },
                micro: std::mem::take(&mut self.micro),
                data: std::mem::take(&mut self.data),
            })))?;
            worker.busy = true;
        }
        // A program observes all preceding writes in the same queue entry.
        let writes = std::mem::take(&mut worker.writes);
        let (output, result) = mpsc::sync_channel(1);
        worker.send(Job::Run {
            writes,
            start,
            top: self.vu.top,
            itop: self.vu.itop,
            output,
        })?;
        worker.started.push((self.vu.gif.len(), result));
        Ok(())
    }

    /// Wait for all programs and take the VU1 state back. Finished GIF
    /// output keeps its place in the queues.
    pub(crate) fn reclaim(&mut self) -> Result<(), String> {
        let Some(worker) = self.worker.as_mut().filter(|w| w.busy) else {
            return Ok(());
        };
        worker.flush_writes()?;
        let (reply, state) = mpsc::channel();
        worker.send(Job::Sync(reply))?;
        let (unit, fault) = state.recv().map_err(|_| DISCONNECTED)?;
        worker.busy = false;
        if fault.is_some() {
            // This call reports it. Its output must not report it again.
            worker.started.clear();
        }
        self.vu.vf = unit.vu.vf;
        self.vu.vi = unit.vu.vi;
        self.vu.pc = unit.vu.pc;
        self.micro = unit.micro;
        self.data = unit.data;
        fault.map_or(Ok(()), Err)
    }

    /// VIF1 reset drops output which has not reached the GIF yet.
    pub(crate) fn discard_started(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.started.clear();
        }
    }

    /// Return to synchronous execution with all state held locally.
    /// Everything already forwarded must have been drained to the GS.
    pub(crate) fn end_batch(&mut self) -> Result<(), String> {
        let result = self.reclaim();
        let Some(worker) = &mut self.worker else {
            return result;
        };
        worker.batching = false;
        // Snapshots hold pending PATH1 output as plain words.
        let mut added = 0;
        for (at, output) in worker.started.drain(..) {
            if result.is_ok() {
                let words = output.recv().map_err(|_| DISCONNECTED)??;
                let count = words.len();
                Vu1::check_gif_len(self.vu.gif.len() + count)?;
                let at = at + added;
                self.vu.gif.splice(at..at, words);
                added += count;
            }
        }
        result
    }

    pub(crate) fn has_path1(&self) -> bool {
        !self.vu.gif.is_empty() || self.worker.as_ref().is_some_and(|w| !w.started.is_empty())
    }

    /// Forward PATH1 and PATH2 output of the previous device tick.
    pub(crate) fn forward(&mut self, gs: &mut Graphics) -> Result<(), String> {
        let mut words = std::mem::take(&mut self.vu.gif);
        let mut started = self
            .worker
            .as_mut()
            .map(|w| std::mem::take(&mut w.started))
            .unwrap_or_default();
        let mut sent = 0;
        let mut initial_words = Some(words.len());
        for (at, output) in started.drain(..) {
            for &word in &words[sent..at] {
                self.push_gif(gs, word)?;
            }
            sent = at;
            // Programs start only on the worker.
            let worker = self.worker.as_mut().unwrap();
            worker.queue.push_back(Path::Program {
                output,
                initial_words: initial_words.take(),
            });
        }
        for &word in &words[sent..] {
            self.push_gif(gs, word)?;
        }
        if let Some(worker) = &mut self.worker {
            worker.started = started;
        }
        // Reuse the allocation.
        words.clear();
        self.vu.gif = words;
        Ok(())
    }

    /// Send a word from any GIF path without overtaking VU1 output.
    #[inline]
    pub(crate) fn push_gif(&mut self, gs: &mut Graphics, word: u128) -> Result<(), String> {
        let Some(worker) = self.worker.as_mut().filter(|w| !w.queue.is_empty()) else {
            return gs.push(word);
        };
        worker.queue.push_back(Path::Word(word));
        if worker.queue.len() >= QUEUED_OUTPUT {
            // Make room for more GIF traffic without waiting for every
            // later microprogram to finish.
            self.drain(gs, false)?;
        }
        Ok(())
    }

    pub(crate) fn has_queued(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.queue.is_empty())
    }

    /// Forward ready output in order, waiting only while the queue is full.
    /// Operations that observe the GS must wait for all remaining output.
    pub(crate) fn drain(&mut self, gs: &mut Graphics, block: bool) -> Result<(), String> {
        let Some(worker) = &mut self.worker else {
            return Ok(());
        };
        let result = worker.drain(gs, block);
        if result.is_err() {
            // The machine stops here. Never replay words past the fault.
            worker.queue.clear();
        }
        result
    }
}

impl Worker {
    fn drain(&mut self, gs: &mut Graphics, block: bool) -> Result<(), String> {
        while let Some(front) = self.queue.front() {
            match front {
                Path::Word(word) => gs.push(*word)?,
                Path::Program {
                    output,
                    initial_words,
                } => {
                    let words = if block || self.queue.len() >= QUEUED_OUTPUT {
                        output.recv().map_err(|_| DISCONNECTED)??
                    } else {
                        match output.try_recv() {
                            Ok(result) => result?,
                            Err(TryRecvError::Empty) => return Ok(()),
                            Err(TryRecvError::Disconnected) => return Err(DISCONNECTED.into()),
                        }
                    };
                    self.tick_words = initial_words.unwrap_or(self.tick_words) + words.len();
                    Vu1::check_gif_len(self.tick_words)?;
                    gs.push_gif_words(&words)?;
                }
            }
            self.queue.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
