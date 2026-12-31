//! While the EE is in a verified idle loop the IOP can own both RAMs and
//! the SIF registers. The main thread can publish pending VU1/GS work at
//! the same time. Borrow the machine only for this interval, even on error.
use crate::{Machine, io::Io, iop::Iop, memory::Memory};
use rayon_core::{ThreadPool, ThreadPoolBuilder};
use std::sync::OnceLock;

fn worker() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        ThreadPoolBuilder::new()
            .num_threads(1)
            .thread_name(|_| "ps2-iop".into())
            .build()
            .ok()
    })
    .as_ref()
}

impl Iop {
    fn during_idle(
        &mut self,
        mem: &mut Memory,
        io: &mut Io,
        p: usize,
        limit: u32,
        phase: u32,
    ) -> Result<(u32, bool), String> {
        let ticks = (limit + phase) / 8;
        let mut left = ticks;
        while left > 0 {
            let executed = self.run_quiet(mem, io, left)?;
            if executed > 0 {
                left -= executed;
                continue;
            }
            let pc = self.pc;
            self.step(mem, io)
                .map_err(|e| format!("IOP at {pc:#010x}: {e}"))?;
            left -= 1;
            // A card RPC can overwrite the paired instruction before fetch.
            // A newly armed SIF transfer starts on the following IOP tick.
            let replaced = mem.ram[p..p + 8] != 0x1000_ffffu64.to_le_bytes();
            if replaced || io.links.iter().any(crate::sif::Link::active) {
                return Ok(((ticks - left) * 8 - phase, replaced));
            }
        }
        Ok((limit, false))
    }
}

impl Machine {
    pub(super) fn idle_devices(&mut self, p: usize, limit: u32) -> Result<(u32, bool), String> {
        let Some(iop) = &mut self.iop else {
            return Ok((limit, false));
        };
        let phase = u32::from(self.phase);
        let (mem, io, gs) = (&mut self.mem, &mut self.io, &mut self.gs);
        // Overlap a mandatory field fence with IOP work. Native threaded
        // scanout can instead let the GS continue into the next field.
        let fence =
            gs.field_ticks + limit == crate::gs::FIELD_TICKS - 1 && !self.native_scanout.valid(gs);
        let result = if limit >= crate::POLL_TICKS
            && gs.feed.is_some()
            && (io.setup[1].has_queued() || gs.has_pending_gif() || (fence && gs.native_busy()))
            && let Some(pool) = worker()
        {
            // The IOP accesses only SIF on the EE bus. Keep VIF1 and the
            // framebuffer on the caller and restore them before resuming.
            let mut vif = std::mem::take(&mut io.setup[1]);
            let mut elapsed = Ok((0, false));
            let flushed = pool.in_place_scope(|s| {
                s.spawn(|_| elapsed = iop.during_idle(mem, io, p, limit, phase));
                vif.drain(gs, fence)?;
                if fence {
                    gs.sync_native()
                } else {
                    gs.submit_pending_gif()
                }
            });
            io.setup[1] = vif;
            flushed?;
            elapsed?
        } else {
            iop.during_idle(mem, io, p, limit, phase)?
        };
        self.phase = ((phase + result.0) % 8) as u8;
        Ok(result)
    }
}
