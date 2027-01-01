//! IOP boot subset. MIPS I has both branch and load delay slots.
use crate::{
    RESET_VECTOR,
    cpu::{merge_load, partial_store},
    io::Io,
    memory::{Memory, kernel_alias},
};

const RAM: u32 = 0x1c00_0000;
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Iop {
    pub card: crate::card::Card,
    pub sound: crate::sound::Sound,
    pub sio2: crate::sio2::Sio2,
    // IOP USB extension at +0x80. Only register storage is modeled.
    usb_extension: u32,
    usb: crate::usb::Ohci,
    pub drive: crate::cdvd::Drive,
    pub pc: u32,
    next: u32,
    delay: bool,
    regs: [u32; 32],
    cop: [u32; 32],
    hi: u32,
    lo: u32,
    pending: (usize, u32),
    pub output: Vec<u8>,
    // Register latches for I_STAT/MASK/CTRL, DMAC and timer setup.
    control: [u32; 3],
    dma: [u32; 8],
    timer: [u32; 3],
    #[serde(skip)]
    pub timer4: [u32; 4],
}

// Local to one EE batch. The event tick itself always runs through step().
#[derive(Default)]
pub(super) struct DeviceClocks {
    elapsed: u32,
    limit: u32,
}

impl Iop {
    fn timer4_divisor(mode: u32) -> u32 {
        [1, 8, 16, 256][((mode >> 13) & 3) as usize]
    }

    pub fn valid(&self) -> bool {
        self.timer4[3] < Self::timer4_divisor(self.timer4[1])
            && self.pending.0 < 32
            && self.drive.valid()
            && self.sound.valid()
            && self.card.valid()
    }

    pub fn reset() -> Self {
        let mut cpu = Self {
            pc: RESET_VECTOR,
            next: RESET_VECTOR + 4,
            ..Self::default()
        };
        cpu.dma[7] = 1; // DMA interrupt enable
        cpu.cop[15] = 0x1f;
        cpu.cop[12] = 1 << 22;
        cpu
    }

    fn read(&mut self, mem: &Memory, io: &Io, p: u32, n: usize) -> Result<u32, String> {
        if !(p as usize).is_multiple_of(n) {
            return Err(format!("unaligned read {p:#010x}"));
        }
        let value = match p {
            0..=0x1fffff | 0x1fc00000..=0x1fffffff => {
                let base = if p < 0x200000 { RAM + p } else { p };
                return Ok(match n {
                    1 => mem.read::<1>(base)?[0] as u32,
                    2 => u16::from_le_bytes(mem.read(base)?) as u32,
                    _ => u32::from_le_bytes(mem.read(base)?),
                });
            }
            0x1d000000 | 0x1d000010 | 0x1d000020 | 0x1d000030 => io.sif[((p >> 4) & 3) as usize],
            0x1f808408 if n == 4 => self.card.result,
            0x1f8010c0..=0x1f8010cb | 0x1f801500..=0x1f80150b => {
                self.sound.read(p & !3) >> ((p & 3) * 8)
            }
            0x1f900000..=0x1f9007ff
            | 0x1f801404
            | 0x1f80140c
            | 0x1f801414
            | 0x1f80141c
            | 0x1f801014 => self.sound.read(p),
            0x1f808200..=0x1f808280 => self.sio2.read(p - 0x1f808200, n)?,
            0x1f801680 if n == 4 => self.usb_extension,
            0x1f801600..=0x1f80165c if n == 4 => self.usb.read(p - 0x1f801600)?,
            0x1f402000..=0x1f40203f if n == 1 => self.drive.read(p)?,
            0x1f8010b0..=0x1f8010b8 if n == 4 => self.drive.read(p)?,
            0x1f801070 | 0x1f801074 => self.control[((p >> 2) & 3) as usize],
            0x1f801078 => std::mem::take(&mut self.control[2]),
            0x1f8010f0 | 0x1f8010f4 => self.dma[((p >> 2) & 3) as usize],
            0x1f801570..=0x1f80157c => self.dma[4 + ((p >> 2) & 3) as usize],
            0x1f801540..=0x1f801548 | 0x1f801550..=0x1f801558 if n == 4 => {
                self.sio2.dma[((p >> 4) & 1) as usize][((p >> 2) & 3) as usize]
            }
            0x1f801520..=0x1f80153c if n == 4 => {
                io.links[(p >> 4 & 1) as usize].iop[((p >> 2) & 3) as usize]
            }
            0x1f80146e if n == 2 => 0xffff, // No DEV9 expansion
            0x1f801490 => self.timer4[0],
            0x1f801494 => {
                let mode = self.timer4[1];
                self.timer4[1] &= !0x1800;
                mode
            }
            0x1f801498 => self.timer4[2],
            0x1f8014a0 | 0x1f8014a4 | 0x1f8014a8 => self.timer[((p >> 2) & 3) as usize],
            _ => return Err(format!("unmapped {n}-byte read {p:#010x}")),
        };
        Ok(value & (u32::MAX >> (32 - n * 8)))
    }

    fn write(
        &mut self,
        mem: &mut Memory,
        io: &mut Io,
        p: u32,
        value: u32,
        n: usize,
    ) -> Result<(), String> {
        if !(p as usize).is_multiple_of(n) {
            return Err(format!("unaligned write {p:#010x}"));
        }
        let value = value & (u32::MAX >> (32 - n * 8));
        match p {
            0..=0x1fffff => mem.write(RAM + p, &value.to_le_bytes()[..n])?,
            0x1d000010 => io.sif[1] = value,
            0x1d000020 => io.sif[2] &= !value,
            0x1d000030 => io.sif[3] |= value,
            0x1f402000..=0x1f40203f if n == 1 => self.drive.write(p, value)?,
            0x1f8010b0..=0x1f8010b8 if n == 4 => self.drive.write(p, value)?,
            0x1f801600..=0x1f80165c if n == 4 => self.usb.write(p - 0x1f801600, value)?,
            0x1f808400 if n == 4 => self.card.addr = value,
            0x1f808404 if n == 4 => self.card.len = value,
            0x1f808408 if n == 4 => self.card.command(mem, value),
            0x1f8010c0..=0x1f8010cb | 0x1f801500..=0x1f80150b => {
                let shift = (p & 3) * 8;
                let mask = (u32::MAX >> (32 - n * 8)) << shift;
                let old = self.sound.read(p & !3);
                self.sound
                    .write(p & !3, (old & !mask) | ((value << shift) & mask))?;
            }
            0x1f900000..=0x1f9007ff
            | 0x1f801404
            | 0x1f80140c
            | 0x1f801414
            | 0x1f80141c
            | 0x1f801014 => self.sound.write(p, value)?,
            0x1f808200..=0x1f808280 => {
                if self.sio2.write(p - 0x1f808200, value, n)? {
                    if self.sio2.transfer(&mut mem.iop_ram, 1)? && self.dma[5] & (1 << 21) != 0 {
                        self.dma[5] |= 1 << 29;
                    }
                    self.control[0] |= 1 << 17;
                }
            }
            0x1f801680 if n == 4 => self.usb_extension = value,
            0x1f802080 => crate::io::capture_console(&mut self.output, value),
            0x1f801070 => self.control[0] &= value,
            0x1f801074 | 0x1f801078 => self.control[((p >> 2) & 3) as usize] = value,
            0x1f8010f0 => self.dma[0] = value,
            0x1f8010f4 => self.dma[1] = (self.dma[1] & !value & 0x7f000000) | (value & 0x00ffffff),
            0x1f801574 => self.dma[5] = (self.dma[5] & !value & 0x3f000000) | (value & 0x003fffff),
            0x1f801570..=0x1f80157c => self.dma[4 + ((p >> 2) & 3) as usize] = value,
            0x1f801540..=0x1f801548 | 0x1f801550..=0x1f801558 if n == 4 => {
                self.sio2.dma[((p >> 4) & 1) as usize][((p >> 2) & 3) as usize] = value
            }
            0x1f801520..=0x1f80153c if n == 4 => {
                io.links[(p >> 4 & 1) as usize].iop[((p >> 2) & 3) as usize] = value
            }
            0x1f801490 => self.timer4[0] = value,
            0x1f801494 => self.timer4 = [0, value & 0x63ff, self.timer4[2], 0],
            0x1f801498 => self.timer4[2] = value,
            0x1f8014a0 | 0x1f8014a4 | 0x1f8014a8 => self.timer[((p >> 2) & 3) as usize] = value,
            _ => return Err(format!("unmapped {n}-byte write {p:#010x}={value:#010x}")),
        }
        Ok(())
    }

    pub fn vblank(&mut self, start: bool) {
        self.control[0] |= if start { 1 } else { 1 << 11 };
    }

    fn exception(&mut self, pc: u32, delay: bool, code: u32) {
        let s = self.cop[12];
        self.cop[12] = (s & !63) | ((s << 2) & 63);
        self.cop[13] = (self.cop[13] & 0xff00) | (code << 2) | ((delay as u32) << 31);
        self.cop[14] = if delay { pc.wrapping_sub(4) } else { pc };
        self.pc = if s & 0x400000 != 0 {
            0xbfc00180
        } else {
            0x80000080
        };
        self.next = self.pc + 4;
        self.delay = false;
    }

    fn tick_dma(&mut self, mem: &mut Memory, io: &mut Io) -> Result<(), String> {
        // DPCR2 channels 9/10 bridge IOP and EE. DPCR channel 3 reads CDVD.

        if self.dma[6] & 1 != 0 {
            if self.sio2.dma[0][2] & (1 << 24) != 0
                && self.sio2.transfer(&mut mem.iop_ram, 0)?
                && self.dma[5] & (1 << 20) != 0
            {
                self.dma[5] |= 1 << 28;
            }
            if io.links.iter().any(crate::sif::Link::active) {
                let done = io.tick_sif(mem, self.dma[4])?;
                self.dma[5] |= (done & (self.dma[5] >> 16)) << 24;
            }
        }
        if self.drive.sector_wait != 0 {
            self.drive.advance_idle(1);
        } else if self.dma[0] & 0x8000 != 0
            && self.dma[6] & 1 != 0
            && self.drive.transferring()
            && self.drive.tick(mem)?
            && self.dma[1] & (1 << 19) != 0
        {
            self.dma[1] |= 1 << 27;
        }
        if self.drive.interrupt() {
            self.control[0] |= 1 << 2
        }
        let pending = (self.dma[1] | self.dma[5]) & 0x7f000000 != 0;
        self.dma[1] &= 0x7fffffff;
        if self.dma[1] & 0x8000 != 0
            || (pending && self.dma[1] & 0x800000 != 0 && self.dma[7] & 1 != 0)
        {
            self.dma[1] |= 1 << 31;
            if self.dma[7] & 2 == 0 {
                self.control[0] |= 1 << 3;
            }
        }
        Ok(())
    }

    fn interrupt_asserted(&self) -> bool {
        self.control[0] & self.control[1] != 0 && self.control[2] & 1 != 0
    }

    // The EE scheduler only enters this path with both SIF links idle.
    fn quiet_ticks(&self, limit: u32) -> u32 {
        // An interrupt can stay pending throughout its handler. Only a
        // change to Cause.IP2 or a deliverable interrupt requires step().
        // The RAM batch stops before COP0 and interrupt controller accesses.
        let asserted = self.interrupt_asserted();
        if asserted != (self.cop[13] & 0x400 != 0)
            || (asserted && self.cop[12] & 0x401 == 0x401)
            || self.drive.interrupt()
            || self.sio2.dma[0][2] & (1 << 24) != 0
            || (self.dma[1] | self.dma[5]) & 0xff000000 != 0
            || self.dma[1] & 0x8000 != 0
        {
            return 0;
        }
        let [count, mode, target, phase] = self.timer4;
        let divisor = Self::timer4_divisor(mode);
        let until = |v: u32| v.wrapping_sub(count).wrapping_sub(1);
        let increments = until(target).min(until(0));
        let timer4 = increments
            .saturating_mul(divisor)
            .saturating_add(divisor - 1)
            .saturating_sub(phase);
        let timer5 = self.timer[2].wrapping_sub(self.timer[0]).wrapping_sub(1);
        limit
            .min(timer4)
            .min(timer5)
            .min(self.drive.quiet_ticks())
            .min(self.sound.quiet_ticks())
            .min(self.usb.quiet_ticks())
    }

    fn advance_devices(&mut self, ticks: u32) {
        let [count, mode, _, phase] = &mut self.timer4;
        let divisor = Self::timer4_divisor(*mode);
        let elapsed = *phase + ticks;
        *phase = elapsed % divisor;
        *count += elapsed / divisor;
        self.timer[0] = self.timer[0].wrapping_add(ticks);
        self.drive.advance_idle(ticks);
        self.usb.advance_idle(ticks);
        self.sound.advance_idle(ticks);
    }

    // A complete NOP / J back / NOP loop restores both PCs and delay flags.
    #[inline(always)]
    fn idle_loop(&self, mem: &Memory) -> bool {
        let p = kernel_alias(self.pc) as usize;
        if self.delay
            || self.pending != (0, 0)
            || self.pc & 3 != 0
            || self.next != self.pc.wrapping_add(4)
            || p > mem.iop_ram.len() - 12
        {
            return false;
        }
        let code = &mem.iop_ram[p..p + 12];
        let jump = 0x0800_0000 | ((self.pc >> 2) & 0x03ff_ffff);
        code[..4] == [0; 4] && code[4..8] == jump.to_le_bytes() && code[8..] == [0; 4]
    }

    // Only called with SIF idle. No device can observe the IOP registers
    // before the first event, and the scheduler fences EE writes to IOP RAM.
    #[inline(always)]
    pub fn idle_ticks(&mut self, mem: &Memory, limit: u32, clocks: &mut DeviceClocks) -> u32 {
        if limit >= 3 && self.idle_loop(mem) {
            self.sync_devices(clocks);
            self.quiet_ticks(limit)
        } else {
            0
        }
    }

    pub fn advance_idle_loop(&mut self, ticks: u32) {
        self.advance_devices(ticks);
        // The EE can stop on any instruction, including the jump delay slot.
        let start = self.pc;
        match ticks % 3 {
            1 => {
                self.pc = start + 4;
                self.next = start + 8;
            }
            2 => {
                self.pc = start + 8;
                self.next = start;
                self.delay = true;
            }
            _ => {}
        }
    }

    // Fetch the live word each time, even within a batch: EE stores
    // and DMA may replace it between consecutive IOP instructions.
    #[inline]
    fn ram_instruction(&self, mem: &Memory) -> Option<u32> {
        let p = kernel_alias(self.pc);
        if p >= 0x20_0000 || p & 3 != 0 || self.at_rpc_callback() {
            return None;
        }
        let op = u32::from_le_bytes(mem.iop_ram.as_chunks::<4>().0[p as usize / 4]);
        match op >> 26 {
            0..=15 => Some(op),
            0x20..=0x2e => {
                // Use the pre-load-delay base register, as in instruction().
                let base = self.regs[(op >> 21 & 31) as usize];
                (kernel_alias(base.wrapping_add(op as i16 as u32)) < 0x20_0000).then_some(op)
            }
            _ => None,
        }
    }

    // A quiet window belongs to one EE batch with both SIF links idle.
    // Only device clocks are deferred. RAM, PCs and load delays stay live.
    #[inline(always)]
    pub fn step_batched(
        &mut self,
        mem: &mut Memory,
        io: &mut Io,
        clocks: &mut DeviceClocks,
    ) -> Result<(), String> {
        if clocks.elapsed == clocks.limit {
            self.sync_devices(clocks);
            clocks.limit = self.quiet_ticks(u32::MAX);
        }
        if clocks.limit != 0
            && let Some(op) = self.ram_instruction(mem)
        {
            clocks.elapsed += 1;
            let delay = std::mem::take(&mut self.delay);
            return self.instruction(mem, io, self.pc, delay, op);
        }
        self.sync_devices(clocks);
        self.step(mem, io)
    }

    #[inline]
    pub fn sync_devices(&mut self, clocks: &mut DeviceClocks) {
        if clocks.elapsed != 0 {
            self.advance_devices(clocks.elapsed);
        }
        *clocks = DeviceClocks::default();
    }

    // While the EE waits, execute RAM instructions up to the next device
    // event. Leave MMIO, COP0 and event cycles to step() with clocks current.
    pub fn run_quiet(&mut self, mem: &mut Memory, io: &mut Io, limit: u32) -> Result<u32, String> {
        let bound = self.quiet_ticks(limit);
        if bound < 3 {
            return Ok(0);
        }
        if self.idle_loop(mem) {
            self.advance_idle_loop(bound);
            return Ok(bound);
        }
        let mut ticks = 0;
        while ticks < bound {
            let pc = self.pc;
            let Some(op) = self.ram_instruction(mem) else {
                break;
            };
            ticks += 1;
            let delay = std::mem::take(&mut self.delay);
            if let Err(e) = self.instruction(mem, io, pc, delay, op) {
                self.advance_devices(ticks);
                return Err(format!("IOP at {pc:#010x}: {e}"));
            }
            if delay && self.pc == pc.wrapping_sub(8) {
                break; // Recheck for an idle loop after its delay slot.
            }
        }
        self.advance_devices(ticks);
        Ok(ticks)
    }

    // OpenPS2BIOS sceSifExecRequest keeps the server in s0 and calls
    // through t9. Leave callback entry to step so EE writes end idle skips.
    fn at_rpc_callback(&self) -> bool {
        self.pc == self.regs[25] && self.pc != 0 && self.regs[16] != 0 && self.regs[31] != 0
    }

    pub fn step(&mut self, mem: &mut Memory, io: &mut Io) -> Result<(), String> {
        let pc = self.pc;
        let delay = std::mem::take(&mut self.delay);
        self.tick_dma(mem, io)?;
        if self.sound.quiet_ticks() != 0 {
            self.sound.advance_idle(1);
        } else {
            let done = self.sound.transfer_dma(mem)?;
            let stream1_done = self.sound.tick(mem)?;
            if (self.sound.finish_stream0() || done & 1 != 0) && self.dma[1] & (1 << 20) != 0 {
                self.dma[1] |= 1 << 28;
            }
            if (stream1_done || done & 2 != 0) && self.dma[5] & 0x10000 != 0 {
                self.dma[5] |= 1 << 24;
            }
        }
        if self.usb.tick(mem)? {
            self.control[0] |= 1 << 22;
        }
        // Timer 4 supplies module callbacks. Mode reads clear compare/overflow flags.
        let [count, mode, target, phase] = &mut self.timer4;
        let divisor = Self::timer4_divisor(*mode);
        *phase = phase.wrapping_add(1);
        if *phase >= divisor {
            *phase = 0;
            *count = count.wrapping_add(1);
            let events = (u32::from(*count == *target) << 4) | (u32::from(*count == 0) << 5);
            *mode |= events << 7;
            if *mode & events != 0 {
                self.control[0] |= 1 << 15;
                if *mode & 64 == 0 {
                    *mode &= !events;
                }
            }
            if *count == *target && *mode & 8 != 0 {
                *count = 0;
            }
        }
        // IOP timer 5, unscaled system clock and target IRQ.
        self.timer[0] = self.timer[0].wrapping_add(1);
        if self.timer[0] == self.timer[2] && self.timer[1] & 0x10 != 0 {
            self.control[0] |= 1 << 16;
            if self.timer[1] & 8 != 0 {
                self.timer[0] = 0;
            }
            if self.timer[1] & 64 == 0 {
                self.timer[1] &= !16;
            }
        }
        self.cop[13] &= !0x400;
        if self.interrupt_asserted() {
            self.cop[13] |= 0x400;
            if self.cop[12] & 0x401 == 0x401 {
                let (r, v) = std::mem::take(&mut self.pending);
                if r != 0 {
                    self.regs[r] = v
                }
                self.exception(pc, delay, 0);
                return Ok(());
            }
        }
        if !delay
            && self.at_rpc_callback()
            && self.pending.0 == 0
            // Confirm the JALR t9 call site, not just a matching code address.
            && mem.iop_ram.get(kernel_alias(self.regs[31].wrapping_sub(8)) as usize..)
                .is_some_and(|code| code.starts_with(&0x0320_f809u32.to_le_bytes()))
            && self.card.module_call(
                mem,
                self.regs[16],
                pc,
                [self.regs[4], self.regs[5], self.regs[6]],
            )
        {
            // The firmware sends the returned buffer over SIF0 and handles
            // synchronous and asynchronous RPC completion normally.
            self.regs[2] = self.regs[5];
            self.pc = self.regs[31];
            self.next = self.pc.wrapping_add(4);
            return Ok(());
        }
        // Most instruction fetches hit aligned IOP RAM. Read the live
        // word directly so DMA and self-modifying code remain visible.
        let p = kernel_alias(pc);
        let op = if p < 0x20_0000 && p & 3 == 0 {
            u32::from_le_bytes(mem.iop_ram.as_chunks::<4>().0[p as usize / 4])
        } else {
            self.read(mem, io, p, 4)?
        };
        self.instruction(mem, io, pc, delay, op)
    }

    fn instruction(
        &mut self,
        mem: &mut Memory,
        io: &mut Io,
        pc: u32,
        delay: bool,
        op: u32,
    ) -> Result<(), String> {
        let k = op >> 26;
        let rs = ((op >> 21) & 31) as usize;
        let rt = ((op >> 16) & 31) as usize;
        let rd = ((op >> 11) & 31) as usize;
        let sh = (op >> 6) & 31;
        let (a, b) = (self.regs[rs], self.regs[rt]);
        let imm = op as i16 as u32;
        let addr = kernel_alias(a.wrapping_add(imm));
        self.pc = self.next;
        self.next = self.next.wrapping_add(4);
        let link = pc.wrapping_add(8);
        // Loads retire after the next instruction reads its operands.
        let (reg, val) = std::mem::take(&mut self.pending);
        if reg != 0 {
            self.regs[reg] = val
        }
        if op == 0 {
            return Ok(());
        }
        let bad = || format!("unsupported instruction {op:#010x}");
        let mut dest = rt;
        let value = match k {
            0 => {
                dest = rd;
                match op & 63 {
                    0 => b << sh,
                    2 => b >> sh,
                    3 => ((b as i32) >> sh) as u32,
                    4 => b << (a & 31),
                    6 => b >> (a & 31),
                    7 => ((b as i32) >> (a & 31)) as u32,
                    8 | 9 => {
                        self.delay = true;
                        self.next = a;
                        if op & 1 == 0 {
                            return Ok(());
                        }
                        link
                    }
                    12 => {
                        self.exception(pc, delay, 8);
                        return Ok(());
                    }
                    16 => self.hi,
                    17 => {
                        self.hi = a;
                        return Ok(());
                    }
                    18 => self.lo,
                    19 => {
                        self.lo = a;
                        return Ok(());
                    }
                    24 | 25 => {
                        let product = if op & 1 == 0 {
                            (a as i32 as i64 * b as i32 as i64) as u64
                        } else {
                            a as u64 * b as u64
                        };
                        self.lo = product as u32;
                        self.hi = (product >> 32) as u32;
                        return Ok(());
                    }
                    26 | 27 => {
                        (self.lo, self.hi) = if b == 0 {
                            (
                                if op & 1 == 0 && (a as i32) < 0 {
                                    1
                                } else {
                                    u32::MAX
                                },
                                a,
                            )
                        } else if op & 1 == 0 {
                            (
                                (a as i32).wrapping_div(b as i32) as u32,
                                (a as i32).wrapping_rem(b as i32) as u32,
                            )
                        } else {
                            (a / b, a % b)
                        };
                        return Ok(());
                    }
                    32 => (a as i32).checked_add(b as i32).ok_or("ADD overflow")? as u32,
                    33 => a.wrapping_add(b),
                    34 => (a as i32).checked_sub(b as i32).ok_or("SUB overflow")? as u32,
                    35 => a.wrapping_sub(b),
                    36 => a & b,
                    37 => a | b,
                    38 => a ^ b,
                    39 => !(a | b),
                    42 => ((a as i32) < (b as i32)) as u32,
                    43 => (a < b) as u32,
                    // Integer divide guards emitted by MIPS toolchains (TEQ).
                    0x34 => {
                        if a == b {
                            self.exception(pc, delay, 13);
                        }
                        return Ok(());
                    }
                    _ => return Err(bad()),
                }
            }
            2 | 3 => {
                self.delay = true;
                self.next = (pc.wrapping_add(4) & 0xf0000000) | ((op & 0x03ffffff) << 2);
                dest = if k == 3 { 31 } else { 0 };
                link
            }
            1 | 4..=7 => {
                self.delay = true;
                let take = match k {
                    1 if matches!(rt, 0 | 1 | 16 | 17) => {
                        if rt & 16 != 0 {
                            self.regs[31] = link
                        }
                        ((a as i32) < 0) == (rt & 1 == 0)
                    }
                    4 => a == b,
                    5 => a != b,
                    6 => (a as i32) <= 0,
                    7 => (a as i32) > 0,
                    _ => return Err(bad()),
                };
                if take {
                    self.next = pc.wrapping_add(4).wrapping_add(imm << 2)
                }
                return Ok(());
            }
            8 => (a as i32).checked_add(imm as i32).ok_or("ADDI overflow")? as u32,
            9 => a.wrapping_add(imm),
            10 => ((a as i32) < (imm as i32)) as u32,
            11 => (a < imm) as u32,
            12 => a & op & 65535,
            13 => a | (op & 65535),
            14 => a ^ (op & 65535),
            15 => op << 16,
            16 => {
                match rs {
                    0 => self.pending = (rt, self.cop[rd]),
                    4 => {
                        if rd != 15 {
                            self.cop[rd] = b
                        }
                    }
                    16 if op == 0x42000010 => {
                        let s = self.cop[12];
                        self.cop[12] = (s & !15) | ((s >> 2) & 15);
                    }
                    _ => return Err(bad()),
                }
                return Ok(());
            }
            0x20..=0x26 => {
                let v = match k {
                    0x20 => self.read(mem, io, addr, 1)? as i8 as u32,
                    0x21 => self.read(mem, io, addr, 2)? as i16 as u32,
                    0x22 | 0x26 => merge_load(
                        self.read(mem, io, addr & !3, 4)?,
                        self.regs[rt],
                        addr,
                        k == 0x22,
                    ),
                    0x23 => self.read(mem, io, addr, 4)?,
                    0x24 => self.read(mem, io, addr, 1)?,
                    _ => self.read(mem, io, addr, 2)?,
                };
                self.pending = (rt, v);
                return Ok(());
            }
            0x28 | 0x29 | 0x2b => {
                self.write(
                    mem,
                    io,
                    addr,
                    b,
                    match k {
                        0x28 => 1,
                        0x29 => 2,
                        _ => 4,
                    },
                )?;
                return Ok(());
            }
            0x2a | 0x2e if addr < 0x200000 => {
                let bytes = b.to_le_bytes();
                let (start, slice) = partial_store(&bytes, addr, k == 0x2a);
                mem.write(RAM + start, slice)?;
                return Ok(());
            }
            _ => return Err(bad()),
        };
        if dest != 0 {
            self.regs[dest] = value
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_card_rpc_uses_registered_server_and_returns_to_sif() {
        let mut io = Io::new();
        let mut mem = Memory::new(vec![0; crate::RAM_BYTES], vec![]);
        let mut iop = Iop::reset();
        let mut invoke = |sid: u32, port: u32, cmd: u32| {
            // SifRpcServerData for GetInfo, with the request in IOP RAM.
            let desc = [sid, 0x500, 0x300, 48, 0, 0, 0, 0, 0, cmd, 0x4000, 4];
            mem.write(RAM + 0x100, desc.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            mem.write(
                RAM + 0x300,
                [0, port, 0, 1, 1, 1, 0, 0x6000]
                    .map(u32::to_le_bytes)
                    .as_flattened(),
            )
            .unwrap();
            mem.write(RAM + 0x200, &0x0320_f809u32.to_le_bytes())
                .unwrap();
            iop.pc = 0x200;
            iop.next = 0x204;
            iop.regs[16] = 0x100;
            iop.regs[25] = 0x500;
            iop.regs[4..7].copy_from_slice(&[cmd, 0x300, 48]);
            iop.step(&mut mem, &mut io).unwrap();
            iop.step(&mut mem, &mut io).unwrap();
            assert_eq!(iop.run_quiet(&mut mem, &mut io, 16).unwrap(), 0);
            iop.step(&mut mem, &mut io).unwrap();
            (
                iop.pc,
                iop.regs[2],
                i32::from_le_bytes(mem.read(RAM + 0x300).unwrap()),
                mem.ram[0x6000],
            )
        };
        assert_eq!(invoke(0x8000_0400, 0, 0xfe), (0x504, 0, 0, 0));
        assert_eq!(invoke(0x8000_0401, 0, 1), (0x504, 0, 0, 0));
        assert_eq!(invoke(0x8000_0400, 0, 1), (0x208, 0x300, 0, 2));
        assert_eq!(invoke(0x8000_0400, 1, 1), (0x208, 0x300, -12, 0));
    }

    #[test]
    fn full_console_captures_do_not_fault_either_cpu() {
        let mut io = Io::new();
        let mut iop = Iop::reset();
        let mut mem = Memory::new(vec![], vec![]);
        for value in 0..=65536 {
            io.write(0x1000_f180, value).unwrap();
            iop.write(&mut mem, &mut io, 0x1f802080, value, 1).unwrap();
        }
        assert_eq!(io.console.len(), 65536);
        assert_eq!(io.console.last(), Some(&255));
        assert_eq!(iop.output, io.console);
    }

    #[test]
    fn ram_fetch_observes_replaced_instructions_and_checks_alignment() {
        let mut io = Io::new();
        let mut mem = Memory::new(vec![], vec![]);
        let mut cpu = Iop::reset();
        for value in [7, 42] {
            cpu.pc = 0x8000_0000;
            cpu.next = cpu.pc + 4;
            mem.write(RAM, &(0x24080000u32 | value).to_le_bytes())
                .unwrap();
            cpu.step(&mut mem, &mut io).unwrap();
            assert_eq!(cpu.regs[8], value);
        }
        cpu.pc = 2;
        assert!(
            cpu.step(&mut mem, &mut io)
                .unwrap_err()
                .contains("unaligned")
        );
    }

    #[test]
    fn load_delay_and_syscall_in_branch_delay_slot() {
        let words = [
            0x24080007u32,
            0x8c080000,
            0x01004821,
            0x01005021,
            0x10000001,
            12,
        ];
        let mut mem = Memory::new(vec![], words.iter().flat_map(|v| v.to_le_bytes()).collect());
        mem.write(RAM, &[42]).unwrap();
        let mut iop = Iop::reset();
        let mut io = Io::new();
        for _ in words {
            iop.step(&mut mem, &mut io).unwrap();
        }
        assert_eq!(iop.regs[9], 7);
        assert_eq!(iop.regs[10], 42);
        assert_eq!(iop.pc, 0xbfc00180);
        assert_eq!(iop.cop[13], 0x80000020);
        assert_eq!(iop.cop[14], RESET_VECTOR + 16);
    }
    #[test]
    fn usb_and_vblank_interrupts_reach_iop_status() {
        let mut mem = Memory::new(vec![], vec![0; 16]);
        let mut iop = Iop::reset();
        let mut io = Io::new();
        iop.vblank(true);
        iop.vblank(false);
        assert_eq!(iop.control[0], 1 | (1 << 11));
        for (off, v) in [(0x10, 0x80000040), (0x54, 16)] {
            iop.write(&mut mem, &mut io, 0x1f801600 + off, v, 4)
                .unwrap();
        }
        iop.step(&mut mem, &mut io).unwrap();
        assert_ne!(iop.control[0] & (1 << 22), 0);
        iop.write(&mut mem, &mut io, 0x1f80160c, 64, 4).unwrap();
        iop.write(&mut mem, &mut io, 0x1f801070, 0, 4).unwrap();
        iop.step(&mut mem, &mut io).unwrap();
        assert_eq!(iop.control[0], 0);
    }

    #[test]
    fn timer4_divider_and_read_to_clear_compare_status() {
        let mut mem = Memory::new(vec![], vec![0; 64]);
        let mut iop = Iop::reset();
        let mut io = Io::new();
        iop.write(&mut mem, &mut io, 0x1f801498, 2, 4).unwrap();
        iop.write(&mut mem, &mut io, 0x1f801494, 0x2058, 4).unwrap();
        for _ in 0..15 {
            iop.step(&mut mem, &mut io).unwrap();
        }
        assert_eq!(iop.control[0] & (1 << 15), 0);
        iop.step(&mut mem, &mut io).unwrap();
        assert_ne!(iop.control[0] & (1 << 15), 0);
        assert_eq!(iop.timer4[0], 0);
        assert_eq!(iop.read(&mem, &io, 0x1f801494, 4).unwrap(), 0x2858);
        assert_eq!(iop.read(&mem, &io, 0x1f801494, 4).unwrap(), 0x2058);
    }
    #[test]
    fn masked_interrupt_batches_stop_at_status_write_and_cause_transitions() {
        let mut mem = Memory::new(vec![], vec![]);
        let mut io = Io::new();
        let mut iop = Iop::reset();
        iop.pc = 0;
        iop.next = 4;
        iop.control = [1, 1, 1];
        iop.cop[12] = 0x400; // IP2 enabled, global interrupts disabled
        iop.regs[8] = 0x401;
        mem.write(RAM + 20, &0x4088_6000u32.to_le_bytes()).unwrap(); // mtc0 t0,Status

        assert_eq!(iop.run_quiet(&mut mem, &mut io, 16).unwrap(), 0);
        iop.step(&mut mem, &mut io).unwrap();
        assert_ne!(iop.cop[13] & 0x400, 0);
        assert_eq!(iop.run_quiet(&mut mem, &mut io, 16).unwrap(), 4);
        assert_eq!(iop.pc, 20);
        iop.step(&mut mem, &mut io).unwrap();
        assert_eq!(iop.run_quiet(&mut mem, &mut io, 16).unwrap(), 0);
        iop.step(&mut mem, &mut io).unwrap();
        assert_eq!(iop.cop[14], 24);
        assert_eq!(iop.pc, 0x8000_0080);

        iop.control[2] = 0;
        assert_eq!(iop.quiet_ticks(16), 0);
        iop.step(&mut mem, &mut io).unwrap();
        assert_eq!(iop.cop[13] & 0x400, 0);
        assert_eq!(iop.quiet_ticks(16), 16);
    }

    #[test]
    fn timer_target_interrupt_saves_interrupted_pc() {
        let mut mem = Memory::new(vec![], vec![0; 8]);
        let mut iop = Iop::reset();
        let mut io = Io::new();
        iop.cop[12] = 0x401;
        iop.timer = [0, 0x58, 2];
        iop.control = [0, 1 << 16, 1];
        iop.step(&mut mem, &mut io).unwrap();
        iop.step(&mut mem, &mut io).unwrap();
        assert_eq!(iop.pc, 0x80000080);
        assert_eq!(iop.cop[14], RESET_VECTOR + 4);
        assert_eq!(iop.timer[0], 0);
        assert_eq!(iop.cop[12] & 1, 0);
    }
}
