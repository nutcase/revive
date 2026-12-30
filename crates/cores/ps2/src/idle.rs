//! Batch clock updates up to (but excluding) the next event.
//! Machine::step remains the reference interpreter, including event cycles.
use crate::{Machine, gs, memory::kernel_alias};

impl Machine {
    // Stop before any device can change the interrupt lines or access memory.
    pub(super) fn quiet_limit(&mut self, budget: u32) -> u32 {
        self.clock_limit(budget.min(self.io.quiet_ticks()))
    }

    pub(super) fn graphics_dma_limit(&mut self, budget: u32) -> u32 {
        self.clock_limit(budget.min(self.io.timer_limit()))
    }

    fn clock_limit(&mut self, budget: u32) -> u32 {
        let mut limit = budget
            .min(gs::FIELD_TICKS - 1 - self.gs.field_ticks)
            .min(self.cop0.quiet_ticks());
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

    // Each IOP tick precedes the eighth EE instruction. An idle loop lets
    // us defer those ticks up to the next event, then retire only the ticks
    // actually used before MMIO, a shared RAM write, or a branch to idle.
    pub(super) fn run_quiet(&mut self, limit: u32) -> Result<(u32, bool), String> {
        self.run_batch::<false>(limit)
    }

    #[inline(never)]
    pub(super) fn run_batch<const DMA: bool>(&mut self, limit: u32) -> Result<(u32, bool), String> {
        let mut cursor = crate::cpu::Cursor::from_machine(self);
        // Publish the current PC even when a fetch or device access fails.
        let result = self.execute_batch::<DMA>(limit, &mut cursor);
        cursor.commit(self);
        result
    }

    #[inline(always)]
    fn execute_batch<const DMA: bool>(
        &mut self,
        limit: u32,
        cursor: &mut crate::cpu::Cursor,
    ) -> Result<(u32, bool), String> {
        // IOP writes can change instruction bytes but not EE translations.
        let mut code = crate::cpu::InstructionCache::new();
        let mut elapsed = 0;

        while elapsed < limit {
            let begin = elapsed;
            let phase = u32::from(self.phase);
            let mut until = limit;
            if let Some(iop) = &self.iop {
                let idle = iop.idle_ticks(&self.mem, (limit - begin + phase) / 8);
                until = until.min(begin + idle * 8 + 7 - phase);
            }
            // At phase 7 with no idle ticks available, execute the IOP now.
            // If it armed SIF, return after the paired EE instruction.
            let mut active = false;
            let regular = begin == until;
            if regular {
                self.tick_iop()?;
                active = self.io.links.iter().any(crate::sif::Link::active);
                until = if active {
                    begin + 1
                } else {
                    limit.min(begin + 8)
                };
            }
            let mut ticks;
            let mut stopped;
            let mut exit;
            loop {
                elapsed += 1;
                // A clock sync clears ticks and always ends the batch.
                ticks = elapsed;
                let pc = cursor.pc;
                // DMA reads the current RAM contents before the EE can
                // overwrite them. Completion can interrupt this very
                // instruction, so retire clocks and check interrupt lines.
                let done = DMA
                    && self
                        .tick_graphics_dma()
                        .map_err(|e| format!("EE at {pc:#010x}: {e}"))?;
                let first = elapsed;
                stopped = if done {
                    self.sync_clocks(&mut ticks);
                    cursor.commit(self);
                    let result = self.execute_after_tick();
                    *cursor = crate::cpu::Cursor::from_machine(self);
                    result.map_err(|e| format!("EE at {pc:#010x}: {e}"))?
                } else {
                    let end = if DMA { first } else { until };
                    code.execute_block(self, cursor, &mut elapsed, end, &mut ticks)?
                };
                // Only kernel blocks remain sequential through the delay
                // slot, so only they can use this PC to detect idle loops.
                let last = pc.wrapping_add((elapsed - first) * 4);
                exit = stopped
                    || ticks == 0
                    || (!DMA
                        && pc >= 0x8000_0000
                        && cursor.pc >= 0x8000_0000
                        && cursor.pc == last.wrapping_sub(4)
                        && !cursor.delay);
                if exit || elapsed == until {
                    break;
                }
            }
            if let Some(iop) = &mut self.iop {
                let time = phase + elapsed - begin;
                if time >= 8 && !regular {
                    iop.advance_idle_loop(time / 8);
                }
                self.phase = (time % 8) as u8;
            }
            if exit || active {
                self.sync_clocks(&mut ticks);
                return Ok((elapsed, stopped));
            }
        }
        self.advance_clocks(elapsed);
        Ok((elapsed, false))
    }

    pub(super) fn skip_idle(&mut self, budget: u32) -> Result<(u32, bool), String> {
        // Only inspect a direct kernel mapping of main RAM. A self-branch
        // followed by NOP has no state changes other than PC and delay.
        let p = kernel_alias(self.pc) as usize;
        if self.delay
            || self.next_pc != self.pc.wrapping_add(4)
            || self.pc & 3 != 0
            || p == self.pc as usize
            || self.mem.ram.get(p..p + 8) != Some(&0x1000_ffffu64.to_le_bytes())
        {
            return Ok((0, false));
        }
        let limit = self.quiet_limit(budget);
        if limit == 0 {
            return Ok((0, false));
        }
        let mut elapsed = limit;
        let mut replaced = false;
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
                // The paired EE fetch happens after this tick. A direct
                // card reply may have replaced either word of the loop.
                replaced = self.mem.ram[p..p + 8] != 0x1000_ffffu64.to_le_bytes();
                // The IOP can arm a new SIF transfer. Stop before its first
                // tick could write EE memory or assert the DMA interrupt.
                if replaced || self.io.links.iter().any(crate::sif::Link::active) {
                    elapsed = (iop_ticks - left) * 8 - phase;
                    break;
                }
            }
            self.phase = ((phase + elapsed) % 8) as u8;
        }
        let skipped = elapsed - u32::from(replaced);
        if skipped != 0 {
            self.advance_clocks(skipped);
        }
        if skipped & 1 != 0 {
            self.next_pc = self.pc;
            self.pc += 4;
            self.delay = true;
        }
        let pc = self.pc;
        let stopped = replaced
            && self
                .execute()
                .map_err(|e| format!("EE at {pc:#010x}: {e}"))?;
        Ok((elapsed, stopped))
    }
}
