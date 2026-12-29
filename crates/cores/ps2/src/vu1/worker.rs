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
const QUEUED_JOBS: usize = 256;
const QUEUED_WRITES: usize = 8192;
// Bounds both the words held back by a slow microprogram and its successors.
const QUEUED_OUTPUT: usize = 65536;
const DISCONNECTED: &str = "VU1 worker disconnected";

type Output = Result<Vec<u128>, String>;

struct Unit {
    vu: Vu1,
    micro: Vec<u8>,
    data: Vec<u8>,
}

struct Write {
    micro: bool,
    at: usize,
    word: u32,
}

enum Job {
    Start(Box<Unit>),
    Write(Vec<Write>),
    Run {
        start: Option<u16>,
        top: u16,
        itop: u16,
        output: Sender<Output>,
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

fn worker(jobs: Receiver<Job>) {
    while let Ok(Job::Start(mut unit)) = jobs.recv() {
        // Retire nothing past a fault. Every later program reports it too.
        let mut fault: Option<String> = None;
        for job in &jobs {
            match job {
                Job::Write(writes) if fault.is_none() => {
                    for Write { micro, at, word } in writes {
                        let memory = if micro {
                            &mut unit.micro
                        } else {
                            &mut unit.data
                        };
                        memory[at..at + 4].copy_from_slice(&word.to_le_bytes());
                    }
                }
                Job::Write(_) => {}
                Job::Run {
                    start,
                    top,
                    itop,
                    output,
                } => {
                    if fault.is_none() {
                        unit.vu.top = top;
                        unit.vu.itop = itop;
                        fault = unit.vu.run(&unit.micro, &mut unit.data, start).err();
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
        std::thread::Builder::new()
            .name("ps2-vu1".into())
            .spawn(move || worker(input))?;
        Ok(Self {
            jobs,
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
    pub(crate) fn defer_write(
        &mut self,
        micro: bool,
        at: usize,
        word: u32,
    ) -> Result<bool, String> {
        let Some(worker) = self.worker.as_mut().filter(|w| w.busy) else {
            return Ok(false);
        };
        worker.writes.push(Write { micro, at, word });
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
        worker.flush_writes()?;
        let (output, result) = mpsc::channel();
        worker.send(Job::Run {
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
        let started = self
            .worker
            .as_mut()
            .map(|w| std::mem::take(&mut w.started))
            .unwrap_or_default();
        let mut sent = 0;
        let mut initial_words = Some(words.len());
        for (at, output) in started {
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
            self.drain(gs, true)?;
        }
        Ok(())
    }

    pub(crate) fn has_queued(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.queue.is_empty())
    }

    /// Send finished output to the GS in order. Block for the rest before
    /// any operation which observes the GS.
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
                    let words = if block {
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
                    for word in words {
                        gs.push(word)?;
                    }
                }
            }
            self.queue.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
