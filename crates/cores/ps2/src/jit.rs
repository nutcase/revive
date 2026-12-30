//! Apple Silicon EE basic blocks. Native code uses the supplied register file
//! and a per-call list of checked EE RAM addresses. No guest pointers or
//! instruction bytes are used as host addresses.
use std::ptr::NonNull;

pub(super) const MIN_WORDS: u32 = 6;
const LIMIT: usize = 32;
const HOT: u8 = 15;
const SLOTS: usize = 65536;
const CAPACITY: usize = 4 << 20;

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

// Base registers must retain their entry value until the access. Resolve
// every address before dispatch so fallback never replays a partial store.
struct Access {
    base: u8,
    displacement: i16,
    width: u8,
    store: bool,
}

pub(super) struct Memory<'a> {
    pub ram: &'a mut [u8],
    pub cop0: &'a mut crate::cop0::Cop0,
    pub code: usize,
}

#[derive(Default)]
struct Entry {
    pc: u32,
    len: u8,
    repeats: bool,
    stride: i16,
    offset: usize,
    source: Vec<u8>,
    accesses: Vec<Access>,
}

struct Cache {
    arena: Arena,
    entries: Box<[Entry]>,
    heat: Box<[u8]>,
    #[cfg(test)]
    calls: usize,
}

pub(super) struct Engine(Option<Box<Cache>>);

impl Default for Engine {
    fn default() -> Self {
        Self::new(std::env::var("REVIVE_PS2_JIT").as_deref() == Ok("1"))
    }
}

impl Engine {
    #[inline]
    pub(super) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    fn new(enabled: bool) -> Self {
        Self(if enabled {
            Arena::new().map(|arena| {
                Box::new(Cache {
                    arena,
                    heat: vec![0; SLOTS].into_boxed_slice(),
                    entries: (0..SLOTS).map(|_| Entry::default()).collect(),
                    #[cfg(test)]
                    calls: 0,
                })
            })
        } else {
            None
        })
    }

    #[inline(always)]
    pub fn run(
        &mut self,
        pc: u32,
        memory: Memory<'_>,
        regs: &mut [u128; 32],
        budget: u32,
    ) -> Option<(u32, u32)> {
        let cache = self.0.as_mut()?;
        if regs[0] != 0 {
            return None;
        } // Preserve interpreter semantics for malformed snapshots.
        let slot = ((pc as usize >> 2) ^ (pc as usize >> 16)) & (SLOTS - 1);
        let heat = &mut cache.heat[slot];
        // One byte per slot keeps cold and rejected PCs out of the larger
        // entry table. Rejected slots cool down by wrapping back to zero.
        if *heat < HOT {
            *heat += 1;
            return None;
        }
        if *heat > HOT {
            *heat = heat.wrapping_add(1);
            return None;
        }
        cache.run(pc, memory, regs, budget, slot)
    }
}

impl Cache {
    #[inline(never)]
    fn run(
        &mut self,
        pc: u32,
        memory: Memory<'_>,
        regs: &mut [u128; 32],
        budget: u32,
        slot: usize,
    ) -> Option<(u32, u32)> {
        let ram = &memory.ram[memory.code..];
        let entry = &mut self.entries[slot];
        if entry.pc != pc || entry.len == 0 {
            entry.len = 0;
            self.heat[slot] = HOT + 1;
            if self.arena.used == CAPACITY {
                return None;
            }
            // Keep negative results cheap; retry periodically for rewritten code.
            let bytes = ram.len().min(4096 - (pc as usize & 4095)).min(LIMIT * 4);
            let (len, repeats, emitter) = compile(pc, &ram[..bytes])?;
            entry.pc = pc;
            entry.offset = self.arena.append(&emitter.code)?;
            entry.accesses = emitter.accesses;
            self.heat[slot] = HOT;
            entry.source.clear();
            entry.source.extend_from_slice(&ram[..len * 4]);
            entry.len = len as u8;
            entry.repeats = repeats;
            entry.stride = emitter.stride;
        }
        let count = u32::from(entry.len);
        if count > budget {
            return None;
        }
        if ram.get(..entry.source.len()) != Some(entry.source.as_slice()) {
            entry.len = 0;
            self.heat[slot] = 0;
            return None;
        }
        let mut iterations = if entry.repeats { budget / count } else { 1 };
        let mut addresses = [std::mem::MaybeUninit::<*mut u8>::uninit(); LIMIT];
        let base = memory.ram.as_mut_ptr();
        for (i, access) in entry.accesses.iter().enumerate() {
            let mut addr =
                (regs[access.base as usize] as u32).wrapping_add_signed(access.displacement as i32);
            let width = access.width as usize;
            if width == 16 {
                // EE LQ/SQ discard the low four address bits.
                addr &= !15;
            } else if addr as usize & (width - 1) != 0 {
                return None;
            }
            let p = memory.cop0.translate(addr, access.store).ok()? as usize;
            if p + width > memory.ram.len()
                || (access.store && p < memory.code + entry.source.len() && p + width > memory.code)
            {
                return None;
            }
            if entry.stride != 0 {
                // Only one address advances. Keep all iterations in this
                // translated page and out of the physical instruction page.
                if access.store && p >> 12 == memory.code >> 12 {
                    return None;
                }
                let available = if entry.stride < 0 {
                    p & 4095
                } else {
                    (4096 - width - (p & 4095)).min(memory.ram.len() - p - width)
                };
                iterations =
                    iterations.min(1 + available as u32 / u32::from(entry.stride.unsigned_abs()));
            }
            addresses[i].write(base.wrapping_add(p));
        }
        #[cfg(test)]
        {
            self.calls += 1;
        }

        // SAFETY: only compile() can install an offset. The emitted leaf
        // uses x0 as the register base, clobbers only caller-saved registers,
        // and returns the next PC in w0 with unused iterations in the
        // high half for loops. Each RAM operand uses an initialized pointer
        // slot. Strided loops advance X17 only within the checked page.
        // All pointers expire on return.
        let result = unsafe {
            let f: unsafe extern "C" fn(*mut u128, u32, *const *mut u8) -> u64 =
                std::mem::transmute(self.arena.base.as_ptr().add(entry.offset));
            f(regs.as_mut_ptr(), iterations, addresses.as_ptr().cast())
        };
        let left = if entry.repeats {
            (result >> 32) as u32
        } else {
            0
        };
        Some((count * (iterations - left), result as u32))
    }
}

// Register allocation is local to a block. x1..x12 hold guest GPRs, x13 is
// scratch, w14 holds the post-delay PC. x18 is reserved on Darwin.
#[derive(Default)]
struct Emitter {
    code: Vec<u32>,
    host: [u32; 32],
    used: u32,
    dirty: u32,
    quad_writes: u32,
    first_pointer: usize,
    stride: i16,
    accesses: Vec<Access>,
}

impl Emitter {
    fn reg(&mut self, guest: u32, write: bool) -> u32 {
        if guest == 0 {
            return 31;
        }
        let h = &mut self.host[guest as usize];
        if *h == 0 {
            self.used += 1;
            *h = self.used;
            if !write {
                self.code.push(0xf9400000 | guest << 11 | *h);
            } // LDR Xh,[X0,#16*g]
        }
        if write {
            self.dirty |= 1 << guest;
        }
        *h
    }
    fn constant(&mut self, rd: u32, imm: u32) {
        self.code.push(0x52800000 | (imm & 65535) << 5 | rd);
        if imm >> 16 != 0 {
            self.code.push(0x72a00000 | (imm >> 16) << 5 | rd);
        }
    }
    // Scalar transfers use the low GPR half. LDRSB, LDRSH and LDRSW provide
    // sign extension. W-register loads provide zero extension.
    fn transfer(&mut self, op: u32) -> bool {
        let (instruction, width, store) = match op >> 26 {
            0x1e => (0x3dc00000, 16, false),
            0x1f => (0x3d800000, 16, true),
            0x20 => (0x39800000, 1, false),
            0x21 => (0x79800000, 2, false),
            0x23 => (0xb9800000, 4, false),
            0x24 => (0x39400000, 1, false),
            0x25 => (0x79400000, 2, false),
            0x27 => (0xb9400000, 4, false),
            0x37 => (0xf9400000, 8, false),
            0x28 => (0x39000000, 1, true),
            0x29 => (0x79000000, 2, true),
            0x2b => (0xb9000000, 4, true),
            0x3f => (0xf9000000, 8, true),
            _ => return false,
        };
        let rs = op >> 21 & 31;
        if (self.dirty | self.quad_writes) & (1 << rs) != 0 {
            return false;
        }
        let rt = op >> 16 & 31;
        let index = self.accesses.len() as u32;
        self.accesses.push(Access {
            base: rs as u8,
            displacement: op as i16,
            width,
            store,
        });
        if index == 0 {
            self.first_pointer = self.code.len();
        }
        self.code.push(0xf9400211 | index << 10); // LDR X17,[X16,#8*index]
        if width == 16 {
            // Q0 transfers the complete register. Scalar writes are cached
            // in X registers, so publish the low half before SQ and forget
            // the cached value on LQ. VF registers are not involved.
            if store {
                if self.dirty & (1 << rt) != 0 {
                    self.code
                        .push(0xf9000000 | rt << 11 | self.host[rt as usize]);
                }
                self.code.push(0x3dc00000 | rt << 10); // LDR Q0,[X0,#16*rt]
                self.code.push(instruction | 17 << 5); // STR Q0,[X17]
            } else if rt != 0 {
                self.code.push(instruction | 17 << 5); // LDR Q0,[X17]
                self.code.push(0x3d800000 | rt << 10); // STR Q0,[X0,#16*rt]
                self.host[rt as usize] = 0;
                self.dirty &= !(1 << rt);
                self.quad_writes |= 1 << rt;
            }
        } else {
            let data = self.reg(rt, !store);
            self.code.push(instruction | 17 << 5 | data);
        }
        true
    }

    fn alu(&mut self, op: u32) -> bool {
        let k = op >> 26;
        let rs = op >> 21 & 31;
        let rt = op >> 16 & 31;
        let rd = op >> 11 & 31;
        let imm = op & 65535;
        let dest = if k == 0 { rd } else { rt };
        let (base, word) = match k {
            0 => match op & 63 {
                0 | 2 | 3 => {
                    if rd == 0 {
                        return true;
                    }
                    let sh = op >> 6 & 31;
                    let src = self.reg(rt, false);
                    let dst = self.reg(rd, true);
                    let shift = match op & 63 {
                        0 => 0x53000000 | ((32 - sh) & 31) << 16 | (31 - sh) << 10,
                        2 => 0x53007c00 | sh << 16,
                        _ => 0x13007c00 | sh << 16,
                    };
                    self.code.push(shift | src << 5 | dst);
                    self.code.push(0x93407c00 | dst << 5 | dst);
                    return true;
                }
                0x21 => (0x0b000000, true),
                0x23 => (0x4b000000, true),
                0x24 => (0x8a000000, false),
                0x25 => (0xaa000000, false),
                0x26 => (0xca000000, false),
                0x2d => (0x8b000000, false),
                0x2f => (0xcb000000, false),
                _ => return false,
            },
            0x2f | 0x33 => return true, // CACHE / PREF in the coherent interpreter
            0x1e | 0x1f | 0x20..=0x2b | 0x37 | 0x3f => return self.transfer(op),
            10 | 11 => {
                if rt != 0 {
                    let src = self.reg(rs, false);
                    let dst = self.reg(rt, true);
                    self.constant(13, op as i16 as u32);
                    self.code.push(0x93407dad); // SXTW X13,W13
                    self.code.push(0xeb0d001f | src << 5); // CMP Xsrc,X13
                    let inverse = if k == 10 { 10 } else { 2 }; // GE or HS
                    self.code.push(0x9a9f07e0 | inverse << 12 | dst); // CSET Xdst,LT/LO
                }
                return true;
            }
            9 => (0x0b000000, true),
            12 => (0x8a000000, false),
            13 => (0xaa000000, false),
            14 => (0xca000000, false),
            15 if rs == 0 => {
                if rt != 0 {
                    let dst = self.reg(rt, true);
                    self.code.push(0x52a00000 | imm << 5 | dst);
                    self.code.push(0x93407c00 | dst << 5 | dst);
                }
                return true;
            }
            _ => return false,
        };
        if dest == 0 {
            return true;
        }
        let a = self.reg(rs, false);
        let b = if k == 0 {
            self.reg(rt, false)
        } else {
            self.constant(13, if k == 9 { op as i16 as u32 } else { imm });
            13
        };
        let dst = self.reg(dest, true);
        self.code.push(base | b << 16 | a << 5 | dst);
        if word {
            self.code.push(0x93407c00 | dst << 5 | dst);
        }
        true
    }
}

fn compile(pc: u32, bytes: &[u8]) -> Option<(usize, bool, Emitter)> {
    let words = bytes.as_chunks::<4>().0;
    let mut e = Emitter::default();
    let mut n = 0;
    let mut branched = false;
    let mut repeats = false;
    while n < words.len() && e.used <= 9 {
        let op = u32::from_le_bytes(words[n]);
        let k = op >> 26;
        if (k == 1 && op >> 16 & 31 <= 1) || matches!(k, 2 | 4..=7) || (k == 0 && op & 63 == 8) {
            // Evaluate the condition and latch the target before the delay
            // slot can overwrite either operand. Never branch to guest code.
            let slot = u32::from_le_bytes(*words.get(n + 1)?);
            let after = pc.wrapping_add(4 * (n as u32 + 1));
            if k == 2 {
                e.constant(14, (after & 0xf0000000) | ((op & 0x03ffffff) << 2));
            } else {
                let a = e.reg(op >> 21 & 31, false);
                if k == 0 {
                    e.code.push(0x2a0003ee | a << 16); // MOV W14,Wa
                } else {
                    let b = if matches!(k, 4 | 5) {
                        e.reg(op >> 16 & 31, false)
                    } else {
                        31
                    };
                    let cond = if k == 1 {
                        if op & (1 << 16) == 0 { 11 } else { 10 }
                    } else {
                        [0, 1, 13, 12][(k - 4) as usize]
                    }; // EQ NE LE GT
                    e.code.push(0xeb00001f | b << 16 | a << 5);
                    let target = after.wrapping_add_signed(op as i16 as i32 * 4);
                    repeats = target == pc;
                    e.constant(14, target);
                    e.constant(13, after.wrapping_add(4));
                    e.code.push(0x1a8d01ce | cond << 12); // CSEL W14,W14,W13,cond
                }
            }
            // A single RAM operand can advance by a constant stride if
            // only the delay slot modifies its base (ADDIU base,base,step).
            if repeats && let [access] = e.accesses.as_slice() {
                let r = u32::from(access.base);
                let step = slot as i16;
                if r != 0
                    && access.width != 16
                    && e.dirty & (1 << r) == 0
                    && slot >> 26 == 9
                    && slot >> 21 & 31 == r
                    && slot >> 16 & 31 == r
                    && step != 0
                    && step.unsigned_abs() <= 4095
                    && step % i16::from(access.width) == 0
                {
                    e.stride = step;
                }
            }
            // The slot may need three more registers. Reject the whole
            // block if allocation overlaps scratch or the saved target.
            if !e.alu(slot) || e.used > 12 {
                return None;
            }
            n += 2;
            branched = true;
            break;
        }
        if !e.alu(op) {
            break;
        }
        n += 1;
    }
    // Padding after straight-line code must not inflate the required
    // event budget. A NOP in a branch delay slot is architectural.
    if !branched {
        while n > 0 && words[n - 1] == [0; 4] {
            n -= 1;
        }
    }
    if n < MIN_WORDS as usize {
        return None;
    }
    while e.dirty != 0 {
        let g = e.dirty.trailing_zeros();
        e.dirty &= e.dirty - 1;
        e.code.push(0xf9000000 | g << 11 | e.host[g as usize]); // STR Xh,[X0,#16*g]
    }
    if !e.accesses.is_empty() && e.stride == 0 {
        e.code.insert(0, 0xaa0203f0); // MOV X16,X2 before allocating X2
        // A later write can change the base for the next iteration.
        repeats = false;
    }
    if repeats {
        // Copy the iteration budget before x1 becomes a guest register.
        e.code.insert(0, 0x2a0103ef); // MOV W15,W1
        let mut start = 1;
        if e.stride != 0 {
            // Hoist the single pointer load before the loop. X17 remains
            // live across iterations, bounded by the checked page span.
            e.code.remove(1 + e.first_pointer);
            e.code.insert(1, 0xf9400051); // LDR X17,[X2]
            start = 2;
            let add = if e.stride < 0 { 0xd1000231 } else { 0x91000231 };
            e.code.push(add | u32::from(e.stride.unsigned_abs()) << 10);
        }
        e.code.push(0x510005ef); // SUB W15,W15,#1
        e.constant(13, pc);
        e.code.push(0x6b0d01df); // CMP W14,W13
        e.code.push(0x54000041); // B.NE +8
        let back = start - e.code.len() as i32;
        e.code.push(0x3500000f | ((back as u32 & 0x7ffff) << 5)); // CBNZ W15,block
        e.code.push(0xaa0f81c0); // ORR X0,X14,X15,LSL #32
    } else if branched {
        e.code.push(0x2a0e03e0); // MOV W0,W14
    } else {
        e.constant(0, pc.wrapping_add(n as u32 * 4));
    }
    e.code.push(0xd65f03c0); // RET
    Some((n, repeats, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Machine, RAM_BYTES};

    fn machine() -> Machine {
        let mut m = Machine::new(0, vec![0; RAM_BYTES], vec![]);
        m.jit = Engine::new(true);
        assert!(m.jit.0.is_some(), "MAP_JIT unavailable");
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
        m.jit.0.as_mut().unwrap().heat[0] = HOT;
        for (page, physical, value) in [(0x86, 0x2000, 1), (0xc6, 0x3000, 2)] {
            m.pc = 0;
            m.next_pc = 4;
            m.cop0.write(2, page);
            m.cop0.tlb_op(2).unwrap();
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
        assert_eq!(m.jit.0.as_ref().unwrap().calls, 2);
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
        assert_eq!(m.jit.0.as_ref().unwrap().calls, 0);
    }

    fn compare_ram(ops: &[u32], base: u32, budget: u32, expected_calls: usize) {
        let mut fast = machine();
        let mut reference = Machine::new(0, vec![0; RAM_BYTES], vec![]);
        for m in [&mut fast, &mut reference] {
            m.regs[2] = base.into();
            m.regs[3] = 0x8877665544332211_feedface_deadbeef;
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
                2,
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
            0,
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
        assert_eq!(fast.jit.0.as_ref().unwrap().calls, 2);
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
    fn code_changes_and_short_budgets_bypass_cached_block() {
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
        m.run_quiet(6).unwrap();
        assert_eq!(m.regs[8], 166);
        m.pc = 0;
        m.next_pc = 4;
        m.write_ram(20, 9);
        m.run_quiet(8).unwrap();
        assert_eq!(m.regs[8], 182);
        assert_eq!(m.jit.0.as_ref().unwrap().calls, calls);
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
            for i in 1..8 {
                m.regs[i] = u128::MAX << 64 | u128::from(random()) << 32 | u128::from(random());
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
}
