//! Experimental PS2 EE and IOP interpreters for standalone ELF and ROM0 boot probes.
mod card;
mod cdvd;
mod cop0;
mod cpu;
mod disc;
mod elf;
mod gs;
mod idle;
mod io;
mod iop;
mod iop_worker;
mod ipu;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod jit;
mod memory;
mod mpeg;
mod parallel;
mod sif;
mod sio2;
mod sound;
mod state;
mod timer;
mod tlb;
mod usb;
mod vu0;
mod vu1;
pub use state::CARD_LIMIT;

pub use disc::Media;
pub use gs::{HEIGHT, WIDTH};
const RAM_BYTES: usize = 32 * 1024 * 1024;
pub const ROM_BYTES: usize = 4 * 1024 * 1024;
pub const RESET_VECTOR: u32 = 0xbfc0_0000;
// Longest EE batch while VU1 output is waiting to be forwarded.
const POLL_TICKS: u32 = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderScale {
    Native,
    Horizontal2x,
    Double,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SliceResult {
    Yield,
    Field,
    Break,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Machine {
    mem: memory::Memory,
    regs: [u128; 32],
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    jit: jit::Engine,
    hi1: u64,
    lo1: u64,
    sa: u32,
    fpu: [u32; 32],
    fcr31: u32,
    #[serde(skip)]
    fpu_acc: u32,
    // Serialized separately so pre-VU0 snapshots remain readable.
    #[serde(skip)]
    vu0: vu0::Vu0,
    hi: u64,
    lo: u64,
    pc: u32,
    next_pc: u32,
    delay: bool,
    cop0: cop0::Cop0,
    iop: Option<iop::Iop>,
    phase: u8,
    io: io::Io,
    gs: gs::Graphics,
    #[serde(skip)]
    display_2x: Option<gs::Display2x>,
    // Immutable native scanout during input polls, never part of guest state.
    #[serde(skip)]
    native_scanout: gs::NativeScanout,
}

impl Machine {
    pub fn from_elf(bytes: &[u8]) -> Result<Self, String> {
        let (pc, ram) = elf::load(bytes)?;
        Ok(Self::new(pc, ram, Vec::new()))
    }

    /// Reset both CPUs against a shared read-only 4 MiB ROM0.
    pub fn from_bios(bytes: &[u8]) -> Result<Self, String> {
        let mut machine = Self::from_ee_rom(bytes)?;
        machine.iop = Some(iop::Iop::reset());
        Ok(machine)
    }
    /// Boot a read-only ISO9660 data track through the BIOS and the IOP.
    /// Small images default to CD. Specify media to override the size heuristic.
    pub fn from_iso(
        bytes: &[u8],
        path: impl AsRef<std::path::Path>,
        media: Option<Media>,
    ) -> Result<Self, String> {
        let mut machine = Self::from_bios(bytes)?;
        machine
            .iop
            .as_mut()
            .unwrap()
            .drive
            .insert(disc::Disc::open(path.as_ref(), media)?);
        Ok(machine)
    }
    pub fn set_audio_output_enabled(&mut self, enabled: bool) {
        if let Some(iop) = self.iop.as_mut() {
            iop.sound.set_muted(!enabled);
        }
    }
    pub fn drain_audio(&mut self, out: &mut Vec<i16>) {
        out.clear();
        if let Some(iop) = self.iop.as_mut() {
            iop.sound.drain(out);
        }
    }
    /// Identify the mounted image even if its path has since been replaced.
    pub fn disc_digest(&mut self) -> Result<[u8; 32], String> {
        self.iop
            .as_mut()
            .and_then(|iop| iop.drive.disc.as_mut())
            .ok_or("No PS2 disc mounted")?
            .digest()
    }
    /// Physical EE main RAM in guest byte order, excluding mirrors and MMIO.
    pub fn ram(&self) -> &[u8] {
        &self.mem.ram
    }

    pub fn write_ram(&mut self, offset: usize, value: u8) -> bool {
        let Some(byte) = self.mem.ram.get_mut(offset) else {
            return false;
        };
        *byte = value;
        self.mem.note_write(offset, 1);
        true
    }

    pub fn sectors_read(&self) -> u64 {
        self.iop.as_ref().map_or(0, |i| i.drive.sectors_read)
    }
    pub fn iop_console(&self) -> &[u8] {
        self.iop.as_ref().map_or(&[], |i| i.output.as_slice())
    }
    pub fn iop_pc(&self) -> Option<u32> {
        self.iop.as_ref().map(|i| i.pc)
    }
    /// Run a single-CPU diagnostic image with the IOP held in reset.
    pub fn from_ee_rom(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() != ROM_BYTES {
            return Err(format!(
                "expected a raw {ROM_BYTES}-byte PS2 ROM0, got {} bytes",
                bytes.len()
            ));
        }
        Ok(Self::new(RESET_VECTOR, vec![0; RAM_BYTES], bytes.to_vec()))
    }

    fn new(pc: u32, ram: Vec<u8>, rom: Vec<u8>) -> Self {
        Self {
            mem: memory::Memory::new(ram, rom),
            regs: [0; 32],
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            jit: jit::Engine::default(),
            hi1: 0,
            lo1: 0,
            sa: 0,
            fpu: [0; 32],
            fcr31: 0,
            fpu_acc: 0,
            vu0: vu0::Vu0::default(),
            hi: 0,
            lo: 0,
            pc,
            next_pc: pc + 4,
            delay: false,
            cop0: cop0::Cop0::reset(),
            iop: None,
            phase: 0,
            io: io::Io::new(),
            gs: gs::Graphics::new(),
            display_2x: None,
            native_scanout: gs::NativeScanout::default(),
        }
    }

    /// Complete deferred VU1 programs, GIF commands and pending scanout.
    /// Report faults before an otherwise recoverable operation.
    pub fn sync_graphics(&mut self) -> Result<(), String> {
        self.end_batch()?;
        if let Some(display) = &mut self.display_2x
            && display.collect(&mut self.gs).is_none()
        {
            self.set_double_resolution(false)?;
        }
        Ok(())
    }

    // Take all VU1 and GS state back from the workers, even after a fault.
    fn end_batch(&mut self) -> Result<(), String> {
        self.native_scanout.clear();
        let drained = self.sync_gif();
        let vu1 = self.io.setup[1].end_batch();
        // GS commands precede any VU1 output which is still missing.
        self.gs.end_batch().and(drained).and(vu1)
    }

    // The GS must see all earlier VU1 output before the EE observes it.
    #[inline]
    fn sync_gif(&mut self) -> Result<(), String> {
        self.io.setup[1].drain(&mut self.gs, true)
    }

    fn finish_graphics(&mut self) -> Result<(), String> {
        // BREAK may be the last tick, with no following field to collect.
        self.sync_graphics()?;
        self.gs.finish()
    }

    pub fn set_double_resolution(&mut self, enabled: bool) -> Result<(), String> {
        self.set_render_scale(if enabled {
            RenderScale::Double
        } else {
            RenderScale::Native
        })
    }

    pub fn render_scale(&self) -> RenderScale {
        self.display_2x
            .as_ref()
            .map_or(RenderScale::Native, |d| d.scale)
    }

    /// Keep native scanout available until the first complete enhanced frame.
    pub fn set_render_scale(&mut self, scale: RenderScale) -> Result<(), String> {
        self.end_batch()?;
        if let Some(iop) = &mut self.iop {
            iop.sound.enable_worker();
        }
        let worker = &mut self.io.setup[1].worker;
        if worker.is_none() {
            *worker = vu1::Worker::start()
                .map_err(|e| eprintln!("PS2 VU1 thread unavailable: {e}"))
                .ok();
        }
        if scale == self.render_scale() && self.gs.feed.is_some() {
            return Ok(());
        }
        self.gs.feed = None;
        self.gs.samples = None;
        self.display_2x = if scale != RenderScale::Native {
            gs::Display2x::start(&mut self.gs, scale)
                .map_err(|e| eprintln!("PS2 2x unavailable: {e}"))
                .ok()
        } else {
            self.gs.feed = gs::Feed::start()
                .map_err(|e| eprintln!("PS2 native GS thread unavailable: {e}"))
                .ok();
            None
        };
        Ok(())
    }

    fn enhanced(&self) -> Option<&gs::Display2x> {
        if self.gs.feed.as_ref()?.stale {
            return None;
        }
        self.display_2x.as_ref().filter(|d| d.width != 0)
    }

    /// Only a completed 2x frame is immutable across fields. Native RGB
    /// can also change during a partial GIF packet. Reset on state load.
    pub fn enhanced_frame_id(&self) -> Option<u64> {
        self.enhanced().map(|display| display.generation)
    }

    pub fn dimensions(&self) -> (usize, usize) {
        if let Some(d) = self.enhanced() {
            return (d.width, d.rgb.len() / 3 / d.width);
        }
        let (width, rgb) = self.native_frame();
        (width, rgb.len() / 3 / width)
    }
    /// Digital port 0 buttons in PS2 wire order, active high (START is bit 3).
    pub fn set_pad_buttons(&mut self, pressed: u16) {
        if let Some(iop) = &mut self.iop {
            iop.sio2.buttons = pressed;
        }
    }
    /// SDL signed axes, negative Y points up. Only analog polls use these.
    pub fn set_pad_stick(&mut self, x: i16, y: i16) {
        if let Some(iop) = &mut self.iop {
            iop.sio2.stick = [x, y];
        }
    }
    pub fn set_pad_right_stick(&mut self, x: i16, y: i16) {
        if let Some(iop) = &mut self.iop {
            iop.sio2.right_stick = [x, y];
        }
    }
    /// Run up to a field boundary, even when the display is idle.
    /// Return a completed field or BREAK, or yield to the caller for input.
    /// At Yield, the previous scanout remains readable during threaded drawing.
    /// Threaded scanout trails by one field after startup. Call sync_graphics
    /// for the latest image or a snapshot of a partially drawn native frame.
    /// Deferred drawing errors surface at the next synchronization point.
    pub fn run_slice(&mut self, budget: u32) -> Result<SliceResult, String> {
        if self.native_scanout.width == 0
            && self.display_2x.is_none()
            && self.gs.frames >= 2
            && let Some(feed) = &mut self.gs.feed
        {
            feed.stale = false;
            self.gs.pixels[..].clone_into(&mut self.native_scanout.pixels);
            self.native_scanout.width = self.gs.width;
        }
        self.gs.begin_slice();
        self.io.setup[1].begin_batch();
        let result = self.execute_slice(budget);
        // Let mixer blocks span input polling slices. Reads, DMA and saves
        // independently synchronize at the exact emulated sample.
        if result != Ok(SliceResult::Yield)
            && let Some(iop) = &mut self.iop
        {
            iop.sound.sync_mixer();
        }
        // A reset or resize invalidates the scanout. Reclaim the native
        // image before exposing the new dimensions to the caller.
        let keep_native = self.native_scanout.valid(&self.gs);
        if result == Ok(SliceResult::Field) && keep_native {
            // A final DMA tick can enqueue more VU1 output after VBlank.
            // Keep the GS running but finish the VU1 batch as usual.
            self.sync_gif()?;
            self.io.setup[1].end_batch()?;
        } else if result != Ok(SliceResult::Yield) || (!keep_native && self.enhanced().is_none()) {
            self.end_batch()?;
        }
        result
    }

    fn execute_slice(&mut self, budget: u32) -> Result<SliceResult, String> {
        let steps = budget.min(gs::FIELD_TICKS - self.gs.field_ticks);
        let mut left = steps;
        while left > 0 {
            // Feed finished VU1 output to the GS worker while the EE runs.
            // Splitting a quiet interval does not change its result.
            let mut span = left;
            if self.io.setup[1].has_queued() {
                self.io.setup[1].drain(&mut self.gs, false)?;
                span = left.min(POLL_TICKS);
            }
            if span >= 32 {
                if self.io.graphics_dma_only() {
                    let limit = self.graphics_dma_limit(span.min(POLL_TICKS));
                    if limit != 0 {
                        let (elapsed, stopped) = self.run_batch::<true>(limit)?;
                        if stopped {
                            self.finish_graphics()?;
                            return Ok(SliceResult::Break);
                        }
                        left -= elapsed;
                        continue;
                    }
                }
                if self.pc & 0xc000_0000 == 0x8000_0000 {
                    let (skipped, stopped) = self.skip_idle(span)?;
                    if stopped {
                        self.finish_graphics()?;
                        return Ok(SliceResult::Break);
                    }
                    if skipped != 0 {
                        left -= skipped;
                        continue;
                    }
                }
                // Kernel code can share clock updates with user code. MMIO
                // and COP0 instructions still synchronize before access.
                let limit = self.quiet_limit(span);
                if limit != 0 {
                    let (elapsed, stopped) = self.run_quiet(limit)?;
                    if stopped {
                        self.finish_graphics()?;
                        return Ok(SliceResult::Break);
                    }
                    left -= elapsed;
                    continue;
                }
            }
            // Amortize event checks during active transfers.
            for _ in 0..left.min(16) {
                left -= 1;
                if self.step_inner()? {
                    return Ok(SliceResult::Break);
                }
            }
        }
        if steps > 0 && self.gs.field_ticks == 0 {
            Ok(SliceResult::Field)
        } else {
            Ok(SliceResult::Yield)
        }
    }
    /// Count fields with fresh drawing on an enabled display circuit.
    pub fn drawn_fields(&self) -> u64 {
        self.gs.frames
    }
    pub fn rgb(&self) -> &[u8] {
        self.enhanced()
            .map_or_else(|| self.native_frame().1, |d| &d.rgb)
    }

    fn native_frame(&self) -> (usize, &[u8]) {
        if self.native_scanout.width != 0 {
            (self.native_scanout.width, &self.native_scanout.pixels)
        } else {
            (self.gs.width, &self.gs.pixels)
        }
    }
    pub fn pc(&self) -> u32 {
        self.pc
    }
    pub fn console(&self) -> &[u8] {
        &self.io.console
    }

    #[inline]
    fn tick_iop(&mut self) -> Result<(), String> {
        if let Some(iop) = &mut self.iop {
            self.phase = (self.phase + 1) % 8;
            if self.phase == 0 {
                let pc = iop.pc;
                iop.step(&mut self.mem, &mut self.io)
                    .map_err(|e| format!("IOP at {pc:#010x}: {e}"))?;
            }
        }
        Ok(())
    }

    /// One instruction or interrupt dispatch. BREAK stops this debugger.
    /// Discard the machine after an error, which may occur mid-instruction.
    pub fn step(&mut self) -> Result<bool, String> {
        self.end_batch()?;
        self.step_inner()
    }

    fn step_inner(&mut self) -> Result<bool, String> {
        self.tick_iop()?;
        let pc = self.pc;
        let stopped = self
            .execute()
            .map_err(|e| format!("EE at {pc:#010x}: {e}"))?;
        if stopped {
            self.finish_graphics()?;
        }
        Ok(stopped)
    }

    pub fn run_until_break(&mut self, budget: usize) -> Result<usize, String> {
        for count in 1..=budget {
            if self.step()? {
                return Ok(count);
            }
        }
        Err(format!("instruction budget exhausted at {:#010x}", self.pc))
    }
}

#[cfg(test)]
mod tests;
