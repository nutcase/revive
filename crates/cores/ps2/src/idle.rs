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
        let mut clocks = crate::iop::DeviceClocks::default();
        let result = self.execute_batch::<DMA>(limit, &mut cursor, &mut clocks);
        // Publish device time and the current PC even on a failed instruction.
        if let Some(iop) = &mut self.iop {
            iop.sync_devices(&mut clocks);
        }
        cursor.commit(self);
        result
    }

    #[inline(always)]
    fn execute_batch<const DMA: bool>(
        &mut self,
        limit: u32,
        cursor: &mut crate::cpu::Cursor,
        clocks: &mut crate::iop::DeviceClocks,
    ) -> Result<(u32, bool), String> {
        // IOP writes can change instruction bytes but not EE translations.
        let mut code = crate::cpu::InstructionCache::new();
        let mut elapsed = 0;

        while elapsed < limit {
            let begin = elapsed;
            let phase = u32::from(self.phase);
            let mut until = limit;
            if let Some(iop) = &mut self.iop {
                let idle = iop.idle_ticks(&self.mem, (limit - begin + phase) / 8, clocks);
                until = until.min(begin + idle * 8 + 7 - phase);
            }
            // At phase 7 with no idle ticks available, execute the IOP now.
            // If it armed SIF, return after the paired EE instruction.
            let mut active = false;
            let regular = begin == until;
            if regular && let Some(iop) = &mut self.iop {
                debug_assert_eq!(phase, 7);
                self.phase = 0;
                let pc = iop.pc;
                iop.step_batched(&mut self.mem, &mut self.io, clocks)
                    .map_err(|e| format!("IOP at {pc:#010x}: {e}"))?;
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
                let first = elapsed;
                stopped =
                    code.execute_block::<DMA>(self, cursor, &mut elapsed, until, &mut ticks)?;
                // A linked kernel chain can end at a self-branch far from
                // its first PC. Check the actual destination in that case.
                let last = pc.wrapping_add((elapsed - first) * 4);
                exit = stopped
                    || ticks == 0
                    || (!DMA
                        && pc >= 0x8000_0000
                        && cursor.pc >= 0x8000_0000
                        && !cursor.delay
                        && (cursor.pc == last.wrapping_sub(4) || self.at_idle_loop(cursor.pc)));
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

    #[inline]
    fn at_idle_loop(&self, pc: u32) -> bool {
        // Only inspect a direct kernel mapping of main RAM. A self-branch
        // followed by NOP has no state changes other than PC and delay.
        let p = kernel_alias(pc) as usize;
        pc & 3 == 0
            && p != pc as usize
            && self.mem.ram.get(p..p + 8) == Some(&0x1000_ffffu64.to_le_bytes())
    }

    pub(super) fn skip_idle(&mut self, budget: u32) -> Result<(u32, bool), String> {
        if self.delay || self.next_pc != self.pc.wrapping_add(4) || !self.at_idle_loop(self.pc) {
            return Ok((0, false));
        }
        let p = kernel_alias(self.pc) as usize;
        let limit = self.quiet_limit(budget);
        if limit == 0 {
            return Ok((0, false));
        }
        let (elapsed, replaced) = self.idle_devices(p, limit)?;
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
