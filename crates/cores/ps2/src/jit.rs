//! ARM64 EE blocks for Apple Silicon. Native branches stay in the private
//! arena. Guest addresses are never used as executable pointers.
mod emit;
pub(crate) mod micro;
use crate::{Machine, RAM_BYTES};
use std::{collections::HashMap, ptr::NonNull};

pub(super) const MIN_WORDS: u32 = 2;
const LIMIT: usize = 32;
const HOT: u8 = 7;
const SLOTS: usize = 65536;
const CAPACITY: usize = 32 << 20;
// The JIT page table and undo log index the four scratchpad pages
// immediately after RAM. These are offsets, never guest or host pointers.
const SCRATCH_BYTES: usize = 0x4000;
const SCRATCH_BASE: u32 = 0x7000_0000;

unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
}

struct Arena {
    base: NonNull<u8>,
    used: usize,
}

// SAFETY: the mapping is exclusively owned, all writes and invocations need
// &mut access to the engine, and write access is enabled only on the caller.
unsafe impl Send for Arena {}

impl Arena {
    fn new() -> Option<Self> {
        // SAFETY: anonymous, private mapping, no file or fixed address.
        unsafe {
            if libc::pthread_jit_write_protect_supported_np() == 0 {
                return None;
            }
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                CAPACITY,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            );
            if ptr == libc::MAP_FAILED {
                return None;
            }
            Some(Self {
                base: NonNull::new(ptr.cast())?,
                used: 0,
            })
        }
    }

    fn append(&mut self, code: &[u32]) -> Option<usize> {
        let size = std::mem::size_of_val(code);
        let offset = self.used;
        if size > CAPACITY - offset {
            return None;
        }
        // SAFETY: checked mapping bounds, no callbacks, allocation or panics
        // in the write window. Publish only after invalidating the I-cache.
        unsafe {
            let dst = self.base.as_ptr().add(offset);
            libc::pthread_jit_write_protect_np(0);
            std::ptr::copy_nonoverlapping(code.as_ptr().cast::<u8>(), dst, size);
            libc::pthread_jit_write_protect_np(1);
            sys_icache_invalidate(dst.cast(), size);
        }
        self.used += size;
        Some(offset)
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        // SAFETY: exactly the mapping returned by mmap. No entry points escape.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), CAPACITY);
        }
    }
}

impl Arena {
    fn branch(&mut self, at: usize, to: usize) {
        assert!(at < self.used && to < self.used && (at | to) & 3 == 0);
        let word = 0x14000000 | ((to.wrapping_sub(at) >> 2) as u32 & 0x03ff_ffff);
        // SAFETY: word-aligned, already emitted, within B's ±128 MiB range.
        // No native code runs while we hold the arena exclusively.
        unsafe {
            let dst = self.base.as_ptr().add(at);
            libc::pthread_jit_write_protect_np(0);
            dst.cast::<u32>().write(word);
            libc::pthread_jit_write_protect_np(1);
            sys_icache_invalidate(dst.cast(), 4);
        }
    }
}

// Physical pages are shared by all aliases. No tracking allocation until
// the first block is installed. DMA may touch many pages between EE calls.
#[derive(Default)]
pub(super) struct CodePages {
    marked: Vec<u8>,
    dirty: Vec<usize>,
}

impl CodePages {
    #[inline]
    pub fn write(&mut self, start: usize, len: usize) {
        if self.marked.is_empty() || len == 0 {
            return;
        }

        let last = start.saturating_add(len - 1).min(RAM_BYTES - 1) >> 12;
        for page in start >> 12..=last {
            if self.marked[page] != 0 {
                self.marked[page] = 0;
                self.dirty.push(page);
            }
        }
    }

    pub fn invalidate_all(&mut self) {
        self.write(0, RAM_BYTES);
    }
}

// Indexed by virtual PC for JR/JALR. Never install a guest-provided pointer.
// The physical reverse index below invalidates every alias together.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Target {
    pc: u32,
    len: u32,
    address: usize,
}

#[repr(C)]
struct Context {
    // Bit 0: read-only. Bit 25: scratchpad. Bit 31: untranslated or MMIO.
    pages: *const u32,
    marked: *const u8,
    targets: *const Target,
    acc: [u64; 4],
    sa: u32,
    miss: u32,
    undo: *mut Undo,
    fpu: *mut u32,
    fcr31: u32,
    fpu_acc: u32,
    vu: *mut crate::vu0::Vu0,
    vi: *mut u16,
    lane_bits: u128,
    clip_bits: u128,
    scratch: *mut u8,
}

const _: () = {
    assert!(SLOTS == 65536 && RAM_BYTES == 1 << 25);
    assert!(SCRATCH_BYTES == 1 << 14);
    assert!(std::mem::offset_of!(Context, scratch) == 144);
    assert!(std::mem::size_of::<Target>() == 16);
    assert!(std::mem::offset_of!(Target, address) == 8);
    assert!(std::mem::offset_of!(Undo, original) == 16);
    assert!(std::mem::offset_of!(Context, acc) == 24);
    assert!(std::mem::offset_of!(Context, miss) == 60);
    assert!(std::mem::offset_of!(Context, undo) == 64);
    assert!(std::mem::size_of::<Undo>() == 32);
    assert!(std::mem::offset_of!(Context, vu) == 88);
    assert!(std::mem::offset_of!(Context, vi) == 96);
    assert!(std::mem::offset_of!(Context, lane_bits) == 112);
    assert!(std::mem::offset_of!(Context, clip_bits) == 128);
    assert!(std::mem::offset_of!(Context, fpu) == 72);
    assert!(std::mem::offset_of!(Context, fcr31) == 80);
    assert!(std::mem::offset_of!(Context, fpu_acc) == 84);
};

struct Cache {
    arena: Arena,
    targets: Box<[Target]>,
    heat: Box<[u8]>,
    pages: Box<[u32]>,
    mapping: (u64, u8),
    blocks: HashMap<u32, (usize, u32)>,
    physical: HashMap<usize, Vec<u32>>,
    pending: HashMap<u32, Vec<usize>>,
    verify: bool,
    undo: Box<[Undo; LIMIT]>,
    #[cfg(test)]
    calls: usize,
    #[cfg(test)]
    retired: u32,
}

pub(super) struct Engine(Option<Box<Cache>>);

impl Default for Engine {
    fn default() -> Self {
        Self::from_setting(std::env::var_os("REVIVE_PS2_JIT").as_deref())
    }
}

impl Engine {
    fn from_setting(setting: Option<&std::ffi::OsStr>) -> Self {
        // Preserve the interpreter fallback for unrecognized overrides.
        Self::new(setting.is_none_or(|value| value == "1"))
    }

    #[inline]
    pub(super) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    fn new(enabled: bool) -> Self {
        Self(if enabled {
            Arena::new().map(|arena| {
                Box::new(Cache {
                    arena,
                    targets: vec![Target::default(); SLOTS].into_boxed_slice(),
                    heat: vec![0; SLOTS].into_boxed_slice(),
                    pages: vec![u32::MAX; 1 << 20].into_boxed_slice(),
                    mapping: (0, 0),
                    blocks: HashMap::new(),
                    physical: HashMap::new(),
                    pending: HashMap::new(),
                    undo: Box::new([Undo::default(); LIMIT]),
                    verify: std::env::var("REVIVE_PS2_JIT_VERIFY").as_deref() == Ok("1"),
                    #[cfg(test)]
                    calls: 0,
                    #[cfg(test)]
                    retired: 0,
                })
            })
        } else {
            None
        })
    }
}

fn slot(pc: u32) -> usize {
    ((pc as usize >> 2) ^ (pc as usize >> 16)) & (SLOTS - 1)
}

// Shared leaf ABI. Clobber only caller-saved registers. x14 carries the
// next guest PC and x15 the unspent budget on every link and side exit.
const ENTER: [u32; 14] = [
    0x3dc01c5e, // ldr q30,[x2,#112] (x/y/z/w mask weights)
    0x4f2457df, // shl v31.4s,v30.4s,#4 (sign weights)
    0x4f04441c, // movi v28.4s,#0x00800000 (smallest normal)
    0x6f04441b, // mvni v27.4s,#0x00800000
    0x4f04641d, // movi v29.4s,#0x80000000 (sign)
    0x4e7d1f7b, // bic v27.16b,v27.16b,v29.16b (largest finite)
    0x2a0103ef, // mov w15,w1
    0xaa0203f0, // mov x16,x2
    0xaa0403ec, // mov x12,x4
    0x2a0503ee, // mov w14,w5
    0xd61f0060, // br x3
    0xaa0f81c0, // orr x0,x14,x15,lsl #32
    0xd65f03c0, // ret
    0xd503201f,
];
const RETURN: usize = (ENTER.len() - 3) * 4;

impl Cache {
    #[cold]
    fn invalidate(&mut self, code: &mut CodePages, mapping: (u64, u8)) {
        if mapping != self.mapping || self.arena.used > CAPACITY - 32768 {
            self.mapping = mapping;
            self.pages.fill(u32::MAX);
            self.targets.fill(Target::default());
            // Translation changes do not make hot PCs cold.
            self.blocks.clear();
            self.pending.clear();
            self.physical.clear();
            self.arena.used = 0;
            code.marked.fill(0);
            code.dirty.clear();
            return;
        }
        for page in code.dirty.drain(..) {
            for pc in self.physical.remove(&page).into_iter().flatten() {
                if let Some((offset, _)) = self.blocks.remove(&pc) {
                    // Existing incoming direct edges now return to dispatch.
                    // Relink the old entry when this PC is compiled again.
                    self.arena.branch(offset, RETURN);
                    self.pending.entry(pc).or_default().push(offset);
                    let i = slot(pc);
                    if self.targets[i].pc == pc {
                        self.targets[i] = Target::default();
                        self.heat[i] = 0;
                    }
                }
            }
        }
    }

    #[inline(never)]
    fn install(&mut self, mem: &mut crate::memory::Memory, pc: u32, at: usize) -> Option<Target> {
        let (offset, len) = if let Some(&cached) = self.blocks.get(&pc) {
            cached
        } else {
            let end = (at + LIMIT * 4).min((at | 4095) + 1);
            let block = emit::compile(pc, &mem.ram[at..end], self.verify)?;
            if self.arena.used == 0 {
                self.arena.append(&ENTER)?;
            }
            let offset = self.arena.append(&block.code)?;
            let page = at >> 12;
            if mem.code.marked.is_empty() {
                // Store guards also index the four scratchpad entries.
                // Only RAM can host translated code, so these stay clear.
                mem.code.marked.resize((RAM_BYTES + SCRATCH_BYTES) >> 12, 0);
            }
            mem.code.marked[page] = 1;
            self.physical.entry(page).or_default().push(pc);
            self.blocks.insert(pc, (offset, block.len));
            for (site, dest) in block.links {
                let site = offset + site * 4;
                if let Some(&(target, _)) = self.blocks.get(&dest) {
                    self.arena.branch(site, target);
                } else {
                    self.pending.entry(dest).or_default().push(site);
                }
            }
            for site in self.pending.remove(&pc).into_iter().flatten() {
                self.arena.branch(site, offset);
            }
            (offset, block.len)
        };
        let target = Target {
            pc,
            len,
            address: self.arena.base.as_ptr().wrapping_add(offset) as usize,
        };
        self.targets[slot(pc)] = target;
        Some(target)
    }
}

impl Machine {
    #[inline(always)]
    pub(super) fn run_native(&mut self, pc: u32, at: u32, budget: u32) -> Option<(u32, u32)> {
        self.run_guarded(pc, at, budget, None)
    }

    #[inline(always)]
    fn run_guarded(
        &mut self,
        pc: u32,
        at: u32,
        budget: u32,
        dma_page: Option<usize>,
    ) -> Option<(u32, u32)> {
        let cache = self.jit.0.as_deref_mut()?;
        let mapping = (self.cop0.jit_epoch, self.cop0.read(10) as u8);
        if !self.mem.code.dirty.is_empty()
            || cache.mapping != mapping
            || cache.arena.used > CAPACITY - 32768
        {
            cache.invalidate(&mut self.mem.code, mapping);
        }
        let i = slot(pc);
        if cache.heat[i] != HOT {
            cache.heat[i] = cache.heat[i].wrapping_add(1);
            return None;
        }
        let mut target = cache.targets[i];
        if target.pc != pc || target.len == 0 {
            cache.heat[i] = HOT + 1;
            target = cache.install(&mut self.mem, pc, at as usize)?;
            cache.heat[i] = HOT;
        }
        if target.len > budget
            || self.regs[0] != 0
            || self.mem.ram.len() != RAM_BYTES
            || self.mem.scratch.len() != SCRATCH_BYTES
        {
            return None;
        }
        // Reuse the physical code-page store guard across every linked
        // block, including stores through aliases and guarded delay slots.
        // Install first: compilation itself can mark this page as code.
        if let Some(page) = dma_page {
            let old = std::mem::replace(&mut self.mem.code.marked[page], 1);
            let result = self.invoke_native(pc, budget, target);
            self.mem.code.marked[page] = old;
            return result;
        }
        self.invoke_native(pc, budget, target)
    }

    #[inline]
    pub(super) fn run_native_dma(
        &mut self,
        pc: u32,
        at: u32,
        budget: u32,
    ) -> Result<Option<(u32, u32)>, String> {
        let Some((limit, page)) = self.io.native_dma_window(budget) else {
            return Ok(None);
        };
        if limit < MIN_WORDS {
            return Ok(None);
        }
        let result = self.run_guarded(pc, at, limit, Some(page));
        // The first tick already ran. Native code cannot access devices
        // or change the guarded source page.
        if let Some((count, _)) = result
            && count > 1
        {
            self.advance_native_dma(count - 1)
                .map_err(|e| format!("EE at {pc:#010x}: {e}"))?;
        }
        Ok(result)
    }

    #[inline(always)]
    fn invoke_native(&mut self, pc: u32, budget: u32, target: Target) -> Option<(u32, u32)> {
        let verify = self.jit.0.as_ref()?.verify;
        let before = if verify {
            Some(Box::new(Registers::capture(self)))
        } else {
            None
        };
        let cache = self.jit.0.as_deref_mut()?;
        if verify {
            cache.undo.fill(Undo::default());
        }
        let mut ctx = Context {
            pages: cache.pages.as_ptr(),
            marked: self.mem.code.marked.as_ptr(),
            scratch: self.mem.scratch.as_mut_ptr(),
            targets: cache.targets.as_ptr(),
            acc: [self.hi, self.lo, self.hi1, self.lo1],
            sa: self.sa,
            miss: u32::MAX,
            undo: cache.undo.as_mut_ptr(),
            vu: &mut self.vu0,
            vi: self.io.setup[0].vu.vi.as_mut_ptr(),
            lane_bits: 0x00000001_00000002_00000004_00000008,
            clip_bits: 0x00000000_00000010_00000004_00000001,
            fpu: self.fpu.as_mut_ptr(),
            fcr31: self.fcr31,
            fpu_acc: self.fpu_acc,
        };
        // SAFETY: entry and all possible successors are installed only by
        // install(). The leaf receives exclusive GPR, FPU, VF, VI, RAM and scratchpad access,
        // immutable page/target tables, and borrows no pointer past return.
        let invoke = |ctx: &mut Context, regs: *mut u128, ram: *mut u8| unsafe {
            let f: unsafe extern "C" fn(*mut u128, u32, *mut Context, usize, *mut u8, u32) -> u64 =
                std::mem::transmute(cache.arena.base.as_ptr());
            f(regs, budget, ctx, target.address, ram, pc)
        };
        let (count, next) = loop {
            let result = invoke(&mut ctx, self.regs.as_mut_ptr(), self.mem.ram.as_mut_ptr());
            let count = budget - (result >> 32) as u32;
            if ctx.miss != u32::MAX {
                let page = ctx.miss;
                if let Ok(p) = self.cop0.translate(page, false)
                    && p & 4095 == 0
                    && let Some(base) = native_page(p)
                {
                    cache.pages[(page >> 12) as usize] =
                        base | u32::from(self.cop0.translate(page, true) != Ok(p));
                    if count == 0 {
                        ctx.pages = cache.pages.as_ptr();
                        ctx.miss = u32::MAX;
                        continue;
                    }
                }
            }
            if count == 0 {
                return None;
            }
            break (count, result as u32);
        };
        [self.hi, self.lo, self.hi1, self.lo1] = ctx.acc;
        self.sa = ctx.sa;
        self.fcr31 = ctx.fcr31;
        self.fpu_acc = ctx.fpu_acc;
        #[cfg(test)]
        {
            cache.calls += 1;
            cache.retired += count;
        }
        if let Some(before) = before {
            self.verify_native(pc, count, next, before);
        }
        Some((count, next))
    }
}

fn native_page(physical: u32) -> Option<u32> {
    if physical < RAM_BYTES as u32 {
        return Some(physical);
    }
    let offset = physical.wrapping_sub(SCRATCH_BASE);
    (offset < SCRATCH_BYTES as u32).then_some(RAM_BYTES as u32 | offset)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Undo {
    address: u32,
    original: u128,
}

impl Default for Undo {
    fn default() -> Self {
        Self {
            address: u32::MAX,
            original: 0,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Registers {
    vu: crate::vu0::Vu0,
    vi: [u16; 16],
    gpr: [u128; 32],
    acc: [u64; 4],
    sa: u32,
    fpu: [u32; 32],
    fcr31: u32,
    fpu_acc: u32,
}

impl Registers {
    #[cold]
    fn capture(m: &Machine) -> Self {
        Self {
            vu: m.vu0.clone(),
            vi: m.io.setup[0].vu.vi,
            gpr: m.regs,
            acc: [m.hi, m.lo, m.hi1, m.lo1],
            sa: m.sa,
            fpu: m.fpu,
            fcr31: m.fcr31,
            fpu_acc: m.fpu_acc,
        }
    }
    fn restore(self, m: &mut Machine) {
        m.vu0 = self.vu;
        m.io.setup[0].vu.vi = self.vi;
        m.regs = self.gpr;
        [m.hi, m.lo, m.hi1, m.lo1] = self.acc;
        m.sa = self.sa;
        m.fpu = self.fpu;
        m.fpu_acc = self.fpu_acc;
        m.fcr31 = self.fcr31;
    }
}

impl Machine {
    fn replay_span(&mut self, address: u32) -> &mut [u8; 16] {
        let offset = address as usize;
        if offset < RAM_BYTES {
            &mut self.mem.ram.as_chunks_mut::<16>().0[offset >> 4]
        } else {
            &mut self.mem.scratch.as_chunks_mut::<16>().0[(offset - RAM_BYTES) >> 4]
        }
    }

    /// Debug mode disables chaining and journals stores. Restore precisely
    /// the touched spans, then replay using the same clock-free interpreter
    /// as run_quiet. No MMIO or COP0 operations enter these blocks.
    #[cold]
    fn verify_native(&mut self, pc: u32, count: u32, next: u32, before: Box<Registers>) {
        let native = Registers::capture(self);
        let undo = *self.jit.0.as_ref().unwrap().undo;
        let mut writes = Vec::new();
        for store in undo.iter().take_while(|s| s.address != u32::MAX) {
            writes.push((store.address, *self.replay_span(store.address)));
        }
        for store in undo[..writes.len()].iter().rev() {
            *self.replay_span(store.address) = store.original.to_le_bytes();
        }
        before.restore(self);
        let saved = crate::cpu::Cursor::from_machine(self);
        self.pc = pc;
        self.next_pc = pc.wrapping_add(4);
        self.delay = false;
        let mut cur = crate::cpu::Cursor::from_machine(self);
        for _ in 0..count {
            let at = self.cop0.fetch_address(cur.pc).unwrap() as usize;
            let op = u32::from_le_bytes(self.mem.ram.as_chunks::<4>().0[at / 4]);
            assert_eq!(
                self.execute_word(op, &mut cur, &mut 0),
                Ok(false),
                "JIT replay {pc:#x}"
            );
        }
        cur.commit(self);
        assert_eq!(
            (self.pc, self.next_pc, self.delay),
            (next, next.wrapping_add(4), false),
            "JIT PC {pc:#x}"
        );
        assert_eq!(Registers::capture(self), native, "JIT registers {pc:#x}");
        for (address, bytes) in writes {
            assert_eq!(
                *self.replay_span(address),
                bytes,
                "JIT store {pc:#x} at {address:#x}"
            );
        }
        saved.commit(self);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Machine, RAM_BYTES};

    #[test]
    fn jit_defaults_on_and_respects_explicit_overrides() {
        assert!(Engine::from_setting(None).enabled());
        assert!(Engine::from_setting(Some("1".as_ref())).enabled());
        for value in ["0", "", "invalid"] {
            assert!(!Engine::from_setting(Some(value.as_ref())).enabled());
        }
    }

    fn machine() -> Machine {
        let mut m = Machine::new(0, vec![0; RAM_BYTES], vec![]);
        m.jit = Engine::new(true);
        assert!(m.jit.0.is_some(), "MAP_JIT unavailable");
        m.jit.0.as_mut().unwrap().verify = false;
        m
    }

    #[test]
    fn cached_store_rechecks_tlb_mapping_and_permissions() {
        let mut m = machine();
        let code = [0x24630001u32, 0, 0, 0, 0, 0xac430000];
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.regs[2] = 0x40000000;
        m.cop0.write(10, 0x40000007);
        for (page, physical, value) in [(0x86, 0x2000, 1), (0xc6, 0x3000, 2)] {
            m.pc = 0;
            m.next_pc = 4;
            m.cop0.write(2, page);
            m.cop0.tlb_op(2).unwrap();
            // Warm the new mapping, then make the native store itself
            // exercise its permissions. Remapping must discard the old page.
            m.jit.0.as_mut().unwrap().heat[0] = HOT;
            m.run_quiet(6).unwrap();
            assert_eq!(m.mem.ram[physical], value);
            m.pc = 0;
            m.next_pc = 4;
            m.regs[3] -= 1;
            m.run_quiet(6).unwrap();
            assert_eq!(m.mem.ram[physical], value);
        }
        m.pc = 0;
        m.next_pc = 4;
        m.cop0.write(2, 0x82);
        m.cop0.tlb_op(2).unwrap();
        assert!(
            m.run_quiet(6)
                .unwrap_err()
                .contains("TLB write to clean page")
        );
        assert_eq!(m.regs[3], 3);
        assert_eq!(m.mem.ram[0x2000], 1);
        // In each writable mapping: 5 before the translation miss,
        // then all 6. The clean page stops before its failing store.
        assert_eq!(m.jit.0.as_ref().unwrap().retired, 2 * (5 + 6) + 5);
    }

    #[test]
    fn scratchpad_stores_replay_at_both_edges_without_aliasing_ram() {
        let mut m = machine();
        m.jit.0.as_mut().unwrap().verify = true;
        // Journal overlapping stores to the same 16-byte span. A load
        // before the first store must see the old contents during replay.
        let code = [
            0x7844_0000u32, // lq r4,0(r2)
            0x7c43_0000,    // sq r3,0(r2)
            0xa045_000f,    // sb r5,15(r2)
            0x7846_0000,    // lq r6,0(r2)
        ];
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.jit.0.as_mut().unwrap().heat[0] = HOT;
        m.regs[3] = u128::MAX;
        m.regs[5] = 0x42;
        for offset in [0, 0xff0, 0x1000, 0x2000, 0x3ff0] {
            m.regs[2] = SCRATCH_BASE as u128 + offset as u128;
            m.mem.scratch[offset] = 0x81;
            assert_eq!(m.run_native(0, 0, 4), Some((4, 16)));
            assert_eq!(m.regs[4], 0x81);
            assert_eq!(m.regs[6], (u128::MAX >> 8) | (0x42 << 120));
            assert_eq!(m.mem.scratch[offset + 15], 0x42);
        }
        assert_eq!(m.mem.ram[..16], *code.map(u32::to_le_bytes).as_flattened());
        m.regs[2] = 0x7000_4000;
        assert_eq!(m.run_native(0, 0, 4), None);
    }

    #[test]
    fn scratchpad_alias_obeys_tlb_write_permission_and_remapping() {
        let mut m = machine();
        let code = [0xac43_0000u32, 0x8c44_0000, 0x2463_0001, 0x2463_0001];
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.regs[2] = 0x4000_0000;
        m.regs[3] = 7;
        m.cop0.write(10, 0x4000_0007);
        m.jit.0.as_mut().unwrap().heat[0] = HOT;
        for (page, expected) in [
            (0x8000_0006, Some((4, 16))),
            (0x8000_0002, None),
            (0x86, Some((4, 16))),
        ] {
            m.cop0.write(2, page);
            m.cop0.tlb_op(2).unwrap();
            assert_eq!(m.run_native(0, 0, 4), expected);
            assert_eq!(m.mem.scratch[0], 7);
        }
        assert_eq!(m.mem.ram[0x2000], 9);
        assert_eq!(m.regs[4], 9);
    }

    #[test]
    fn ram_fallback_preserves_faults_and_scratchpad_accesses() {
        let mut m = machine();
        let code = [0x24630001u32, 0, 0, 0, 0, 0xac430000];
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.jit.0.as_mut().unwrap().heat[0] = HOT;
        m.regs[2] = 0x70000000;
        m.run_quiet(6).unwrap();
        assert_eq!(m.mem.scratch[0], 1);
        m.pc = 0;
        m.next_pc = 4;
        m.regs[2] = 0x2001;
        let err = m.run_quiet(6).unwrap_err();
        assert!(
            err.contains("EE at 0x00000014") && err.contains("unaligned"),
            "{err}"
        );
        assert_eq!(m.regs[3], 2);
        // The first five operations commit, the faulting SW does not.
        assert_eq!(m.jit.0.as_ref().unwrap().retired, 10);
    }

    fn compare_ram(ops: &[u32], base: u32, budget: u32, expected_calls: usize) {
        let mut fast = machine();
        let mut reference = Machine::new(0, vec![0; RAM_BYTES], vec![]);
        for m in [&mut fast, &mut reference] {
            m.regs[2] = base.into();
            m.regs[3] = 0x8877_6655_4433_2211_feed_face_dead_beef;
            m.regs[4] = 9;
            m.regs[6] = u128::MAX;
            m.regs[7] = 0x8000_2000;
            m.mem
                .write(
                    0,
                    &ops.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>(),
                )
                .unwrap();
            m.mem.write(0x2000, &[0x81; 64]).unwrap();
        }
        fast.jit.0.as_mut().unwrap().heat[0] = HOT;
        let (elapsed, stopped) = fast.run_quiet(budget).unwrap();
        assert_eq!(elapsed, budget);
        let mut halted = false;
        for _ in 0..budget {
            halted = reference.step().unwrap();
        }
        assert_eq!(stopped, halted);
        assert_eq!(fast.regs, reference.regs);
        assert_eq!(
            (fast.hi, fast.lo, fast.hi1, fast.lo1, fast.sa),
            (
                reference.hi,
                reference.lo,
                reference.hi1,
                reference.lo1,
                reference.sa
            )
        );
        assert_eq!(
            (fast.pc, fast.next_pc, fast.delay),
            (reference.pc, reference.next_pc, reference.delay)
        );
        assert_eq!(fast.cop0.read(9), reference.cop0.read(9));
        assert!(fast.mem.ram == reference.mem.ram);
        assert_eq!(fast.jit.0.as_ref().unwrap().calls, expected_calls);
    }

    #[test]
    fn native_ram_widths_sign_extension_and_aliases() {
        // Read through a second mapping after each store. Check negative
        // offsets, signed and unsigned loads, register zero and upper halves.
        compare_ram(
            &[
                0xa043fff0, 0x80e60000, 0x90e80000, 0xa443fff2, 0x84e90002, 0x94ea0002, 0xac43fff4,
                0x8ceb0004, 0x9cec0004, 0xfc43fff8, 0xdced0008, 0x8ce00004,
            ],
            0xa0002010,
            12,
            1,
        );
    }

    #[test]
    fn native_quadwords_mix_with_cached_scalar_writes() {
        compare_ram(
            &[
                0x24630001, 0x7c43000f, 0x78430013, 0x24630002, 0x7c43002a, 0x78460020, 0x7c400030,
                0x78400001,
            ],
            0x2000,
            8,
            1,
        );
    }

    #[test]
    fn native_store_loops_stop_at_both_page_edges() {
        for (base, step) in [(0x2008, 0xfffc), (0x2ff4, 4)] {
            compare_ram(
                &[
                    0x2484ffff,
                    0xac430000,
                    0,
                    0,
                    0,
                    0x0481fffa,
                    0x24420000 | step,
                ],
                base,
                70,
                // Initial address miss, first page, then second page.
                3,
            );
        }
    }

    #[test]
    fn native_store_to_code_alias_falls_back_before_writing() {
        // SW replaces the following ADDIU with BREAK.
        compare_ram(
            &[0x2403000d, 0, 0, 0, 0xac430014, 0x24630001],
            0xa0000000,
            6,
            // The prefix runs natively, then SW and BREAK are interpreted.
            1,
        );
    }
    #[test]
    fn native_loop_respects_budget_and_early_exit() {
        let mut fast = machine();
        let mut reference = Machine::new(0, vec![0; RAM_BYTES], vec![]);
        // ADDIU, OR, CACHE, PREF, SLTIU, BNE to start, ADDIU in delay slot.
        let ops = [
            0x25080001u32,
            0x01004825,
            0xbd140000,
            0xcd140001,
            0x2d010021,
            0x1420fffa,
            0x254a0001,
        ];
        for m in [&mut fast, &mut reference] {
            m.mem
                .write(0, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
        }
        fast.jit.0.as_mut().unwrap().heat[0] = HOT;
        for budget in [70, 4, 3, 160] {
            fast.run_quiet(budget).unwrap();
            for _ in 0..budget {
                reference.step().unwrap();
            }
            assert_eq!(fast.regs, reference.regs);
            assert_eq!(
                (fast.pc, fast.next_pc, fast.delay),
                (reference.pc, reference.next_pc, reference.delay)
            );
            assert_eq!(fast.cop0.read(9), reference.cop0.read(9));
        }
        assert_eq!(fast.regs[10], 33);
        // Two long loop runs and the four-instruction prefix in between.
        assert_eq!(fast.jit.0.as_ref().unwrap().calls, 3);
    }

    #[test]
    fn native_blocks_match_steps_including_delay_slots() {
        let mut fast = machine();
        let mut reference = Machine::new(0, vec![0; RAM_BYTES], vec![]);
        let mut pc = 0;
        for branch in [
            0x11090004u32,
            0x15090004,
            0x19000004,
            0x1d000004,
            0x01000008,
            0x08001234,
        ] {
            for value in [0u64, 1, u64::MAX, 0x8000000000000000] {
                let ops = [
                    0x3c0a8000, 0x354a0001, 0x254bffff, 0x016a6021, branch, 0x25080004,
                ];
                for m in [&mut fast, &mut reference] {
                    m.pc = pc;
                    m.next_pc = pc + 4;
                    m.delay = false;
                    m.regs[8] = value.into();
                    m.regs[9] = 1;
                    m.regs[10] = u128::MAX;
                    m.mem
                        .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                        .unwrap();
                }
                fast.jit.0.as_mut().unwrap().heat[(pc / 4) as usize] = HOT;
                let calls = fast.jit.0.as_ref().unwrap().calls;
                assert_eq!(fast.run_quiet(6).unwrap(), (6, false));
                assert_eq!(fast.jit.0.as_ref().unwrap().calls, calls + 1);
                for _ in 0..6 {
                    assert!(!reference.step().unwrap());
                }
                assert_eq!(fast.regs, reference.regs);
                assert_eq!(
                    (fast.pc, fast.next_pc, fast.delay),
                    (reference.pc, reference.next_pc, reference.delay)
                );
                assert_eq!(fast.cop0.read(9), reference.cop0.read(9));
                pc += 32;
            }
        }
    }

    #[test]
    fn native_dma_keeps_direct_output_pending_at_page_boundary() {
        let setup = || {
            let mut m = machine();
            // The fourth qword ends on the page boundary. DIRECT produces
            // a GIF tag and a FINISH write on the third and fourth ticks.
            let packet = [
                0x6c01_0000u128 | (1 << 32) | (2 << 64) | (3 << 96),
                4 | (0x5000_0002 << 96),
                (0xe << 64) | (1 << 60) | 1,
                0x61 << 64,
                0,
            ];
            m.mem
                .write(0x2fc0, packet.map(u128::to_le_bytes).as_flattened())
                .unwrap();
            m.io.write(0x1000_e000, 1).unwrap();
            m.io.write(0x1000_9010, 0x2fc0).unwrap();
            m.io.write(0x1000_9020, 5).unwrap();
            m.io.write(0x1000_9000, 0x101).unwrap();
            m
        };
        let (mut fast, mut reference) = (setup(), setup());
        assert!(!fast.tick_graphics_dma(0).unwrap());
        let (limit, page) = fast.io.native_dma_window(16).unwrap();
        assert_eq!((limit, page), (4, 2));
        fast.advance_native_dma(limit - 1).unwrap();
        for _ in 0..limit {
            assert!(!reference.tick_graphics_dma(0).unwrap());
        }
        assert!(fast.io.setup[1].has_path1());
        assert_eq!(fast.io.read(0x1000_9020).unwrap(), 1);
        assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
        for m in [&mut fast, &mut reference] {
            assert!(m.tick_graphics_dma(0).unwrap());
            assert!(!m.io.setup[1].has_path1());
            assert_eq!(m.io.read(0x1000_e010).unwrap() & 2, 2);
        }
        assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
    }

    #[test]
    fn dma_guards_ram_aliases_and_retires_before_completion() {
        for channel in [0x1000_9000, 0x1000_a000] {
            let setup = || {
                let mut m = machine();
                // The fifth store aliases the qword read on the fifth tick.
                // A prematurely written command is invalid on either channel.
                let mut ops = [0x2463_0001u32; 16];
                ops[4] = 0xad09_0048;
                ops[8] = 0x8d4b_0020; // QWC after the ninth DMA tick
                ops[14] = 0x1000_0002;
                m.regs[8] = 0x8000_2000;
                m.regs[9] = 0x7000_0070;
                m.regs[10] = channel as u128;
                m.mem
                    .write(0, ops.map(u32::to_le_bytes).as_flattened())
                    .unwrap();
                if channel == 0x1000_a000 {
                    let mut packet = [0x7fu128 << 64; 16];
                    packet[0] = (0xe << 64) | (1 << 60) | 0x800f;
                    m.mem
                        .write(0x2000, packet.map(u128::to_le_bytes).as_flattened())
                        .unwrap();
                }
                m.io.write(0x1000_e000, 1).unwrap();
                m.io.write(channel + 0x10, 0x2000).unwrap();
                m.io.write(channel + 0x20, 16).unwrap();
                m.io.write(channel, 0x101).unwrap();
                let cache = m.jit.0.as_mut().unwrap();
                cache.pages[0x80002] = 0x2000;
                cache.heat[0] = HOT;
                cache.heat[slot(16)] = HOT;
                m
            };
            let (mut fast, mut reference) = (setup(), setup());
            assert_eq!(fast.run_batch::<true>(20).unwrap(), (16, false));
            for _ in 0..16 {
                assert!(!reference.step().unwrap());
            }
            assert_eq!(fast.regs[11], 7);
            assert_eq!(fast.mem.code.marked[1..3], [0, 0]);
            assert!(fast.jit.0.as_ref().unwrap().retired > 0);
            assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
        }
    }

    #[test]
    fn active_iop_runs_long_native_block_in_eight_instruction_slices() {
        let setup = || {
            let mut m = Machine::from_bios(&vec![0; crate::ROM_BYTES]).unwrap();
            m.pc = 0;
            m.next_pc = 4;
            m.phase = 7;
            // Live IOP at the reset vector. The ninth EE instruction stores
            // the counter and must not be visible after the first eight.
            let mut code = [0x2463_0001u32; 16];
            code[8] = 0xac03_1000;
            code[14] = 0x0800_0000;
            m.mem
                .write(0, code.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m
        };
        let (mut fast, mut reference) = (setup(), setup());
        fast.jit = Engine::new(true);
        let cache = fast.jit.0.as_mut().unwrap();
        cache.heat[0] = HOT;
        cache.verify = true;
        for step in 1..=2 {
            assert_eq!(fast.run_quiet(8).unwrap(), (8, false));
            for _ in 0..8 {
                assert!(!reference.step().unwrap());
            }
            if step == 1 {
                assert_eq!(fast.jit.0.as_ref().unwrap().retired, 8);
                assert_eq!(fast.mem.ram[0x1000], 0);
            } else {
                assert_eq!(fast.mem.ram[0x1000], 8);
            }
            assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
        }
    }

    #[test]
    fn linked_kernel_blocks_return_at_a_noncontiguous_idle_loop() {
        let mut m = machine();
        for (at, ops) in [
            (0, [0x0800_0040u32, 0x2463_0001]),  // J 0x80000100
            (0x100, [0x0800_0080, 0x2463_0002]), // J 0x80000200
            (0x200, [0x1000_ffff, 0]),           // B . ; NOP
        ] {
            m.mem
                .write(at, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.jit.0.as_mut().unwrap().heat[slot(0x8000_0000 + at)] = HOT;
        }
        // Install the destinations first. The second jump must stay native
        // but the self-branch must give control back to skip_idle.
        assert_eq!(m.run_native(0x8000_0200, 0x200, 32), Some((2, 0x8000_0200)));
        assert_eq!(m.run_native(0x8000_0100, 0x100, 2), Some((2, 0x8000_0200)));
        m.pc = 0x8000_0000;
        m.next_pc = m.pc + 4;
        m.regs[3] = 0;
        let calls = m.jit.0.as_ref().unwrap().calls;
        assert_eq!(m.run_quiet(64).unwrap(), (6, false));
        assert_eq!(m.jit.0.as_ref().unwrap().calls, calls + 1);
        assert_eq!(
            (m.pc, m.next_pc, m.delay),
            (0x8000_0200, 0x8000_0204, false)
        );
        assert_eq!(m.regs[3], 3);
    }

    #[test]
    fn linked_kernel_store_exit_preserves_the_prefix_and_restarts_the_branch() {
        let mut m = machine();
        // Jump to a JAL whose delay slot stores to an untranslated page.
        // The exit must undo the link without rolling back either increment.
        let first = [0x0800_0040u32, 0x2463_0001];
        let second = [0x2463_0002u32, 0x0c00_0080, 0xac43_0000];
        m.mem
            .write(0, first.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.mem
            .write(0x100, second.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        let cache = m.jit.0.as_mut().unwrap();
        cache.heat[slot(0x8000_0000)] = HOT;
        cache.heat[slot(0x8000_0100)] = HOT;
        m.regs[2] = 0x8000_2000;
        m.regs[31] = 0x1234;
        assert_eq!(m.run_native(0x8000_0100, 0x100, 2), None);
        assert_eq!(m.run_native(0x8000_0000, 0, 5), Some((3, 0x8000_0104)));
        assert_eq!((m.regs[3], m.regs[31]), (3, 0x1234));
        assert_eq!(&m.mem.ram[0x2000..0x2004], &[0; 4]);
        m.pc = 0x8000_0104;
        m.next_pc = m.pc + 4;
        m.run_quiet(2).unwrap();
        assert_eq!((m.pc, m.regs[3]), (0x8000_0200, 3));
        assert_eq!(m.regs[31] as u32, 0x8000_010c);
        assert_eq!(&m.mem.ram[0x2000..0x2004], &3u32.to_le_bytes());
    }

    #[test]
    fn linked_budget_exit_before_branch_preserves_delay_slot() {
        let mut m = machine();
        // J to a long block whose eighth instruction is a JAL. With ten
        // ticks in total the last tick must only execute the JAL.
        let mut code = [0x2463_0001u32; 9];
        code[7] = 0x0c00_0080; // jal 0x200
        code[8] = 0x27e4_0001; // addiu a0,ra,1
        m.mem
            .write(0x100, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.mem.write(0, &0x0800_0040u32.to_le_bytes()).unwrap();
        let cache = m.jit.0.as_mut().unwrap();
        cache.heat[slot(0x100)] = HOT;
        cache.heat[0] = HOT;
        assert_eq!(m.run_native(0x100, 0x100, 7), Some((7, 0x11c)));
        assert_eq!(m.regs[31], 0);
        assert_eq!(m.run_quiet(10).unwrap(), (10, false));
        assert_eq!(m.jit.0.as_ref().unwrap().retired, 7 + 2 + 7);
        assert_eq!((m.pc, m.next_pc, m.delay), (0x120, 0x200, true));
        assert_eq!((m.regs[3], m.regs[4], m.regs[31]), (14, 0, 0x124));
        m.run_quiet(1).unwrap();
        assert_eq!((m.pc, m.regs[4]), (0x200, 0x125));
    }

    #[test]
    fn short_budget_uses_a_prefix_and_code_changes_invalidate_the_whole_block() {
        let mut m = machine();
        let code = [0x25080001u32; 8];
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        for _ in 0..20 {
            m.pc = 0;
            m.next_pc = 4;
            m.run_quiet(8).unwrap();
        }
        let calls = m.jit.0.as_ref().unwrap().calls;
        assert!(calls > 0);
        m.pc = 0;
        m.next_pc = 4;
        let retired = m.jit.0.as_ref().unwrap().retired;
        m.run_quiet(6).unwrap();
        assert_eq!(m.regs[8], 166);
        assert_eq!(m.jit.0.as_ref().unwrap().retired, retired + 6);
        m.pc = 0;
        m.next_pc = 4;
        m.write_ram(20, 9);
        m.run_quiet(8).unwrap();
        assert_eq!(m.regs[8], 182);
        assert_eq!(m.jit.0.as_ref().unwrap().calls, calls + 1);
    }

    #[test]
    fn short_native_prefixes_never_split_a_branch_from_its_delay_slot() {
        let mut m = machine();
        for n in 2..=8 {
            let pc = n * 64;
            let mut ops = [0x2463_0001u32; 10];
            ops[n as usize] = 0x0c00_0080; // jal 0x200
            ops[n as usize + 1] = 0x27e4_0001; // addiu r4,ra,1
            m.mem
                .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
            m.regs[3] = 0;
            m.regs[4] = 0;
            m.regs[31] = 0;
            assert_eq!(m.run_native(pc, pc, n + 1), Some((n, pc + 4 * n)));
            assert_eq!((m.regs[3], m.regs[4], m.regs[31]), (n as u128, 0, 0));
        }
    }

    #[test]
    fn generated_alu_preserves_upper_halves_and_aliases() {
        let mut m = machine();
        let mut reference = Machine::new(0, vec![0; RAM_BYTES], vec![]);
        let mut seed = 0x49a58d04u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        for pc in (0..4096).step_by(32) {
            let mut ops = [0u32; 8];
            for op in &mut ops {
                let r = random();
                let rs = (r >> 8 & 7) << 21;
                let rt = (r >> 13 & 7) << 16;
                let rd = (r >> 19 & 7) << 11;
                *op = match r % 16 {
                    k @ 0..=9 => {
                        rs | rt
                            | rd
                            | (r & 0x7c0)
                            | [0, 2, 3, 0x21, 0x23, 0x24, 0x25, 0x26, 0x2d, 0x2f][k as usize]
                    }
                    10 => 0x3c000000 | rt | (r & 65535),
                    k => [9, 12, 13, 14, 9][(k - 11) as usize] << 26 | rs | rt | (r & 65535),
                };
            }
            // Terminate with a real operation even when a randomized
            // instruction would be zero (alignment padding).
            ops[7] = 0x24e7_0001;
            for reg in &mut m.regs[1..8] {
                *reg = u128::MAX << 64 | u128::from(random()) << 32 | u128::from(random());
            }
            reference.regs = m.regs;
            for cpu in [&mut m, &mut reference] {
                cpu.pc = pc;
                cpu.next_pc = pc + 4;
                cpu.mem
                    .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                    .unwrap();
            }
            m.jit.0.as_mut().unwrap().heat[(pc / 4) as usize] = HOT;
            m.run_quiet(8).unwrap();
            for _ in 0..8 {
                reference.step().unwrap();
            }
            assert_eq!(m.regs, reference.regs, "{ops:x?}");
        }
        assert_eq!(m.jit.0.as_ref().unwrap().calls, 128);
    }

    #[test]
    fn linked_blocks_obey_budget_and_invalidate_incoming_edges() {
        let mut m = machine();
        // J 0x1000 and its delay slot, then JR back through the target table.
        for (pc, ops) in [
            (0, [0x08000400u32, 0x24630001]),
            (4096, [0x00800008, 0x24630002]),
        ] {
            m.mem
                .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
        }
        m.run_quiet(4).unwrap();
        assert_eq!(m.regs[3], 3);
        let calls = m.jit.0.as_ref().unwrap().calls;
        assert_eq!(m.run_quiet(13).unwrap(), (13, false));
        assert_eq!(m.jit.0.as_ref().unwrap().calls, calls + 1);
        assert_eq!((m.regs[3], m.pc, m.next_pc, m.delay), (12, 4, 4096, true));
        m.run_quiet(3).unwrap();
        assert_eq!(m.pc, 0);
        for (i, delta) in [(0, 5u32), (1, 7), (2, 9)] {
            if i == 0 {
                assert!(m.write_ram(4100, delta as u8));
            } else if i == 1 {
                m.mem.write(4095, &[0, 8, 0, 128, 0, 7]).unwrap();
            } else {
                m.mem.ram[4100] = delta as u8;
                m.mem.code.invalidate_all();
            }
            let start = m.regs[3];
            m.run_quiet(4).unwrap();
            assert_eq!(m.regs[3], start + 1 + delta as u128);
            for pc in [0, 4096] {
                m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
            }
            m.run_quiet(12).unwrap();
            assert_eq!(m.regs[3], start + 4 * (1 + delta as u128));
        }
    }

    #[test]
    fn checked_math_and_link_slot_faults_restart_at_precise_pc() {
        let mut m = machine();
        let code = [
            0x24630001u32,
            0x24630001,
            0x24630001,
            0x24630001,
            0x20840001,
            0x24630002,
        ];
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.jit.0.as_mut().unwrap().heat[0] = HOT;
        m.regs[4] = 0x7fff_ffff;
        assert!(m.run_quiet(6).unwrap_err().contains("ADDI overflow"));
        assert_eq!((m.regs[3], m.regs[4]), (4, 0x7fff_ffff));
        assert_eq!(m.jit.0.as_ref().unwrap().retired, 4);
        // JALR with the link also serving as target. Restore the original
        // value before replay, so the interpreted branch latches it too.
        m.pc = 32;
        m.next_pc = 36;
        m.delay = false;
        m.regs[5] = 0x70000000;
        m.regs[31] = 0x100;
        let ops = [0x24630001u32, 0x03e0f809, 0xaca00000];
        m.mem
            .write(32, ops.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.jit.0.as_mut().unwrap().heat[slot(32)] = HOT;
        m.run_quiet(3).unwrap();
        assert_eq!((m.regs[3], m.regs[31], m.pc), (5, 44, 0x100));
        assert_eq!(m.jit.0.as_ref().unwrap().retired, 5);
    }

    #[test]
    fn replay_all_partial_transfers_and_overlapping_stores() {
        let mut m = machine();
        let c = m.jit.0.as_mut().unwrap();
        c.verify = true;
        c.pages[2] = 0x2000;
        m.mem.ram[0x2000..0x2040].fill(0xa5);
        for i in 0..8 {
            let pc = i * 64;
            m.pc = pc;
            m.next_pc = pc + 4;
            m.regs[2] = 0x2000 + i as u128;
            m.regs[3] = 0xa55af00d_33445566_11223344_aabbccdd;
            let ops = [
                0x88440000u32,
                0x98450000,
                0x68460000,
                0x6c470000,
                0xa8430000,
                0xb8430008,
                0xb0430010,
                0xb4430018,
                0x24420010,
                0x7c430000,
                0x78480000,
                0xa0430004,
            ];
            m.mem
                .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
            assert_eq!(m.run_native(pc, pc, 12), Some((12, pc + 48)));
        }
    }

    #[test]
    fn replay_conditional_links_and_likely_annulment() {
        let mut m = machine();
        m.jit.0.as_mut().unwrap().verify = true;
        let mut pc = 0;
        for op in [
            0x04300008u32,
            0x04310008,
            0x04320008,
            0x04330008,
            0x50220008,
            0x54220008,
            0x58200008,
            0x5c200008,
            0x0c001234,
            0x00200809,
        ] {
            for value in [0, 1, u128::MAX] {
                m.regs[1] = value;
                let ops = [op, 0x27e30001];
                m.mem
                    .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                    .unwrap();
                m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
                assert!(m.run_native(pc, pc, 2).is_some());
                pc += 8;
            }
        }
    }

    #[test]
    fn replay_integer_pipelines_and_neon_lanes() {
        let mut m = machine();
        m.jit.0.as_mut().unwrap().verify = true;
        let mut words = vec![];
        for f in [
            4, 6, 7, 10, 11, 0x10, 0x11, 0x12, 0x13, 0x14, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
            0x27, 0x28, 0x29, 0x2a, 0x2b, 0x38, 0x3a, 0x3b, 0x3c, 0x3e, 0x3f,
        ] {
            words.push(0x00221fc0 | f);
        }
        for f in [
            0, 1, 4, 0x10, 0x11, 0x12, 0x13, 0x18, 0x19, 0x1a, 0x1b, 0x20, 0x21, 0x30, 0x34, 0x36,
            0x37, 0x3c, 0x3e, 0x3f,
        ] {
            words.push(0x70221800 | f);
        }
        for (f, subs) in [
            (8, &[0, 1, 4, 5, 8, 9, 18, 19, 22, 23, 26, 27][..]),
            (9, &[14, 18, 19, 31]),
            (0x28, &[16, 18, 20, 22, 24, 26, 27]),
            (0x29, &[14, 18, 19, 27]),
        ] {
            for sub in subs {
                words.push(0x70221800 | sub << 6 | f);
            }
        }
        words.extend([
            0x70021f89, 0x70001a09, 0x70001a49, 0x70220349, 0x70220369, 0x04380003, 0x04390007,
        ]);
        for (i, op) in words.into_iter().enumerate() {
            let pc = i as u32 * 16;
            let ops = [0x24840001u32, op, 0x24840001, 0x24840001];
            m.mem
                .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
            for b in [0, 1, u128::MAX, 0x1234_5678_90ab_cdef_0123_4567_89ab_cdef] {
                m.sa = 9;
                m.regs[1] = 0xa55af00d_33445566_11223344_80000000;
                m.regs[2] = b;
                assert_eq!(m.run_native(pc, pc, 4), Some((4, pc + 16)), "{op:#x}");
            }
        }
    }

    #[test]
    fn tlb_remap_and_state_restore_discard_native_targets() {
        let mut m = machine();
        let pc = 0x40000000;
        m.cop0.write(10, pc | 7);
        let mut saved = vec![];
        for (page, at, delta) in [(0x86, 0x2000, 1u32), (0xc6, 0x3000, 2)] {
            m.cop0.write(2, page);
            m.cop0.tlb_op(2).unwrap();
            let ops = [
                0x24630000 | delta,
                0x24630000 | delta,
                0x24630000 | delta,
                0x24630000 | delta,
            ];
            m.mem
                .write(at, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.pc = pc;
            m.next_pc = pc + 4;
            m.regs[3] = 0;
            m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
            m.run_quiet(4).unwrap();
            assert_eq!(m.regs[3], 4 * delta as u128);
            assert_eq!(m.jit.0.as_ref().unwrap().blocks.len(), 1);
            if delta == 1 {
                saved = m.save_state().unwrap();
            }
        }
        m.load_state(&saved).unwrap();
        assert!(m.mem.code.marked.is_empty());
        assert!(m.jit.0.as_ref().is_none_or(|c| c.blocks.is_empty()));
        m.pc = pc;
        m.next_pc = pc + 4;
        m.run_quiet(4).unwrap();
        assert_eq!(m.regs[3], 8);
    }

    #[test]
    fn late_store_miss_does_not_repeat_the_first_store_or_register_update() {
        let mut m = machine();
        m.jit.0.as_mut().unwrap().pages[2] = 0x2000;
        m.regs[2] = 0x2000;
        m.regs[3] = 0x80003000;
        // The second page is cold. The store before it must commit once,
        // and the later LW must see the value written through the alias.
        let ops = [
            0x24840001u32,
            0xac440000,
            0x24840001,
            0xac640000,
            0x8c450000,
            0x8c660000,
        ];
        m.mem
            .write(0, ops.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.jit.0.as_mut().unwrap().heat[0] = HOT;
        m.run_quiet(6).unwrap();
        assert_eq!((m.regs[4], m.regs[5], m.regs[6]), (2, 1, 2));
        assert_eq!(m.jit.0.as_ref().unwrap().retired, 3);
    }
    // Force native execution, including the replay assertions. The PC for
    // each distinct opcode stays separate so no test depends on cache heat.
    fn replay(m: &mut Machine, pc: u32, ops: &[u32]) {
        m.mem
            .write(
                pc,
                &ops.iter()
                    .flat_map(|op| op.to_le_bytes())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        let cache = m.jit.0.as_mut().unwrap();
        cache.verify = true;
        cache.heat[slot(pc)] = HOT;
        assert_eq!(
            m.run_native(pc, pc, ops.len() as u32),
            Some((ops.len() as u32, pc + 4 * ops.len() as u32)),
            "{ops:x?}"
        );
    }

    #[test]
    fn replay_fpu_arithmetic_raw_bits_and_conversions() {
        let mut m = machine();
        let mut pc = 0;
        let values = [
            0, 0x80000000, 1, 0x807fffff, 0x00800000, 0x7f800000, 0x7fc00012, 0xff800001,
            0x7f7fffff, 0x3f800001, 0x3f7ffffe, 0xc0400000,
        ];
        for f in [
            0, 1, 2, 3, 4, 5, 6, 7, 0x16, 0x18, 0x19, 0x1a, 0x1c, 0x1d, 0x1e, 0x1f, 32, 36, 48, 50,
            52, 54,
        ] {
            let fmt = if f == 32 { 20 } else { 16 };
            let op = 0x44000000 | fmt << 21 | 2 << 16 | 1 << 11 | 1 << 6 | f;
            let ops = [op, 0x44030800, 0x4444f800, 0x24a50001];
            m.mem
                .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            let cache = m.jit.0.as_mut().unwrap();
            cache.verify = true;
            cache.heat[slot(pc)] = HOT;
            for a in values {
                for b in values {
                    m.fpu[1] = a;
                    m.fpu[2] = b;
                    m.fpu_acc = 0xbf800000;
                    m.fcr31 = 0xa5555555;
                    assert_eq!(m.run_native(pc, pc, 4), Some((4, pc + 16)), "{op:#x}");
                }
            }
            pc += 16;
        }
    }

    #[test]
    fn replay_coprocessor_branches_and_delay_slots() {
        let mut m = machine();
        let mut pc = 0;
        for kind in [17, 18] {
            for rt in 0..4 {
                for flag in [0, 1 << 23] {
                    let branch = kind << 26 | 8 << 21 | rt << 16 | 7;
                    let ops = [branch, 0x44c0f800u32]; // CTC1 changes condition in delay slot
                    m.fcr31 = flag;
                    m.mem
                        .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                        .unwrap();
                    let c = m.jit.0.as_mut().unwrap();
                    c.verify = true;
                    c.heat[slot(pc)] = HOT;
                    let taken = (kind == 17 && flag != 0) == (rt & 1 != 0);
                    let annul = !taken && rt & 2 != 0;
                    let next = pc + if taken { 32 } else { 8 };
                    assert_eq!(
                        m.run_native(pc, pc, 2),
                        Some((if annul { 1 } else { 2 }, next))
                    );
                    assert_eq!(m.fcr31, if annul { flag } else { 0 });
                    pc += 8;
                }
            }
        }
    }

    #[test]
    fn replay_coprocessor_transfers_and_restart_unaligned_vector() {
        let mut m = machine();
        m.regs[1] = 0x2000;
        m.regs[2] = 0x80123456_3f800000_ffffffff_7fc01234;
        m.jit.0.as_mut().unwrap().pages[2] = 0x2000;
        replay(
            &mut m,
            0,
            &[
                0x44820800, 0xe4210000, 0xc4220000, 0x44031000, // MTC1, SWC1, LWC1, MFC1
                0x48a21000, 0xf8220010, 0xd8230010, 0x48241800, // QMTC2, SQC2, LQC2, QMFC2
                0x48a20000, 0xd8200010, 0xf8200020, 0x48250000, // VF00 is constant
            ],
        );
        assert_eq!(m.regs[4], m.regs[2]);
        assert_eq!(m.regs[5], (1.0f32.to_bits() as u128) << 96);
        let mut pc = 64;
        for rd in (0..=18).chain(20..=22) {
            replay(
                &mut m,
                pc,
                &[
                    0x48c20000 | rd << 11,
                    0x48430000 | rd << 11,
                    0x4844e000,
                    0x4845e800,
                ],
            );
            pc += 16;
        }
        for op in [0xd8220001u32, 0xf8220001] {
            let ops = [0x24c60001, op, 0x24c60001, 0x24c60001];
            m.pc = pc;
            m.next_pc = pc + 4;
            m.mem
                .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.jit.0.as_mut().unwrap().heat[slot(pc)] = HOT;
            assert!(
                m.run_quiet(4)
                    .unwrap_err()
                    .contains("unaligned VU0 transfer")
            );
            pc += 16;
        }
        assert_eq!(m.regs[6], 2);
    }

    #[test]
    fn replay_vu0_masks_aliases_flags_and_special_values() {
        let mut m = machine();
        let mut pc = 0;
        let inputs = [
            0x80000000_00000000_80000001_007fffff,
            0x7f800000_ff800000_7fc00000_ff7fffff,
            0x00800000_bf800000_3f800000_3f800001,
            0x40200000_3f7ffffe_c0600000_3e000000u128,
        ];
        let mut codes: Vec<_> = (0..=0x2f).map(|f| 1 << 6 | f).collect();
        for ext in 0..=0x43 {
            if crate::vu0::Vu0::writes_acc(ext)
                || matches!(ext, 0x10..=0x17 | 0x1d | 0x1f | 0x30 | 0x31 | 0x38..=0x3d | 0x40..=0x43)
            {
                codes.push((ext >> 2) << 6 | 0x3c | ext & 3);
            }
        }
        for code in codes {
            for mask in 0..16 {
                if code == 0x3fc && mask >= 4 {
                    continue;
                }
                let op = 0x4a020800 | mask << 21 | code;
                let ops = [op, 0x48458000, 0x48468800, 0x48479000];
                m.mem
                    .write(pc, ops.map(u32::to_le_bytes).as_flattened())
                    .unwrap();
                let cache = m.jit.0.as_mut().unwrap();
                cache.verify = true;
                cache.heat[slot(pc)] = HOT;
                for (i, &a) in inputs.iter().enumerate() {
                    m.vu0.write(1, a);
                    m.vu0.write(2, inputs[(i + 1) % 4]);
                    m.vu0.acc = inputs[(i + 2) % 4];
                    m.vu0.q = a as u32;
                    m.vu0.i = (a >> 64) as u32;
                    m.vu0.status = 0x95;
                    m.vu0.random = 0x454321;
                    m.io.setup[0].vu.vi[1] = 0x8080;
                    assert_eq!(m.run_native(pc, pc, 4), Some((4, pc + 16)), "{op:#x}");
                }
                pc += 16;
            }
        }
    }

    #[test]
    fn vu_microcode_and_resets_stop_native_compilation() {
        for op in [
            0x4a000038u32,
            0x4a000039,
            0x48c2e000,
            0x4a00003b,
            0x4600003f,
        ] {
            let words = [op, 0x24630001, 0x24630001, 0x24630001];
            assert!(emit::compile(0, words.map(u32::to_le_bytes).as_flattened(), false).is_none());
        }
    }
}
