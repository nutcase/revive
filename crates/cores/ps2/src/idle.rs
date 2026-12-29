//! Batch clock updates up to (but excluding) the next event.
//! Machine::step remains the reference interpreter, including event cycles.
use crate::{Machine, gs, memory::kernel_alias};

impl Machine {
    // Stop before any device can change the interrupt lines or access memory.
    pub(super) fn quiet_limit(&mut self, budget: u32) -> u32 {
        let mut limit = budget
            .min(gs::FIELD_TICKS - 1 - self.gs.field_ticks)
            .min(self.cop0.quiet_ticks())
            .min(self.io.quiet_ticks());
        if self.gs.field_ticks < gs::BLANK_END {
            limit = limit.min(gs::BLANK_END - 1 - self.gs.field_ticks);
        }
        let (intc, dma) = self.io.pending();
        if limit == 0 || self.cop0.interrupts(intc, dma) {
            return 0;
        }
        limit
    }

    fn advance_clocks(&mut self, elapsed: u32) {
        self.cop0.advance_idle(elapsed);
        self.io.advance_idle(elapsed);
        self.gs.field_ticks += elapsed;
    }

    // An instruction accessing a device must see this tick too. Clearing the
    // count ends the batch, since that access may schedule a new event.
    pub(super) fn sync_clocks(&mut self, ticks: &mut u32) {
        if *ticks != 0 {
            self.advance_clocks(std::mem::take(ticks));
        }
    }

    // Execute every instruction, including IOP ticks and live memory reads.
    // Only the EE clocks can be advanced together until the next event.
    pub(super) fn run_quiet(&mut self, limit: u32) -> Result<(u32, bool), String> {
        let mut ticks = 0;
        for elapsed in 1..=limit {
            self.tick_iop()?;
            ticks += 1;
            let pc = self.pc;
            let stopped = self
                .instruction(&mut ticks)
                .map_err(|e| format!("EE at {pc:#010x}: {e}"))?;
            // The IOP can arm SIF DMA for its next tick. Return to the
            // scheduler after a kernel self-branch so it can batch idle
            // time as soon as the delay slot has retired.
            if stopped
                || ticks == 0
                || (self.pc >= 0x8000_0000 && self.pc == pc.wrapping_sub(4) && !self.delay)
                || (self.phase == 0 && self.io.links.iter().any(crate::sif::Link::active))
            {
                self.sync_clocks(&mut ticks);
                return Ok((elapsed, stopped));
            }
        }
        self.sync_clocks(&mut ticks);
        Ok((limit, false))
    }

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
        let limit = self.quiet_limit(budget);
        if limit == 0 {
            return Ok(0);
        }
        let mut elapsed = limit;
        if let Some(iop) = &mut self.iop {
            let phase = u32::from(self.phase);
            let iop_ticks = (limit + phase) / 8;
            let mut left = iop_ticks;
            while left > 0 {
                let executed = iop.run_quiet(&mut self.mem, &mut self.io, left)?;
                if executed > 0 {
                    left -= executed;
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
        self.advance_clocks(elapsed);
        if elapsed & 1 != 0 {
            self.next_pc = self.pc;
            self.pc += 4;
            self.delay = true;
        }
        Ok(elapsed)
    }
}
