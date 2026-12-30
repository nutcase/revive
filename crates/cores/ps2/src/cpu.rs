use crate::{Machine, io::GIF_FIFO};

fn sx(value: u32) -> u64 {
    value as i32 as u64
}

// Both integer pipelines have independent sign-extended HI/LO pairs.
fn mul_div(op: u32, x: u32, y: u32) -> (u64, u64) {
    if op & 2 == 0 {
        let p = if op & 1 == 0 {
            ((x as i32 as i64) * (y as i32 as i64)) as u64
        } else {
            x as u64 * y as u64
        };
        (sx((p >> 32) as u32), sx(p as u32))
    } else {
        let (q, r) = if op & 1 == 0 {
            let (x, y) = (x as i32, y as i32);
            if y == 0 {
                (if x < 0 { 1 } else { u32::MAX }, x as u32)
            } else {
                (x.wrapping_div(y) as u32, x.wrapping_rem(y) as u32)
            }
        } else if let Some(q) = x.checked_div(y) {
            (q, x % y)
        } else {
            (u32::MAX, x)
        };
        (sx(r), sx(q))
    }
}

#[inline(always)]
fn packed(op: u32, x: u128, y: u128, sa: u32) -> Result<u128, String> {
    let result = match (op & 63, (op >> 6) & 31) {
        (kind @ (0x34 | 0x36 | 0x37 | 0x3c | 0x3e | 0x3f), shift) => {
            // Parallel logical / arithmetic shifts never carry between lanes.
            let width = if kind & 8 == 0 { 16 } else { 32 };
            let shift = shift & (width - 1);
            let mask = (1u128 << width) - 1;
            let mut out = 0;
            for bit in (0..128).step_by(width as usize) {
                let x = (y >> bit) & mask;
                let value = match kind & 3 {
                    0 => x << shift,
                    2 => x >> shift,
                    _ => ((x << (128 - width)) as i128 >> (128 - width + shift)) as u128,
                };
                out |= (value & mask) << bit;
            }
            out
        }
        (0x08, sub @ (19 | 23 | 27)) => {
            // PPACW/H/B concatenate even lanes of RT then RS.
            let width = 32 >> ((sub - 19) / 4);
            let mask = (1u128 << width) - 1;
            let compact = |a: u128| {
                (0..64 / width).fold(0u128, |v, i| {
                    v | (((a >> (i * width * 2)) & mask) << (i * width))
                })
            };
            compact(y) | (compact(x) << 64)
        }
        (0x09, 30) if (op >> 21) & 31 == 0 => {
            // PEXEW exchanges words 0 and 2, preserving both odd words.
            const EVEN: u128 = 0x0000_0000_ffff_ffff_0000_0000_ffff_ffff;
            (y & !EVEN) | (y.rotate_left(64) & EVEN)
        }
        (0x09, 31) => {
            (y & (!0u128 << 96)) | ((y >> 32) & u64::MAX as u128) | ((y & 0xffffffff) << 64)
        } // PROT3W
        (0x09, 18) => x & y,                                   // PAND
        (0x09, 19) => x ^ y,                                   // PXOR
        (0x29, 18) => x | y,                                   // POR
        (0x29, 19) => !(x | y),                                // PNOR
        (0x09, 14) => (x << 64) | u128::from(y as u64),        // PCPYLD
        (0x29, 14) => (y & !u128::from(u64::MAX)) | (x >> 64), // PCPYUD
        // PCPYH broadcasts the first halfword of each doubleword.
        (0x29, 27) => (y & 0x0000_0000_0000_ffff_0000_0000_0000_ffff) * 0x0001_0001_0001_0001,
        (0x28, 27) => {
            // QFSRV
            let bits = (sa & 15) * 8;
            if bits == 0 {
                y
            } else {
                (y >> bits) | (x << (128 - bits))
            }
        }
        (0x08, sub @ (0 | 1 | 4 | 5 | 8 | 9)) | (0x28, sub @ (16 | 20 | 24)) => {
            // PADD/PSUB wrap each lane. PADDU saturates unsigned sums.
            let width = 32 >> ((sub & 15) / 4);
            let mask = (1u128 << width) - 1;
            let mut result = 0;
            for i in 0..128 / width {
                let shift = i * width;
                let a = (x >> shift) & mask;
                let b = (y >> shift) & mask;
                let lane = if sub >= 16 {
                    (a + b).min(mask)
                } else if sub & 1 == 0 {
                    (a + b) & mask
                } else {
                    a.wrapping_sub(b) & mask
                };
                result |= lane << shift;
            }
            result
        }
        (kind @ (0x08 | 0x28), sub @ (18 | 22 | 26)) => {
            // PEXTL / PEXTU interleave lanes from the low or high halves.
            let width = 32 >> ((sub - 18) / 4);
            let mask = (1u128 << width) - 1;
            let start = if kind == 8 { 0 } else { 64 };
            let mut result = 0;
            for i in 0..64 / width {
                let shift = start + i * width;
                let pair = (((x >> shift) & mask) << width) | ((y >> shift) & mask);
                result |= pair << (i * 2 * width);
            }
            result
        }
        _ => return Err(format!("unsupported MMI {op:#010x}")),
    };
    Ok(result)
}

// Keep the instruction stream local across a batch. Slow instructions
// and interrupt dispatch still use the architectural state in Machine.
#[derive(Clone, Copy)]
pub(super) struct Cursor {
    pub pc: u32,
    next: u32,
    pub delay: bool,
}

impl Cursor {
    pub fn from_machine(ee: &Machine) -> Self {
        Self {
            pc: ee.pc,
            next: ee.next_pc,
            delay: ee.delay,
        }
    }

    pub fn commit(self, ee: &mut Machine) {
        (ee.pc, ee.next_pc, ee.delay) = (self.pc, self.next, self.delay);
    }

    #[inline(always)]
    fn advance(&mut self) {
        self.pc = self.next;
        self.next = self.next.wrapping_add(4);
        self.delay = false;
    }

    #[inline(always)]
    fn branch(&mut self, take: bool, likely: bool, target: u32) {
        if !take && likely {
            self.advance();
        } else {
            self.delay = true;
            if take {
                self.next = target;
            }
        }
    }
}

// Cache only the translated instruction page. Fetch the current word
// directly so stores through aliases never require line invalidation.
pub(super) struct InstructionCache {
    page: u32,
    physical: u32,
}

impl InstructionCache {
    pub fn new() -> Self {
        Self {
            page: u32::MAX,
            physical: 0,
        }
    }

    #[inline(always)]
    fn translate(&mut self, ee: &mut Machine, pc: u32) -> Result<u32, String> {
        if pc & !0xffc != self.page {
            if pc & 3 != 0 {
                return Err("unaligned instruction fetch".into());
            }
            self.page = pc & !4095;
            self.physical = ee.cop0.fetch_address(pc)? & !4095;
        }
        Ok(self.physical | (pc & 4095))
    }

    // The caller has counted the first instruction. Run through branches
    // within one translated page, up to the next event.
    #[inline(always)]
    pub fn execute_block<const DMA: bool>(
        &mut self,
        ee: &mut Machine,
        cursor: &mut Cursor,
        elapsed: &mut u32,
        until: u32,
        ticks: &mut u32,
    ) -> Result<bool, String> {
        let pc = cursor.pc;
        if DMA && ee.tick_graphics_dma(pc)? {
            return ee.finish_graphics_dma(cursor, ticks);
        }
        let at = self
            .translate(ee, pc)
            .map_err(|e| format!("EE at {pc:#010x}: {e}"))?;
        if at as usize >= crate::RAM_BYTES {
            return ee
                .execute_mapped(at, cursor, ticks)
                .map_err(|e| format!("EE at {pc:#010x}: {e}"));
        }
        // The JIT does not interleave DMA reads with guest stores.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let end = *elapsed + (until - *elapsed).min((4095 - (at & 4095)) / 4);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if !DMA
            && end - *elapsed + 1 >= crate::jit::MIN_WORDS
            && !cursor.delay
            && cursor.next == pc.wrapping_add(4)
            && let Some((count, next)) = ee.jit.run(
                pc,
                crate::jit::Memory {
                    ram: &mut ee.mem.ram,
                    cop0: &mut ee.cop0,
                    code: at as usize,
                },
                &mut ee.regs,
                end - *elapsed + 1,
            )
        {
            *elapsed += count - 1;
            *ticks = *elapsed;
            cursor.pc = next;
            cursor.next = next.wrapping_add(4);
            return Ok(false);
        }
        // Translation is constant across a page. Reload each instruction
        // from RAM so a store through any alias takes effect immediately.
        let page = pc & !4095;
        let sequential = pc >= 0x8000_0000;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let sequential = sequential || ee.jit.enabled();
        let offset = at.wrapping_sub(pc);
        loop {
            let current = cursor.pc;
            let index = (current.wrapping_add(offset) >> 2) as usize;
            let word = ee.mem.ram.as_chunks::<4>().0[index];
            *ticks = *elapsed;
            match ee.execute_word(u32::from_le_bytes(word), cursor, ticks) {
                Ok(false) => (),
                Ok(true) => return Ok(true),
                Err(e) => return Err(format!("EE at {current:#010x}: {e}")),
            }
            // Outside DMA the scheduler checks for kernel idle loops
            // after the branch delay slot. DMA can follow in-page branches.
            if *ticks == 0
                || *elapsed == until
                || cursor.pc & !0xffc != page
                || (!DMA && sequential && cursor.pc != current.wrapping_add(4))
            {
                return Ok(false);
            }
            *elapsed += 1;
            // Read DMA sources before the corresponding EE instruction,
            // even across branches and writes to the same page.
            if DMA && ee.tick_graphics_dma(cursor.pc)? {
                *ticks = *elapsed;
                return ee.finish_graphics_dma(cursor, ticks);
            }
        }
    }
}

impl Machine {
    // An interrupt on the completion tick can redirect this very fetch.
    #[inline(never)]
    fn finish_graphics_dma(
        &mut self,
        cursor: &mut Cursor,
        ticks: &mut u32,
    ) -> Result<bool, String> {
        self.sync_clocks(ticks);
        cursor.commit(self);
        let pc = cursor.pc;
        let result = self.execute_after_tick();
        *cursor = Cursor::from_machine(self);
        result.map_err(|e| format!("EE at {pc:#010x}: {e}"))
    }

    // Scalar instructions update only the low 64 bits of a 128-bit GPR.
    fn write64(&mut self, reg: usize, value: u64) {
        if reg != 0 {
            self.regs[reg] = (self.regs[reg] & (!0u128 << 64)) | value as u128;
        }
    }

    fn redirect(&mut self, pc: u32) {
        self.pc = pc;
        self.next_pc = pc.wrapping_add(4);
        self.delay = false;
    }

    fn branch(&mut self, condition: bool, likely: bool, target: u32) {
        let mut cursor = Cursor::from_machine(self);
        cursor.branch(condition, likely, target);
        cursor.commit(self);
    }

    fn vpu_stat(&self) -> u32 {
        // Microprograms complete immediately in guest time. VBS1 does
        // not depend on host worker progress. VIF writes and GIF output
        // stay ordered in their queues until the next synchronization.
        0
    }

    #[inline(always)]
    fn load<const N: usize>(&mut self, addr: u32, ticks: &mut u32) -> Result<u64, String> {
        if !(addr as usize).is_multiple_of(N) {
            return Err(format!("unaligned {N}-byte load at {addr:#010x}"));
        }
        let p = self.cop0.translate(addr, false)?;
        // Translation preserves the low page bits, so an aligned access
        // starting in main RAM fits in one complete N-byte chunk.
        if (p as usize) < crate::RAM_BYTES {
            let mut bytes = [0; 8];
            bytes[..N].copy_from_slice(&self.mem.ram.as_chunks::<N>().0[p as usize / N]);
            return Ok(u64::from_le_bytes(bytes));
        }
        self.load_non_ram::<N>(p, ticks)
    }

    // Keep scratchpad and device handling out of the RAM instruction loop.
    #[inline(never)]
    fn load_non_ram<const N: usize>(&mut self, p: u32, ticks: &mut u32) -> Result<u64, String> {
        // These registers are updated by the per-instruction DMA tick,
        // independent of deferred timers and the field clock. Polling
        // them cannot schedule an event or change the active channel.
        if N == 4
            && let Some(value) = self.io.read_graphics_dma(p)
        {
            return Ok(u64::from(value));
        }
        if matches!(p >> 16, 0x1000 | 0x1200) {
            self.sync_clocks(ticks);
        }
        if N == 8 && (0x10002000..0x10002038).contains(&p) {
            return Ok(u64::from(self.io.read(p)?) | (u64::from(self.io.read(p + 4)?) << 32));
        }
        if N == 4 && p >> 16 == 0x1000 {
            let mut value = self.io.read(p)?;
            if p == 0x1000_3c00 && self.io.vif1.reverse && self.gs.busdir {
                self.sync_gif()?;
                value |= self.gs.readback_qwords()? << 24;
            }
            return Ok(u64::from(value));
        }
        if matches!(N, 4 | 8) && p >> 16 == 0x1200 {
            self.sync_gif()?;
            return self.gs.read(p, N);
        }
        let mut bytes = [0; 8];
        bytes[..N].copy_from_slice(&self.mem.read::<N>(p)?);
        Ok(u64::from_le_bytes(bytes))
    }

    #[inline(always)]
    fn store<const N: usize>(
        &mut self,
        addr: u32,
        value: u64,
        ticks: &mut u32,
    ) -> Result<(), String> {
        if !(addr as usize).is_multiple_of(N) {
            return Err(format!("unaligned {N}-byte store at {addr:#010x}"));
        }
        let p = self.cop0.translate(addr, true)?;
        if (p as usize) < crate::RAM_BYTES {
            self.mem.ram.as_chunks_mut::<N>().0[p as usize / N]
                .copy_from_slice(&value.to_le_bytes()[..N]);
            return Ok(());
        }
        self.store_non_ram::<N>(p, value, ticks)
    }

    #[inline(never)]
    fn store_non_ram<const N: usize>(
        &mut self,
        p: u32,
        value: u64,
        ticks: &mut u32,
    ) -> Result<(), String> {
        if matches!(p >> 16, 0x1000 | 0x1200) {
            self.sync_clocks(ticks);
        }
        if matches!(N, 4 | 8) && p >> 16 == 0x1200 {
            self.sync_gif()?;
            return self.gs.write(p, value, N);
        }
        if p == 0x10003000 && N == 4 && value == 1 {
            self.sync_gif()?;
            return self.gs.reset_fifo();
        }
        if (N == 8 && (0x10002000..=0x10002038).contains(&p))
            || (N == 4 && p >> 16 == 0x1000)
            || (N == 1 && p == 0x1000_f180)
        {
            return self.io.write(p, value as u32);
        }
        self.write_memory(p, &value.to_le_bytes()[..N], ticks)
    }

    // The EE may replace the IOP's idle loop through the shared RAM window.
    // End the batch after this EE instruction, before the next IOP fetch.
    fn write_memory(&mut self, p: u32, data: &[u8], ticks: &mut u32) -> Result<(), String> {
        if (0x1c00_0000..0x1c20_0000).contains(&p) {
            self.sync_clocks(ticks);
        }
        self.mem.write(p, data)
    }

    fn special(
        &mut self,
        op: u32,
        a: u64,
        b: u64,
        rd: usize,
        pc: u32,
        delay: bool,
    ) -> Result<(), String> {
        let sh = (op >> 6) & 31;
        let x = a as u32;
        let y = b as u32;
        let result = match op & 63 {
            0x06 => sx(y >> (x & 31)),
            0x07 => ((y as i32) >> (x & 31)) as u64,
            0x09 => {
                self.branch(true, false, a as u32);
                self.write64(rd, sx(pc.wrapping_add(8)));
                return Ok(());
            }
            0x0a | 0x0b => {
                if (b == 0) == (op & 1 == 0) {
                    self.write64(rd, a);
                }
                return Ok(());
            }
            0x0c => {
                let vector = self.cop0.exception(pc, delay, 8);
                self.redirect(vector);
                return Ok(());
            }
            0x10 => self.hi,
            0x11 => {
                self.hi = a;
                return Ok(());
            }
            0x12 => self.lo,
            0x13 => {
                self.lo = a;
                return Ok(());
            }
            0x14 => b << (a & 63),
            0x16 => b >> (a & 63),
            0x17 => ((b as i64) >> (a & 63)) as u64,
            0x18..=0x1b => {
                (self.hi, self.lo) = mul_div(op, x, y);
                if op & 2 != 0 {
                    return Ok(());
                }
                self.lo
            }
            0x22 => sx((x as i32).checked_sub(y as i32).ok_or("SUB overflow")? as u32),
            0x26 => a ^ b,
            0x27 => !(a | b),
            0x2c => (a as i64).checked_add(b as i64).ok_or("DADD overflow")? as u64,
            0x28 => self.sa as u64,
            0x29 => {
                self.sa = x;
                return Ok(());
            }
            0x2e => (a as i64).checked_sub(b as i64).ok_or("DSUB overflow")? as u64,
            0x2f => a.wrapping_sub(b),
            0x34 | 0x36 => {
                if (a == b) == (op & 2 == 0) {
                    let vector = self.cop0.exception(pc, delay, 13);
                    self.redirect(vector);
                }
                return Ok(());
            }
            0x3a => b >> sh,
            0x3b => ((b as i64) >> sh) as u64,
            0x3e => b >> (sh + 32),
            0x3f => ((b as i64) >> (sh + 32)) as u64,
            _ => return Err(format!("unsupported SPECIAL instruction {op:#010x}")),
        };
        self.write64(rd, result);
        Ok(())
    }

    pub(super) fn execute(&mut self) -> Result<bool, String> {
        self.tick_devices()?;
        self.execute_after_tick()
    }

    pub(super) fn execute_after_tick(&mut self) -> Result<bool, String> {
        let (intc, dma) = self.io.pending();
        let pc = self.pc;
        let delay = self.delay;
        if self.cop0.interrupts(intc, dma) {
            let handler = self.cop0.exception(pc, delay, 0);
            self.redirect(handler);
            return Ok(false);
        }
        self.instruction(&mut 0)
    }

    fn instruction(&mut self, ticks: &mut u32) -> Result<bool, String> {
        let pc = self.pc;
        if pc & 3 != 0 {
            return Err("unaligned instruction fetch".into());
        }
        let p = self.cop0.fetch_address(pc)?;
        let op = u32::from_le_bytes(if (p as usize) < crate::RAM_BYTES {
            self.mem.ram.as_chunks::<4>().0[p as usize / 4]
        } else {
            self.mem.read(p)?
        });
        let mut cursor = Cursor::from_machine(self);
        let result = self.execute_word(op, &mut cursor, ticks);
        cursor.commit(self);
        result
    }

    // Keep the ROM and scratchpad path out of the sequential RAM loop.
    #[inline(never)]
    fn execute_mapped(
        &mut self,
        at: u32,
        cursor: &mut Cursor,
        ticks: &mut u32,
    ) -> Result<bool, String> {
        let op = u32::from_le_bytes(self.mem.read(at)?);
        self.execute_word(op, cursor, ticks)
    }

    // Keep common operations in the fetch loop. Single stepping and cached
    // execution share the same instruction semantics.
    #[inline(always)]
    fn execute_word(
        &mut self,
        op: u32,
        cursor: &mut Cursor,
        ticks: &mut u32,
    ) -> Result<bool, String> {
        let current = *cursor;
        cursor.advance();
        if op == 0 {
            return Ok(false);
        }
        let kind = op >> 26;
        let rt = (op >> 16 & 31) as usize;
        let rs = (op >> 21 & 31) as usize;
        let rd = (op >> 11 & 31) as usize;
        // ADDIU only reads rs.
        if kind == 9 {
            self.write64(
                rt,
                sx((self.regs[rs] as u32).wrapping_add_signed(op as i16 as i32)),
            );
            return Ok(false);
        }
        let x = self.regs[rs] as u64;
        let y = self.regs[rt] as u64;
        let mut dest = rt;
        let imm = op as i16 as i32;
        let addr = (x as u32).wrapping_add_signed(imm);
        let branch_target = || current.pc.wrapping_add(4).wrapping_add_signed(imm * 4);
        // Fold SPECIAL's function into the same dispatch as the primary
        // opcode. Use 0x40..=0x7f for SPECIAL (function + 0x40).
        let code = if kind == 0 {
            dest = rd;
            0x40 | (op & 63)
        } else {
            kind
        };
        let value = match code {
            0x40 => sx((y as u32) << ((op >> 6) & 31)),
            0x42 => sx((y as u32) >> ((op >> 6) & 31)),
            0x43 => ((y as i32) >> ((op >> 6) & 31)) as u64,
            0x48 => {
                cursor.branch(true, false, x as u32);
                return Ok(false);
            }
            0x44 => sx((y as u32) << (x & 31)),
            0x4f => return Ok(false), // SYNC: single coherent memory view
            0x6a => ((x as i64) < (y as i64)) as u64,
            0x63 => sx((x as u32).wrapping_sub(y as u32)),
            0x64 => x & y,
            0x6b => (x < y) as u64,
            0x78 => y << ((op >> 6) & 31),
            0x7c => y << (((op >> 6) & 31) + 32),
            0x60 => sx((x as i32).checked_add(y as i32).ok_or("ADD overflow")? as u32),
            0x61 => sx((x as u32).wrapping_add(y as u32)),
            0x65 => x | y,
            0x6d => x.wrapping_add(y),
            1 if rt & !0x13 == 0 => {
                if rt & 16 != 0 {
                    self.write64(31, sx(current.pc.wrapping_add(8)));
                }
                cursor.branch(
                    ((x as i64) < 0) == (rt & 1 == 0),
                    rt & 2 != 0,
                    branch_target(),
                );
                return Ok(false);
            }
            2 | 3 => {
                let pc4 = current.pc.wrapping_add(4);
                if kind == 3 {
                    self.write64(31, sx(pc4.wrapping_add(4)));
                }
                cursor.branch(true, false, (pc4 & 0xf000_0000) | ((op & 0x03ff_ffff) << 2));
                return Ok(false);
            }
            4..=7 | 20..=23 => {
                let take = match kind & 3 {
                    0 => x == y,
                    1 => x != y,
                    2 => (x as i64) <= 0,
                    _ => (x as i64) > 0,
                };
                cursor.branch(take, kind >= 20, branch_target());
                return Ok(false);
            }
            8 => sx((x as i32).checked_add(imm).ok_or("ADDI overflow")? as u32),
            10 => ((x as i64) < imm as i64) as u64,
            11 => (x < imm as u64) as u64,
            12 => x & u64::from(op as u16),
            13 => x | u64::from(op as u16),
            14 => x ^ u64::from(op as u16),
            15 if rs == 0 => sx(op << 16),
            17 if rs == 8 && rt < 4 => {
                cursor.branch(
                    (self.fcr31 & (1 << 23) != 0) == (rt & 1 != 0),
                    rt & 2 != 0,
                    branch_target(),
                );
                return Ok(false);
            }
            17 if rs == 16 || rs == 20 => {
                // Approximate scalar COP1 arithmetic with host single precision.
                let fd = ((op >> 6) & 31) as usize;
                use crate::vu0::{divide, finite, number};
                let s = number(self.fpu[rd]);
                let t = number(self.fpu[rt]);
                self.fpu[fd] = match (rs, op & 63) {
                    (20, 32) => (self.fpu[rd] as i32 as f32).to_bits(),
                    (16, 0) => finite((s + t).to_bits()),
                    (16, 1) => finite((s - t).to_bits()),
                    (16, 2) => finite((s * t).to_bits()),
                    (16, 3) => divide(s, t),
                    (16, 0x16) => divide(s, t.abs().sqrt()),
                    (16, 4) => t.abs().sqrt().to_bits(),
                    (16, 5) => self.fpu[rd] & 0x7fffffff,
                    (16, 6) => self.fpu[rd],
                    (16, 7) => self.fpu[rd] ^ 0x80000000,
                    (16, f @ (0x18..=0x1a | 0x1c..=0x1f)) => {
                        let acc = number(self.fpu_acc);
                        let value = match f {
                            0x18 => s + t,
                            0x19 => s - t,
                            0x1a => s * t,
                            0x1c | 0x1e => acc + s * t,
                            _ => acc - s * t,
                        };
                        if !matches!(f, 0x1c | 0x1d) {
                            self.fpu_acc = finite(value.to_bits());
                            return Ok(false);
                        }
                        finite(value.to_bits())
                    }
                    (16, 36) => s as i32 as u32,
                    (16, f @ (48 | 50 | 52 | 54)) => {
                        let cond = match f {
                            50 => s == t,
                            52 => s < t,
                            54 => s <= t,
                            _ => false,
                        };
                        self.fcr31 = (self.fcr31 & !(1 << 23)) | ((cond as u32) << 23);
                        return Ok(false);
                    }
                    _ => return Err(format!("unsupported COP1 operation {op:#010x}")),
                };
                return Ok(false);
            }
            17 if op & 0x7ff == 0 => {
                match rs {
                    0 => self.write64(rt, sx(self.fpu[rd])),
                    2 if rd == 31 => self.write64(rt, sx(self.fcr31)),
                    4 => self.fpu[rd] = y as u32,
                    6 if rd == 31 => self.fcr31 = y as u32,
                    _ => return Err(format!("unsupported COP1 transfer {op:#010x}")),
                }
                return Ok(false);
            }
            0x12 if rs >= 16 && !matches!(op & 63, 56 | 57) => {
                // Macro-mode transfers share VI with CFC2, CTC2 and VU0 microcode.
                match op & 0x7ff {
                    0x3fd if rd < 16 => self.vu0.mfir(op, self.io.setup[0].vu.vi[rd]),
                    0x3fc if rs < 20 && rt < 16 => {
                        if rt != 0 {
                            self.io.setup[0].vu.vi[rt] = crate::vu0::mtir(op, self.vu0.read(rd));
                        }
                    }
                    _ => self.vu0.execute(op)?,
                }
                return Ok(false);
            }
            0x12 if rs == 8 && rt < 4 => {
                // BC2F/T and their likely forms test VPU-STAT.VBS1.
                let active = self.vpu_stat() & (1 << 8) != 0;
                cursor.branch(active == (rt & 1 != 0), rt & 2 != 0, branch_target());
                return Ok(false);
            }
            0x12 if matches!(rs, 1 | 5) && op & 0x7fe == 0 => {
                // QMFC2 / QMTC2 transfer a full vector.
                if rs == 5 {
                    self.vu0.write(rd, self.regs[rt]);
                } else if rt != 0 {
                    self.regs[rt] = self.vu0.read(rd);
                }
                return Ok(false);
            }
            0x1c => {
                // Specialize common packed operations with a constant function
                // and sub-opcode. These read only the two vector registers.
                let a = self.regs[rs];
                let b = self.regs[rt];
                let result = match op & 0x7ff {
                    0x389 => packed(0x389, a, b, 0)?, // PCPYLD
                    0x489 => packed(0x489, a, b, 0)?, // PAND
                    0x008 => packed(0x008, a, b, 0)?, // PADDW
                    0x688 => packed(0x688, a, b, 0)?, // PEXTLB
                    0x588 => packed(0x588, a, b, 0)?, // PEXTLH
                    _ => return self.execute_slow(op, current, cursor, ticks),
                };
                if rd != 0 {
                    self.regs[rd] = result;
                }
                return Ok(false);
            }
            0x1e | 0x1f | 0x36 | 0x3e => {
                let vector = kind >= 0x36;
                let store = matches!(kind, 0x1f | 0x3e);
                if vector && addr & 15 != 0 {
                    return Err(format!("unaligned VU0 transfer at {addr:#010x}"));
                }
                let base = self.cop0.translate(addr & !15, store)?;
                if !store {
                    let data = if (base as usize) < crate::RAM_BYTES {
                        self.mem.ram.as_chunks::<16>().0[base as usize / 16]
                    } else if base == 0x1000_5000 && self.io.vif1.reverse && self.gs.busdir {
                        self.sync_clocks(ticks);
                        self.sync_gif()?;
                        self.gs.read_image()?
                    } else {
                        self.mem.read(base)?
                    };
                    let value = u128::from_le_bytes(data);
                    if vector {
                        self.vu0.write(rt, value);
                    } else if rt != 0 {
                        self.regs[rt] = value;
                    }
                    return Ok(false);
                }
                let value = if vector {
                    self.vu0.read(rt)
                } else {
                    self.regs[rt]
                };
                if (base as usize) < crate::RAM_BYTES {
                    self.mem.ram.as_chunks_mut::<16>().0[base as usize / 16] = value.to_le_bytes();
                    return Ok(false);
                }
                if vector {
                    self.write_memory(base, &value.to_le_bytes(), ticks)?;
                    return Ok(false);
                }
                if base >> 16 == 0x1000 {
                    self.sync_clocks(ticks);
                }
                if matches!(base, 0x10004000 | 0x10005000) {
                    self.io.vif_fifo(base, self.regs[rt])?;
                } else if base == 0x10007010 {
                    self.io.ipu.push(self.regs[rt])?;
                } else if base == GIF_FIFO {
                    self.io.setup[1].push_gif(&mut self.gs, self.regs[rt])?;
                } else {
                    self.write_memory(base, &self.regs[rt].to_le_bytes(), ticks)?;
                }
                return Ok(false);
            }
            // Frequent transfers share the same alignment, TLB and
            // device checks as other widths, without decoding twice.
            0x20 => self.load::<1>(addr, ticks)? as i8 as u64,
            0x21 => self.load::<2>(addr, ticks)? as i16 as u64,
            0x24 => self.load::<1>(addr, ticks)?,
            0x27 => self.load::<4>(addr, ticks)?,

            0x28 | 0x29 => {
                if kind == 0x28 {
                    self.store::<1>(addr, y, ticks)?;
                } else {
                    self.store::<2>(addr, y, ticks)?;
                }
                return Ok(false);
            }
            0x25 => self.load::<2>(addr, ticks)?,
            0x37 => {
                let value = self.load::<8>(addr, ticks)?;
                self.write64(rt, value);
                return Ok(false);
            }
            0x3f => {
                self.store::<8>(addr, y, ticks)?;
                return Ok(false);
            }
            0x23 | 0x31 => {
                let word = self.load::<4>(addr, ticks)? as u32;
                if kind == 0x23 {
                    self.write64(rt, sx(word));
                } else {
                    self.fpu[rt] = word;
                }
                return Ok(false);
            }
            0x2b | 0x39 => {
                let value = if kind == 0x2b { y } else { self.fpu[rt] as u64 };
                self.store::<4>(addr, value, ticks)?;
                return Ok(false);
            }
            0x2f | 0x33 => {
                return Ok(false);
            }
            _ => return self.execute_slow(op, current, cursor, ticks),
        };
        self.write64(dest, value);
        Ok(false)
    }

    #[inline(always)]
    fn execute_slow(
        &mut self,
        op: u32,
        current: Cursor,
        cursor: &mut Cursor,
        ticks: &mut u32,
    ) -> Result<bool, String> {
        current.commit(self);
        let result = self.execute_other(op, ticks);
        *cursor = Cursor::from_machine(self);
        result
    }

    fn execute_other(&mut self, op: u32, ticks: &mut u32) -> Result<bool, String> {
        let pc = self.pc;
        let delay = self.delay;
        let kind = op >> 26;
        let rs = ((op >> 21) & 31) as usize;
        let rt = ((op >> 16) & 31) as usize;
        let rd = ((op >> 11) & 31) as usize;
        let a = self.regs[rs] as u64;
        let b = self.regs[rt] as u64;
        let imm = op as i16 as i32;
        let addr = (a as u32).wrapping_add_signed(imm);
        let pc4 = pc.wrapping_add(4);
        let target = pc4.wrapping_add_signed(imm * 4);
        self.redirect(self.next_pc);
        let value = match kind {
            0 if op & 63 == 13 => return Ok(true),
            0 => {
                self.special(op, a, b, rd, pc, delay)?;
                return Ok(false);
            }
            1 if matches!(rt, 0x18 | 0x19) => {
                // MTSAB / MTSAH set the byte offset consumed by QFSRV.
                let offset = (a as u32) ^ op;
                self.sa = if rt == 0x18 {
                    offset & 15
                } else {
                    (offset & 7) << 1
                };
                return Ok(false);
            }
            16 => {
                self.sync_clocks(ticks);
                match op {
                    0x42000001 | 0x42000002 | 0x42000006 | 0x42000008 => {
                        self.cop0.tlb_op(op & 63)?
                    }
                    0x42000018 => {
                        let pc = self.cop0.eret();
                        self.redirect(pc);
                    }
                    _ if rs == 8 && rt < 4 => self.branch(
                        self.io.dma_condition() == (rt & 1 != 0),
                        rt & 2 != 0,
                        target,
                    ),
                    0x42000038 | 0x42000039 => self.cop0.set_eie(op & 1 == 0),
                    _ if rd == 25 && matches!(rs, 0 | 4) && matches!(op & 0x7ff, 1 | 3) => {
                        let index = (op as usize >> 1) & 1;
                        if rs == 0 {
                            self.write64(rt, sx(self.cop0.counters[index]));
                        } else {
                            self.cop0.counters[index] = b as u32;
                        }
                    }
                    _ if rs == 0 && op & 0x7ff == 0 => self.write64(rt, sx(self.cop0.read(rd))),
                    _ if rs == 4 && op & 0x7ff == 0 => self.cop0.write(rd, b as u32),
                    _ => return Err(format!("unsupported COP0 instruction {op:#010x}")),
                }
                return Ok(false);
            }
            24 => (a as i64).checked_add(imm as i64).ok_or("DADDI overflow")? as u64,
            25 => a.wrapping_add_signed(imm as i64),
            0x12 if matches!(rs, 2 | 6) && matches!(rd, 0..=18 | 20..=22) && op & 0x7fe == 0 => {
                if rs == 2 {
                    let val = match rd {
                        16 => u32::from(self.vu0.status),
                        17 => u32::from(self.vu0.mac),
                        18 => self.vu0.clip,
                        20 => self.vu0.random | 0x3f800000,
                        21 => self.vu0.i,
                        22 => self.vu0.q,
                        _ => u32::from(self.io.setup[0].vu.vi[rd]),
                    };
                    self.write64(rt, sx(val));
                } else {
                    match rd {
                        16 => self.vu0.status = self.vu0.status & 63 | b as u16 & 0xfc0,
                        17 => self.vu0.mac = b as u16,
                        18 => self.vu0.clip = b as u32 & 0xffffff,
                        20 => self.vu0.random = b as u32 & 0x7fffff,
                        21 => self.vu0.i = b as u32,
                        22 => self.vu0.q = b as u32,
                        0 => (),
                        _ => self.io.setup[0].vu.vi[rd] = b as u16,
                    }
                }
                return Ok(false);
            }
            0x12 if (rs == 2 && rd == 29 || matches!(rs, 2 | 6) && rd == 28) && op & 0x7fe == 0 => {
                // FBRST reset/force-break strobes self-clear.
                if rs == 2 {
                    let value = if rd == 29 { self.vpu_stat() } else { 0 };
                    self.write64(rt, sx(value));
                } else {
                    for (id, setup) in self.io.setup.iter_mut().enumerate() {
                        if b & (2 << (id * 8)) != 0 {
                            setup.reclaim()?;
                            setup.vu.pc = 0;
                            setup.vu.vi = [0; 16];
                            setup.vu.vf = Default::default();
                            if id == 0 {
                                self.vu0 = Default::default();
                            }
                        }
                    }
                }
                return Ok(false);
            }
            0x12 if rs >= 16 && matches!(op & 63, 56 | 57) => {
                let setup = &mut self.io.setup[0];
                std::mem::swap(&mut setup.vu.vf, &mut self.vu0);
                let res = setup.run_vu0((op & 1 == 0).then_some((op >> 6) as u16));
                std::mem::swap(&mut setup.vu.vf, &mut self.vu0);
                res?;
                return Ok(false);
            }
            0x1a | 0x1b => {
                let word = self.load::<8>(addr & !7, ticks)?;
                let shift = (addr & 7) * 8;
                if kind == 0x1a {
                    (word << (56 - shift)) | (b & !(u64::MAX << (56 - shift)))
                } else {
                    (word >> shift) | (b & !(u64::MAX >> shift))
                }
            }
            0x1c => {
                match op & 63 {
                    0 | 1 | 0x20 | 0x21 => {
                        // MADD / MADDU use the low words of HI and LO as a 64-bit accumulator.
                        let (hi, lo) = if op & 0x20 == 0 {
                            (&mut self.hi, &mut self.lo)
                        } else {
                            (&mut self.hi1, &mut self.lo1)
                        };
                        let product = if op & 1 == 0 {
                            (a as i32 as i64 * b as i32 as i64) as u64
                        } else {
                            a as u32 as u64 * b as u32 as u64
                        };
                        let acc = (*hi << 32) | (*lo as u32 as u64);
                        let sum = acc.wrapping_add(product);
                        *hi = sx((sum >> 32) as u32);
                        *lo = sx(sum as u32);
                        self.write64(rd, sx(sum as u32));
                    }
                    0x09 | 0x29 if op & 0xffc0 == 13 << 6 => {
                        // PDIVW / PDIVUW divide the low word of each doubleword
                        // with the same sign extension and exceptions as DIV / DIVU.
                        let div = if op & 0x20 == 0 { 0x1a } else { 0x1b };
                        (self.hi, self.lo) = mul_div(div, a as u32, b as u32);
                        (self.hi1, self.lo1) = mul_div(
                            div,
                            (self.regs[rs] >> 64) as u32,
                            (self.regs[rt] >> 64) as u32,
                        );
                    }
                    0x09 if rs == 0 && rt == 0 && matches!((op >> 6) & 31, 8 | 9) => {
                        // PMFHI / PMFLO read both integer pipelines.
                        let (low, high) = if op & 0x40 == 0 {
                            (self.hi, self.hi1)
                        } else {
                            (self.lo, self.lo1)
                        };
                        if rd != 0 {
                            self.regs[rd] = u128::from(low) | (u128::from(high) << 64);
                        }
                    }
                    0x08 | 0x09 | 0x28 | 0x29 | 0x34 | 0x36 | 0x37 | 0x3c | 0x3e | 0x3f => {
                        let value = packed(op, self.regs[rs], self.regs[rt], self.sa)?;
                        if rd != 0 {
                            self.regs[rd] = value;
                        }
                    }
                    0x30 if (op >> 6) & 31 == 0 => {
                        // PMFHL.LW
                        if rd != 0 {
                            let words = [self.lo, self.hi, self.lo1, self.hi1];
                            self.regs[rd] = words
                                .iter()
                                .rev()
                                .fold(0, |v, &w| (v << 32) | w as u32 as u128);
                        }
                    }
                    4 => {
                        // PLZCW counts redundant sign bits independently per word.
                        let count =
                            |x: u32| u64::from((x ^ ((x as i32 >> 31) as u32)).leading_zeros() - 1);
                        self.write64(rd, count(a as u32) | (count((a >> 32) as u32) << 32));
                    }
                    0x18..=0x1b => {
                        (self.hi1, self.lo1) = mul_div(op, a as u32, b as u32);
                        if op & 2 == 0 {
                            self.write64(rd, self.lo1);
                        }
                    }
                    0x10 => self.write64(rd, self.hi1),
                    0x11 => self.hi1 = a,
                    0x12 => self.write64(rd, self.lo1),
                    0x13 => self.lo1 = a,
                    _ => return Err(format!("unsupported MMI {op:#010x}")),
                }
                return Ok(false);
            }
            0x22 | 0x26 => sx(merge_load(
                self.load::<4>(addr & !3, ticks)? as u32,
                b as u32,
                addr,
                kind == 0x22,
            )),
            0x2c | 0x2d => {
                let buf = b.to_le_bytes();
                let (start, bytes) = partial_store(&buf, addr, kind == 0x2c);
                let p = self.cop0.translate(start, true)?;
                self.write_memory(p, bytes, ticks)?;
                return Ok(false);
            }
            0x2a | 0x2e => {
                let buf = (b as u32).to_le_bytes();
                let (start, bytes) = partial_store(&buf, addr, kind == 0x2a);
                let p = self.cop0.translate(start, true)?;
                self.write_memory(p, bytes, ticks)?;
                return Ok(false);
            }
            _ => return Err(format!("unsupported instruction {op:#010x}")),
        };
        self.write64(rt, value);
        Ok(false)
    }
}

// Little-endian LWL/LWR and SWL/SWR are shared by the EE and the IOP.
pub(super) fn merge_load(word: u32, old: u32, addr: u32, left: bool) -> u32 {
    if left {
        let shift = (3 - (addr & 3)) * 8;
        (word << shift) | (old & !(u32::MAX << shift))
    } else {
        let shift = (addr & 3) * 8;
        (word >> shift) | (old & !(u32::MAX >> shift))
    }
}
pub(super) fn partial_store<const N: usize>(
    bytes: &[u8; N],
    addr: u32,
    left: bool,
) -> (u32, &[u8]) {
    let mask = (N - 1) as u32;
    let offset = (addr & mask) as usize;
    if left {
        (addr & !mask, &bytes[N - 1 - offset..])
    } else {
        (addr, &bytes[..N - offset])
    }
}
