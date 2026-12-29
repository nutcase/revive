//! Batch side-effect-free wait loops up to (but excluding) the next event.
//! Machine::step remains the reference interpreter, including event cycles.
use crate::{Machine, gs, memory::kernel_alias};

impl Machine {
    pub(super) fn skip_idle(&mut self, budget: u32) -> Result<u32, String> {
        // Only inspect a direct kernel mapping of main RAM. A self-branch
        // followed by NOP has no state changes other than PC and delay.
        let p = kernel_alias(self.pc) as usize;
        if self.delay
            || self.next_pc != self.pc.wrapping_add(4)
            || self.pc & 3 != 0
            || p == self.pc as usize
            || self.mem.ram.get(p..p + 8) != Some(&0x1000_ffffu64.to_le_bytes())
        {
            return Ok(0);
        }
        let mut limit = budget
            .min(gs::FIELD_TICKS - 1 - self.gs.field_ticks)
            .min(self.cop0.quiet_ticks())
            .min(self.io.quiet_ticks());
        if self.gs.field_ticks < gs::BLANK_END {
            limit = limit.min(gs::BLANK_END - 1 - self.gs.field_ticks);
        }
        let (intc, dma) = self.io.pending();
        if limit == 0 || self.cop0.interrupts(intc, dma) {
            return Ok(0);
        }
        let mut elapsed = limit;
        if let Some(iop) = &mut self.iop {
            let phase = u32::from(self.phase);
            let iop_ticks = (limit + phase) / 8;
            let mut left = iop_ticks;
            while left > 0 {
                let skipped = iop.skip_idle(&self.mem, left);
                if skipped > 0 {
                    left -= skipped;
                    continue;
                }
                let pc = iop.pc;
                iop.step(&mut self.mem, &mut self.io)
                    .map_err(|e| format!("IOP at {pc:#010x}: {e}"))?;
                left -= 1;
                // The IOP can arm a new SIF transfer. Stop before its first
                // tick could write EE memory or assert the DMA interrupt.
                if self.io.links.iter().any(crate::sif::Link::active) {
                    elapsed = (iop_ticks - left) * 8 - phase;
                    break;
                }
            }
            self.phase = ((phase + elapsed) % 8) as u8;
        }
        self.cop0.advance_idle(elapsed);
        self.io.advance_idle(elapsed);
        self.gs.field_ticks += elapsed;
        if elapsed & 1 != 0 {
            self.next_pc = self.pc;
            self.pc += 4;
            self.delay = true;
        }
        Ok(elapsed)
    }
}
