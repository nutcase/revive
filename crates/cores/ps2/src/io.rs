//! Early EE peripherals. MMIO outside the implemented set stops the probe.
use crate::{Machine, timer::Timer};

pub const GIF_FIFO: u32 = 0x1000_6000;
const DMA_START: u32 = 1 << 8;
const D2_DONE: u32 = 1 << 2;
// Internal VIF pack bit, separate from width, sign and V2 replication.
const MASKED_V3_32: u8 = 1 << 4;

// Host diagnostics must not stop guest execution when the capture fills.
pub(super) fn capture_console(output: &mut Vec<u8>, value: u32) {
    if output.len() < 64 * 1024 {
        output.push(value as u8);
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Io {
    vif: [[u32; 2]; 2],
    pub links: [crate::sif::Link; 2],
    pub sif: [u32; 4],
    timers: [Timer; 4],
    status: u32,
    mask: u32,
    mch_command: u32,
    mch_data: u32,
    devices: u8,
    pub console: Vec<u8>,
    dma_enable: u32,
    dma_ctrl: u32,
    dma_stat: u32,
    gif_ctrl: u32,
    gif_addr: u32,
    gif_count: u32,
    // D_PCR, D_SQWC, D_RBSR, D_RBOR. Only D_PCR condition bits are active.
    dma_config: [u32; 4],
    gif_tag: u32,
    gif_stack: [u32; 2],
    gif_end: bool,
    #[serde(skip)]
    pub spr: [ScratchDma; 2],
    #[serde(skip)]
    pub vif1: VifDma,
    #[serde(skip)]
    pub ipu: crate::ipu::Ipu,
    #[serde(skip)]
    pub vif0: VifDma,
    #[serde(skip)]
    pub setup: [VifSetup; 2],
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct VifSetup {
    err: u32,
    mark: u32,
    mask: u32,
    mask_pending: bool,
    #[serde(skip)]
    pub(super) registers: VifRegisters,
    base: u32,
    offset: u32,
    itops: u32,
    mask_path3: bool,
    tag: u32,
    end: bool,
    payload: Option<Upload>,
    #[serde(with = "crate::state::bytes")]
    pub micro: Vec<u8>,
    #[serde(skip)]
    vu0_blocks: Option<Box<crate::vu1::Blocks>>,
    #[serde(skip)]
    pub vu: crate::vu1::Vu1,
    #[serde(with = "crate::state::bytes")]
    pub data: Vec<u8>,
    // VIF1 only. Snapshots reclaim its state first.
    #[serde(skip)]
    pub worker: Option<crate::vu1::Worker>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Upload {
    micro: bool,
    offset: usize,
    words: u32,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct VifRegisters {
    row: [u32; 4],
    col: [u32; 4],
    pending: Option<(bool, u8)>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct VifDma {
    ctrl: u32,
    addr: u32,
    count: u32,
    pub(super) reverse: bool,
    direct: u32,
    // Saved separately so older snapshots keep their VIF DMA layout.
    #[serde(skip)]
    pub(super) stack: [u32; 2],
}
impl VifSetup {
    pub fn valid(&self, id: usize) -> bool {
        let size = 4096 << (id * 2);
        (self.micro.is_empty() || self.micro.len() == size)
            && (self.data.is_empty() || self.data.len() == size)
            && self.base <= 1023
            && self.offset <= 1023
            && self
                .registers
                .pending
                .is_none_or(|(_, n)| n < 4 && !self.mask_pending && self.payload.is_none())
            && (self.vu.pack < MASKED_V3_32
                || (self.vu.pack == MASKED_V3_32
                    && self
                        .payload
                        .as_ref()
                        .is_none_or(|u| !u.micro && u.words <= 768)))
            && self.vu.valid(id)
            && self
                .payload
                .as_ref()
                .is_none_or(|u| (1..=1024).contains(&u.words))
    }

    // VCALLMS and VCALLMSR share the 4 KiB VU0 instruction memory.
    // Keep the derived cache with the code, outside the serialized state.
    pub(super) fn run_vu0(&mut self, start: Option<u16>) -> Result<(), String> {
        let blocks = self
            .vu0_blocks
            .get_or_insert_with(|| Box::new(crate::vu1::Blocks::new(512)));
        self.vu
            .execute::<true>(&self.micro, &mut self.data, start, blocks)
    }

    fn tops(&self) -> u32 {
        (self.base + if self.vu.dbf { self.offset } else { 0 }) & 1023
    }

    #[inline(always)]
    fn write_vector(&mut self, at: usize, size: usize, word: u128) -> Result<(), String> {
        if !self.defer_vector(at, word)? {
            if self.data.is_empty() {
                self.data.resize(size, 0);
            }
            self.data[at..at + 16].copy_from_slice(&word.to_le_bytes());
        }
        Ok(())
    }

    #[inline(always)]
    fn advance_upload(&mut self, vif: &[u32; 2], count: u32) {
        let upload = self.payload.as_mut().unwrap();
        upload.words -= count;
        let vector_done = match self.vu.pack {
            MASKED_V3_32 => upload.words.is_multiple_of(3),
            pack if pack & 8 != 0 => true, // V2-16
            pack => upload.words.is_multiple_of(4 >> (pack & 3)),
        };
        if count == 4 || !upload.micro && vector_done {
            self.vu.cycle = self.vu.cycle.wrapping_add(1);
            if self.vu.cycle == (vif[0] >> 8) as u16 {
                upload.offset += (vif[0] & 255).saturating_sub(vif[0] >> 8) as usize * 16;
                self.vu.cycle = 0;
            }
        }
        if upload.words == 0 {
            self.payload = None;
        }
    }

    // Four V4-32 words always finish exactly one vector. A cycle gap
    // or VU memory wrap can separate its tail from the next vector.
    #[inline(always)]
    fn unpack_v4_32(&mut self, vif: &[u32; 2], word: u128, size: usize) -> Result<(), String> {
        let upload = self.payload.as_mut().unwrap();
        let at = upload.offset & (size - 4);
        let tail = (upload.words as usize & 3) * 4;
        if tail == 0 {
            upload.offset = at + 16;
            self.advance_upload(vif, 4);
            return self.write_vector(at, size, word);
        }

        upload.offset = at + tail;
        self.advance_upload(vif, 4);
        // A partial first vector leaves at least one pending word.
        let upload = self.payload.as_mut().unwrap();
        let next = upload.offset & (size - 16);
        upload.offset = next + (16 - tail);
        if next == at + tail {
            return self.write_vector(at, size, word);
        }
        let bytes = word.to_le_bytes();
        if !self.defer_split(at, next, bytes)? {
            if self.data.is_empty() {
                self.data.resize(size, 0);
            }
            Self::write_split(&mut self.data, at, next, bytes);
        }
        Ok(())
    }

    pub(crate) fn write_split(data: &mut [u8], at: usize, next: usize, bytes: [u8; 16]) {
        let tail = 16 - (at & 15);
        data[at..at + tail].copy_from_slice(&bytes[..tail]);
        data[next..next + 16 - tail].copy_from_slice(&bytes[tail..]);
    }

    // A complete DMA qword contains two V4-16 vectors, or four
    // V4-8 / V2-16 vectors. Expand once before applying STCYCL gaps.
    #[inline(never)]
    fn unpack_quad(&mut self, vif: &[u32; 2], word: u128, size: usize) -> Result<(), String> {
        // STCYCL, wrap and remaining word count are observable by the EE.
        // Only the independent sign/zero extension goes to the VU1 worker.
        let pack = self.vu.pack;
        let half = pack & 11 == 1;
        let mut offsets = [0u16; 4];
        for dst in &mut offsets[..if half { 2 } else { 4 }] {
            let upload = self.payload.as_mut().unwrap();
            let at = upload.offset & (size - 16);
            *dst = at as u16;
            upload.offset = at + 16;
            self.advance_upload(vif, if half { 2 } else { 1 });
        }
        let bytes = word.to_le_bytes();
        if !self.defer_packed(pack, offsets, bytes)? {
            if self.data.is_empty() {
                self.data.resize(size, 0);
            }
            Self::expand(&mut self.data, pack, offsets, bytes);
        }
        Ok(())
    }

    pub(crate) fn expand(data: &mut [u8], format: u8, offsets: [u16; 4], bytes: [u8; 16]) {
        let unsigned = format & 4 != 0;
        let pack = format & 11;

        let mut vectors = [0; 4];
        let count = if pack == 2 {
            for (dst, v) in vectors.iter_mut().zip(bytes.as_chunks::<4>().0) {
                *dst = u128::from_le_bytes(
                    v.map(|x| if unsigned { x as u32 } else { x as i8 as u32 })
                        .map(u32::to_le_bytes)
                        .as_flattened()
                        .try_into()
                        .unwrap(),
                );
            }
            4
        } else {
            let mut lanes = [0u32; 8];
            for (lane, b) in lanes.iter_mut().zip(bytes.as_chunks::<2>().0) {
                let x = u16::from_le_bytes(*b);
                *lane = if unsigned { x as u32 } else { x as i16 as u32 };
            }
            if pack == 9 {
                for (dst, &[x, y]) in vectors.iter_mut().zip(lanes.as_chunks::<2>().0) {
                    let pair = x as u128 | (y as u128) << 32;
                    *dst = pair | (pair << 64);
                }
                4
            } else {
                for (dst, v) in vectors.iter_mut().zip(lanes.as_chunks::<4>().0) {
                    *dst = u128::from_le_bytes(
                        v.map(u32::to_le_bytes).as_flattened().try_into().unwrap(),
                    );
                }
                2
            }
        };
        for (at, v) in offsets.into_iter().zip(&vectors[..count]) {
            let at = usize::from(at);
            data[at..at + 16].copy_from_slice(&v.to_le_bytes());
        }
    }

    // V3-32 consumes three words per destination vector. A vector may
    // span DMA tags. Finish W with Z so no extra input word is consumed.
    fn unpack_xyz(&mut self, vif: &[u32; 2], id: usize, cmd: u32) -> Result<(), String> {
        let size = 4096 << (id * 2);
        let upload = self.payload.as_mut().unwrap();
        let index = (3 - upload.words as usize % 3) % 3;
        let at = upload.offset & (size - 16);
        let cycle = self.vu.cycle.min(3) as usize;
        if index == 2 {
            upload.offset = at + 16;
        }
        self.advance_upload(vif, 1);
        let mask = self.mask >> (cycle * 8);
        let last = if index == 2 { 3 } else { index };
        for lane in index..=last {
            let word = match (mask >> (lane * 2)) & 3 {
                0 if lane == 3 => 0, // V3 leaves the source W unspecified.
                0 => cmd,
                1 => self.registers.row[lane],
                2 => self.registers.col[cycle],
                _ => continue, // Protect this lane, including deferred writes.
            };
            let dest = at + 4 * lane;
            if !self.defer_write(false, dest, word)? {
                if self.data.is_empty() {
                    self.data.resize(size, 0);
                }
                self.data[dest..dest + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        Ok(())
    }

    fn command(&mut self, vif: &mut [u32; 2], id: usize, cmd: u32) -> Result<(), String> {
        if self.payload.is_some() && self.vu.pack == MASKED_V3_32 {
            return self.unpack_xyz(vif, id, cmd);
        }
        if let Some(mut upload) = self.payload.take() {
            let size = 4096 << (id * 2);
            let vl = self.vu.pack & 3;
            let width = 32 >> vl;
            let pair = self.vu.pack & 8 != 0;
            // Each V2-16 or V4-8 word expands to one complete vector.
            if !upload.micro
                && upload.offset & 15 == 0
                && matches!((pair, vl), (true, 1) | (false, 2))
            {
                let unsigned = self.vu.pack & 4 != 0;
                let lanes = if pair {
                    let [x, y] = [cmd as u16, (cmd >> 16) as u16]
                        .map(|v| if unsigned { v as u32 } else { v as i16 as u32 });
                    [x, y, x, y]
                } else {
                    cmd.to_le_bytes()
                        .map(|v| if unsigned { v as u32 } else { v as i8 as u32 })
                };
                let at = upload.offset & (size - 16);
                let [x, y, z, w] = lanes.map(u128::from);
                self.write_vector(at, size, x | y << 32 | z << 64 | w << 96)?;
                upload.offset = at + 16;
            } else {
                for j in 0..if pair { 4 } else { 1 << vl } {
                    let i = if pair { j % 2 } else { j };
                    let word = cmd >> (i * width);
                    let word = if self.vu.pack & 4 != 0 {
                        word & (u32::MAX >> (32 - width))
                    } else {
                        ((word << (32 - width)) as i32 >> (32 - width)) as u32
                    };
                    let at = upload.offset & (size - 4);
                    if !self.defer_write(upload.micro, at, word)? {
                        let dst = if upload.micro {
                            &mut self.micro
                        } else {
                            &mut self.data
                        };
                        if dst.is_empty() {
                            dst.resize(size, 0);
                        }
                        if upload.micro
                            && let Some(blocks) = self.vu0_blocks.as_mut()
                            && dst[at..at + 4] != word.to_le_bytes()
                        {
                            blocks.invalidate();
                        }
                        dst[at..at + 4].copy_from_slice(&word.to_le_bytes());
                    }
                    upload.offset = at + 4;
                }
            }
            self.payload = Some(upload);
            self.advance_upload(vif, 1);
            return Ok(());
        }
        if let Some((col, index)) = self.registers.pending {
            let dst = if col {
                &mut self.registers.col
            } else {
                &mut self.registers.row
            };
            dst[index as usize] = cmd;
            self.registers.pending = (index < 3).then_some((col, index + 1));
            return Ok(());
        }
        if self.mask_pending {
            self.mask = cmd;
            self.mask_pending = false;
            return Ok(());
        }
        match cmd >> 24 {
            0 | 0x10 | 0x11 | 0x13 => (),
            2 if id == 1 => {
                self.offset = cmd & 1023;
                self.vu.dbf = false;
            }
            3 if id == 1 => self.base = cmd & 1023,
            4 => self.itops = cmd & if id == 0 { 255 } else { 1023 },
            6 if id == 1 => self.mask_path3 = cmd & 0x8000 != 0,
            0x20 => self.mask_pending = true,
            0x30 | 0x31 => self.registers.pending = Some((cmd >> 24 == 0x31, 0)),
            // MPG, masked V3-32 or unmasked V2-16 / V4-32,16,8. V2 repeats XY in ZW.
            // STCYCL with CL > WL skips destination vectors between groups.
            kind @ (0x4a | 0x65 | 0x6c..=0x6e | 0x78)
                if kind == 0x4a || (vif[1] == 0 && (vif[0] & 255) >= (vif[0] >> 8)) =>
            {
                let micro = kind == 0x4a;
                let words = if micro { 2 } else { 4 };
                let count = match (cmd >> 16) & 255 {
                    0 => 256,
                    n => n,
                };
                let mut offset = cmd & 0xffff;
                if !micro {
                    offset &= 1023;
                    if id == 1 && cmd & 0x8000 != 0 {
                        offset += self.tops();
                    }
                }
                self.vu.pack = if kind == 0x78 {
                    MASKED_V3_32
                } else if micro {
                    0
                } else {
                    (kind & 3 | ((cmd >> 12) & 4) | if kind == 0x65 { 8 } else { 0 }) as u8
                };
                self.vu.cycle = 0;
                self.payload = Some(Upload {
                    micro,
                    offset: (offset * words * 4) as usize,
                    words: if kind == 0x78 {
                        count * 3
                    } else if kind == 0x65 {
                        count
                    } else {
                        (count * words) >> (self.vu.pack & 3)
                    },
                });
            }
            0x14 | 0x15 | 0x17 if id == 1 => {
                self.vu.top = self.tops() as u16;
                self.vu.itop = self.itops as u16;
                self.vu.dbf = !self.vu.dbf;
                self.run_vu1((cmd >> 24 != 0x17).then_some(cmd as u16))?;
            }
            7 => self.mark = cmd & 0xffff,
            1 => vif[0] = cmd & 0xffff,
            5 => vif[1] = cmd & 3,
            _ => return Err(format!("unsupported VIF command {cmd:#010x} {vif:x?}")),
        }
        Ok(())
    }
}

// Each source chain has its own two-level return stack. CALL saves
// the address following the inline data, even for a scratchpad callee.
struct SourceTag {
    addr: u32,
    next: u32,
    count: u32,
    end: bool,
}

fn source_chain(
    channel: &str,
    tag: u64,
    ctrl: &mut u32,
    tadr: u32,
    stack: &mut [u32; 2],
) -> Result<SourceTag, String> {
    let id = (tag >> 28) & 7;
    let addr = (tag >> 32) as u32 & !15;
    let inline = tadr.wrapping_add(16);
    let count = tag as u32 & 0xffff;
    let after = inline.wrapping_add(16 * count);
    *ctrl = (*ctrl & 0xffff) | (tag as u32 & 0xffff0000);
    let mut end = matches!(id, 0 | 7) || (tag & (1 << 31) != 0 && *ctrl & 0x80 != 0);
    let depth = ((*ctrl >> 4) & 3) as usize;
    let (addr, next) = match id {
        0 | 3 => (addr, inline),  // REFE, REF
        1 | 7 => (inline, after), // CNT, END
        2 => (inline, addr),      // NEXT
        5 => {
            *stack
                .get_mut(depth)
                .ok_or_else(|| format!("{channel} DMA stack overflow"))? = after;
            *ctrl += 16;
            (inline, addr)
        }
        6 if depth == 0 => {
            end = true;
            (inline, after)
        }
        6 => {
            let next = *stack
                .get(depth - 1)
                .ok_or_else(|| format!("invalid {channel} DMA stack"))?;
            *ctrl -= 16;
            (inline, next)
        }
        _ => return Err(format!("unsupported {channel} DMA tag {id}")),
    };
    Ok(SourceTag {
        addr,
        next,
        count,
        end,
    })
}

impl VifDma {
    #[inline]
    fn feed(
        &mut self,
        setup: &mut VifSetup,
        vif: &mut [u32; 2],
        id: usize,
        cmd: u32,
    ) -> Result<(), String> {
        if self.direct > 0 {
            setup.vu.partial |= u128::from(cmd) << (32 * setup.vu.parts);
            setup.vu.parts += 1;
            if setup.vu.parts == 4 {
                crate::vu1::Vu1::check_gif_len(setup.vu.gif.len() + 1)?;
                setup.vu.gif.push(std::mem::take(&mut setup.vu.partial));
                setup.vu.parts = 0;
                self.direct -= 1;
            }
            Ok(())
        } else if id == 1
            && matches!(cmd >> 24, 0x50 | 0x51)
            && setup.payload.is_none()
            && !setup.mask_pending
            && setup.registers.pending.is_none()
        {
            self.direct = match cmd & 65535 {
                0 => 65536,
                n => n,
            };
            Ok(())
        } else {
            setup.command(vif, id, cmd)
        }
    }

    #[inline(always)]
    fn payload_word(
        &mut self,
        setup: &mut VifSetup,
        vif: &mut [u32; 2],
        id: usize,
        word: u128,
    ) -> Result<(), String> {
        let size = 4096 << (id * 2);
        // A DIRECT qword aligned with the GIF FIFO needs no assembly.
        if self.direct != 0 && setup.vu.parts == 0 && setup.vu.partial == 0 {
            crate::vu1::Vu1::check_gif_len(setup.vu.gif.len() + 1)?;
            setup.vu.gif.push(word);
            self.direct -= 1;
        } else if let Some(upload) = &setup.payload
            && self.direct == 0
            && !upload.micro
            && upload.words >= 4
            && upload.offset & 15 == 0
            && matches!(setup.vu.pack & 11, 1 | 2 | 9)
            && (setup.vu.pack & 11 != 1 || upload.words.is_multiple_of(2))
        {
            setup.unpack_quad(vif, word, size)?;
        } else if let Some(upload) = &setup.payload
            && self.direct == 0
            && !upload.micro
            && setup.vu.pack & (11 | MASKED_V3_32) == 0
            && upload.words >= 4
            // An incomplete vector must end on a 16-byte boundary.
            && (upload.offset / 4 + upload.words as usize) & 3 == 0
        {
            setup.unpack_v4_32(vif, word, size)?;
        } else {
            for i in 0..4 {
                self.feed(setup, vif, id, (word >> (i * 32)) as u32)?;
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn tick(
        &mut self,
        mem: &mut crate::memory::Memory,
        gs: &mut crate::gs::Graphics,
        id: usize,
        setup: &mut VifSetup,
        vif: &mut [u32; 2],
    ) -> Result<bool, String> {
        debug_assert_ne!(self.ctrl & DMA_START, 0);
        if self.count == 0 && self.ctrl & 4 != 0 && !setup.end {
            let tag = Io::dma_word(mem, setup.tag)?;
            let chain = source_chain(
                if id == 0 { "VIF0" } else { "VIF1" },
                tag as u64,
                &mut self.ctrl,
                setup.tag,
                &mut self.stack,
            )?;
            self.addr = chain.addr;
            setup.tag = chain.next;
            self.count = chain.count;
            setup.end = chain.end;
            if self.ctrl & 0x40 != 0 {
                self.feed(setup, vif, id, (tag >> 64) as u32)?;
                self.feed(setup, vif, id, (tag >> 96) as u32)?;
            }
            return Ok(false);
        }
        if self.count > 0 {
            if self.ctrl & 1 == 0 {
                if !self.reverse || !gs.busdir {
                    return Ok(false);
                }
                mem.write(Io::dma_address(self.addr)?, &gs.read_image()?)?;
            } else {
                let word = Io::dma_word(mem, self.addr)?;
                self.payload_word(setup, vif, id, word)?;
            }
            self.addr = self.addr.wrapping_add(16);
            self.count -= 1;
        }
        if self.count != 0 || self.ctrl & 4 != 0 && !setup.end {
            return Ok(false);
        }
        self.ctrl &= !DMA_START;
        Ok(true)
    }
}

// Channels 8 and 9 transfer one quadword per tick, with a wrapping
// 14-bit scratchpad address independent of the main memory address.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ScratchDma {
    ctrl: u32,
    addr: u32,
    count: u32,
    scratch: u32,
}
impl ScratchDma {
    fn tick(&mut self, mem: &mut crate::memory::Memory, to_spr: bool) -> Result<bool, String> {
        debug_assert_ne!(self.ctrl & DMA_START, 0);
        if self.count != 0 {
            let scratch = 0x7000_0000 | self.scratch;
            let (src, dst) = if to_spr {
                (self.addr, scratch)
            } else {
                (scratch, self.addr)
            };
            mem.write(dst, &mem.read::<16>(src)?)?;
            self.scratch = self.scratch.wrapping_add(16) & 0x3ff0;
            self.addr = self.addr.wrapping_add(16);
            self.count -= 1;
        }
        if self.count != 0 {
            return Ok(false);
        }
        self.ctrl &= !DMA_START;
        Ok(true)
    }
}

impl Io {
    pub fn new() -> Self {
        Self {
            dma_enable: 0x1201,
            ..Self::default()
        }
    }

    pub fn tick_sif(
        &mut self,
        mem: &mut crate::memory::Memory,
        enabled: u32,
    ) -> Result<u32, String> {
        let mut done = 0;
        if self.dma_ctrl & 1 != 0 && self.dma_enable & 0x10000 == 0 {
            for (i, link) in self.links.iter_mut().enumerate() {
                if enabled & (0x800 << (i * 4)) == 0 {
                    continue;
                }
                let (ee, iop) = if i == 0 {
                    link.send_to_ee(mem)?
                } else {
                    link.send_to_iop(mem)?
                };
                if ee {
                    self.dma_stat |= 1 << (5 + i);
                }
                if iop {
                    done |= 1 << (2 + i);
                }
            }
        }
        Ok(done)
    }

    // MADR bit 31 selects the wrapping 16 KiB scratchpad in either direction.
    fn dma_address(address: u32) -> Result<u32, String> {
        match address {
            0..=0x01ff_ffff => Ok(address),
            0x8000_0000..=0xffff_ffff => Ok(0x7000_0000 | (address & 0x3fff)),
            _ => Err(format!("DMA outside RAM at {address:#010x}")),
        }
    }

    #[inline(always)]
    pub(super) fn dma_word(mem: &crate::memory::Memory, address: u32) -> Result<u128, String> {
        Ok(u128::from_le_bytes(mem.read(Self::dma_address(address)?)?))
    }

    fn gif_chain(&mut self, mem: &crate::memory::Memory) -> Result<(), String> {
        let tag = Self::dma_word(mem, self.gif_tag)? as u64;
        let chain = source_chain(
            "GIF",
            tag,
            &mut self.gif_ctrl,
            self.gif_tag,
            &mut self.gif_stack,
        )?;
        self.gif_addr = chain.addr;
        self.gif_tag = chain.next;
        self.gif_count = chain.count;
        self.gif_end = chain.end;
        Ok(())
    }

    pub fn dma_condition(&self) -> bool {
        let selected = self.dma_config[0] & 0x3ff;
        self.dma_stat & selected == selected
    }
    fn dma_active(&self) -> bool {
        (self.vif0.ctrl | self.vif1.ctrl | self.gif_ctrl | self.spr[0].ctrl | self.spr[1].ctrl)
            & DMA_START
            != 0
    }

    // Only one forward graphics channel may run during a batch. EE MMIO
    // ends the batch before it can change the channel or the PATH3 mask.
    pub(super) fn graphics_dma_only(&self) -> bool {
        let vif1 = self.vif1.ctrl & DMA_START != 0;
        let gif = self.gif_ctrl & DMA_START != 0;
        (vif1 && !gif && self.vif1.ctrl & 1 != 0 || gif && !vif1 && !self.setup[1].mask_path3)
            && (self.vif0.ctrl | self.spr[0].ctrl | self.spr[1].ctrl) & DMA_START == 0
            && self.dma_ctrl & 1 != 0
            && self.dma_enable & 0x10000 == 0
            && !self.ipu.active()
            && !self.links.iter().any(crate::sif::Link::active)
    }

    // The first DMA tick has already run. Only defer payload reads from
    // one physical RAM page. Stop before any chain tag, page crossing or
    // completion tick (which can redirect the very next EE fetch).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[inline]
    pub(super) fn native_dma_window(&self, budget: u32) -> Option<(u32, usize)> {
        let (addr, remaining) = if self.vif1.ctrl & DMA_START != 0 {
            (self.vif1.addr, self.vif1.count)
        } else {
            (self.gif_addr, self.gif_count)
        };
        if addr as usize >= crate::RAM_BYTES {
            return None;
        }
        let words = (4096 - (addr & 4095)) / 16;
        Some((budget.min(remaining).min(1 + words), (addr >> 12) as usize))
    }

    pub(super) fn timer_limit(&self) -> u32 {
        self.timers.iter().map(Timer::quiet_ticks).min().unwrap()
    }

    pub fn quiet_ticks(&self) -> u32 {
        if self.ipu.active()
            || self.setup[1].has_path1()
            || self.dma_active()
            || self.links.iter().any(crate::sif::Link::active)
        {
            return 0;
        }
        self.timer_limit()
    }

    pub fn advance_idle(&mut self, ticks: u32) {
        for timer in &mut self.timers {
            timer.advance_idle(ticks);
        }
    }

    pub fn pending(&self) -> (bool, bool) {
        (
            self.status & self.mask != 0,
            self.dma_stat & (self.dma_stat >> 16) & (D2_DONE | 3 | 0x18 | 0x60 | 0x300) != 0,
        )
    }

    // Model the two RDRAM devices queried during boot. No bus latency.
    fn rdram_reply(&mut self) -> u32 {
        if self.mch_command & 0x3c0 != 0 {
            return 0;
        }
        match (self.mch_command >> 16) & 0xfff {
            0x21 if self.devices < 2 => {
                self.devices += 1;
                0x1f
            }
            0x23 => 0x0d0d,
            0x24 => 0x90,
            0x40 => self.mch_command & 31,
            _ => 0,
        }
    }

    pub fn vif_fifo(&mut self, p: u32, q: u128) -> Result<(), String> {
        let id = ((p >> 12) & 1) as usize;
        let vif = &mut self.vif[id];
        let setup = &mut self.setup[id];
        let dma = if id == 1 {
            &mut self.vif1
        } else {
            &mut self.vif0
        };
        for i in 0..4 {
            dma.feed(setup, vif, id, (q >> (i * 32)) as u32)?;
        }
        Ok(())
    }

    // Side-effect-free channel registers. These always reflect the
    // current DMA tick, even when the EE clock update is deferred.
    pub(super) fn read_graphics_dma(&self, p: u32) -> Option<u32> {
        Some(match p {
            0x1000_9000 => self.vif1.ctrl,
            0x1000_9010 => self.vif1.addr,
            0x1000_9020 => self.vif1.count,
            0x1000_9030 => self.setup[1].tag,
            0x1000_9040 | 0x1000_9050 => self.vif1.stack[(p >> 4 & 1) as usize],
            0x1000_a000 => self.gif_ctrl,
            0x1000_a010 => self.gif_addr,
            0x1000_a020 => self.gif_count,
            0x1000_a030 => self.gif_tag,
            0x1000_a040 | 0x1000_a050 => self.gif_stack[(p >> 4 & 1) as usize],
            _ => return None,
        })
    }

    pub fn read(&mut self, p: u32) -> Result<u32, String> {
        let bad = || format!("unsupported MMIO read at {p:#010x}");
        Ok(match p {
            0x10002000..=0x10002037 | 0x1000b000..=0x1000b030 | 0x1000b400..=0x1000b430 => {
                return self.ipu.read(p);
            }
            0x1000_0000..=0x1000_1830 => self.timers[((p >> 11) & 3) as usize]
                .read(p & 0x7ff)
                .ok_or_else(bad)?,
            0x1000_3900..=0x1000_3970 | 0x1000_3d00..=0x1000_3d70 if p & 15 == 0 => {
                let regs = &self.setup[((p >> 10) & 1) as usize].registers;
                let values = if p & 0x40 == 0 { &regs.row } else { &regs.col };
                values[((p >> 4) & 3) as usize]
            }
            0x10003820 | 0x10003c20 => self.setup[((p >> 10) & 1) as usize].err,
            0x10003800 => 0,
            0x10003830 | 0x10003c30 => self.setup[((p >> 10) & 1) as usize].mark,
            0x10003870 | 0x10003c70 => self.setup[((p >> 10) & 1) as usize].mask,
            0x10003890 | 0x10003c90 => self.setup[((p >> 10) & 1) as usize].itops,
            0x10003ca0 => self.setup[1].base,
            0x10003cc0 => self.setup[1].tops(),
            0x10003cd0 => self.setup[1].vu.itop.into(),
            0x10003ce0 => self.setup[1].vu.top.into(),
            0x10003cb0 => self.setup[1].offset,
            0x10003840 | 0x10003c40 => self.vif[((p >> 10) & 1) as usize][0],
            0x10003850 | 0x10003c50 => self.vif[((p >> 10) & 1) as usize][1],
            0x1000f200 | 0x1000f210 | 0x1000f220 | 0x1000f230 => self.sif[((p >> 4) & 3) as usize],
            0x1000_d000..=0x1000_d480 => {
                let channel = &self.spr[(p >> 10 & 1) as usize];
                match p & 0x3ff {
                    0 => channel.ctrl,
                    0x10 => channel.addr,
                    0x20 => channel.count,
                    0x80 => channel.scratch,
                    _ => return Err(bad()),
                }
            }
            0x1000_3020 => {
                if self.gif_ctrl & DMA_START != 0 {
                    3 << 10
                } else {
                    0
                }
            }
            0x1000_3c00 => {
                ((self.vif1.reverse as u32) << 23) | ((self.setup[1].vu.dbf as u32) << 7)
            }
            0x1000_8000 => self.vif0.ctrl,
            0x1000_8010 => self.vif0.addr,
            0x1000_8020 => self.vif0.count,
            0x1000_8030 => self.setup[0].tag,
            0x1000_8040 | 0x1000_8050 => self.vif0.stack[(p >> 4 & 1) as usize],
            0x1000c000..=0x1000c030 | 0x1000c400..=0x1000c430 if p & 15 == 0 => {
                self.links[(p >> 10 & 1) as usize].ee[(p >> 4 & 3) as usize]
            }
            0x1000e020 | 0x1000e030 | 0x1000e040 | 0x1000e050 => {
                self.dma_config[((p - 0x1000e020) >> 4) as usize]
            }
            0x1000_e000 => self.dma_ctrl,
            0x1000_e010 => self.dma_stat,
            0x1000_f000 => self.status,
            0x1000_f010 => self.mask,
            0x1000_f430 => 0,
            0x1000_f440 => self.rdram_reply(),
            0x1000_f520 => self.dma_enable,
            _ => return self.read_graphics_dma(p).ok_or_else(bad),
        })
    }

    pub fn write(&mut self, p: u32, value: u32) -> Result<(), String> {
        match p {
            0x10002000..=0x10002037 | 0x1000b000..=0x1000b030 | 0x1000b400..=0x1000b430 => {
                return self.ipu.write(p, value);
            }
            0x1000_0000..=0x1000_1830 => {
                self.timers[((p >> 11) & 3) as usize].write(p & 0x7ff, value as u16)?
            }
            0x1000_3900..=0x1000_3970 | 0x1000_3d00..=0x1000_3d70 if p & 15 == 0 => {
                let regs = &mut self.setup[((p >> 10) & 1) as usize].registers;
                let values = if p & 0x40 == 0 {
                    &mut regs.row
                } else {
                    &mut regs.col
                };
                values[((p >> 4) & 3) as usize] = value;
            }
            0x10003820 | 0x10003c20 => self.setup[((p >> 10) & 1) as usize].err = value & 7,
            0x10003830 | 0x10003c30 => self.setup[((p >> 10) & 1) as usize].mark = value & 0xffff,
            0x10003810 | 0x10003c10 if value == 1 => {
                let id = ((p >> 10) & 1) as usize;
                self.vif[id] = [0; 2];
                let old = &mut self.setup[id];
                old.reclaim()?;
                old.discard_started();
                // FBRST resets the interface, leaving VU memories and TADR intact.
                *old = VifSetup {
                    vu: crate::vu1::Vu1 {
                        vf: std::mem::take(&mut old.vu.vf),
                        vi: old.vu.vi,
                        ..Default::default()
                    },
                    tag: old.tag,
                    end: old.end,
                    micro: std::mem::take(&mut old.micro),
                    data: std::mem::take(&mut old.data),
                    worker: old.worker.take(),
                    ..Default::default()
                };
                if p == 0x10003c10 {
                    self.vif1.direct = 0;
                    self.vif1.reverse = false;
                }
            }
            0x1000f200 => self.sif[0] = value,
            0x1000f220 => self.sif[2] |= value,
            0x1000f230 => self.sif[3] &= !value,
            0x1000_d000..=0x1000_d480 => {
                let channel = &mut self.spr[(p >> 10 & 1) as usize];
                match p & 0x3ff {
                    0 if value & DMA_START == 0 || value & 0xc == 0 => channel.ctrl = value,
                    0x10 => channel.addr = value & 0x7fff_fff0,
                    0x20 => channel.count = value & 0xffff,
                    0x80 => channel.scratch = value & 0x3ff0,
                    0x30 | 0x40 | 0x50 if value == 0 => (),
                    _ => {
                        return Err(format!(
                            "unsupported scratchpad DMA write {p:#010x}={value:#x}"
                        ));
                    }
                }
            }
            0x1000_3c00 => self.vif1.reverse = value & (1 << 23) != 0,
            0x1000_8000 | 0x1000_9000 => {
                let id = ((p >> 12) & 1) as usize;
                let dma = if id == 1 {
                    &mut self.vif1
                } else {
                    &mut self.vif0
                };
                if value & DMA_START != 0 {
                    if value & 8 != 0 || (value & 1 == 0 && (id == 0 || value & 4 != 0)) {
                        return Err(format!("unsupported VIF{id} DMA mode {value:#x}"));
                    }
                    self.setup[id].end = false;
                }
                dma.ctrl = value;
            }
            0x1000_8010 => self.vif0.addr = value & !15,
            0x1000_8020 => self.vif0.count = value & 65535,
            0x1000_8030 => self.setup[0].tag = value & !15,
            0x1000_8040 | 0x1000_8050 => self.vif0.stack[(p >> 4 & 1) as usize] = value & !15,
            0x1000_9040 | 0x1000_9050 => self.vif1.stack[(p >> 4 & 1) as usize] = value & !15,
            0x1000_9030 => self.setup[1].tag = value & !15,
            0x1000_9010 => self.vif1.addr = value & !15,
            0x1000_9020 => self.vif1.count = value & 65535,
            0x1000_a000 => {
                // Keep TTE in CHCR. Only VIF consumes the two extra tag
                // words as commands. PATH3 receives whole payload qwords.
                if value & DMA_START != 0 && value & 8 != 0 {
                    return Err(format!("unsupported GIF DMA mode {value:#010x}"));
                }
                self.gif_ctrl = value;
                self.gif_end = value & 4 == 0;
            }
            0x1000_a010 => self.gif_addr = value & !15,
            0x1000_a020 => self.gif_count = value & 0xffff,
            0x1000c000..=0x1000c030 | 0x1000c400..=0x1000c430 if p & 15 == 0 => {
                let index = (p >> 4 & 3) as usize;
                self.links[(p >> 10 & 1) as usize].ee[index] = match index {
                    0 => value,
                    2 => value & 65535,
                    _ => value & !15,
                };
            }
            0x1000a030 => self.gif_tag = value & !15,
            0x1000a040 | 0x1000a050 => self.gif_stack[(p >> 4 & 1) as usize] = value & !15,
            0x1000e020 | 0x1000e030 | 0x1000e040 | 0x1000e050 => {
                self.dma_config[((p - 0x1000e020) >> 4) as usize] = value
            }
            0x1000_e000 => self.dma_ctrl = value,
            0x1000_e010 => {
                self.dma_stat &= !(value & 0xffff);
                self.dma_stat ^= value & 0x63ff_0000;
            }
            0x1000_f000 => self.status &= !value,
            0x1000_f010 => self.mask ^= value & 0x7fff,
            0x1000_f180 => capture_console(&mut self.console, value),
            0x1000_f430 => {
                if (value >> 16) & 0xfff == 0x21
                    && value & 0x3c0 == 0x40
                    && self.mch_data & 0x80 == 0
                {
                    self.devices = 0;
                }
                self.mch_command = value;
            }
            0x1000_f440 => self.mch_data = value,
            0x1000_f590 => self.dma_enable = value,
            // SDK initialization clears the same register block on all ten channels,
            // including unused ASR, TADR and SADR slots. Never swallow a DMA start.
            _ if value == 0
                && matches!(
                    p & !0xff,
                    0x1000_8000
                        | 0x1000_9000
                        | 0x1000_a000
                        | 0x1000_b000
                        | 0x1000_b400
                        | 0x1000_c000
                        | 0x1000_c400
                        | 0x1000_c800
                )
                && matches!(p & 0xff, 0 | 0x10 | 0x20 | 0x30 | 0x40 | 0x50 | 0x80) => {}
            _ => {
                return Err(format!(
                    "unsupported MMIO write at {p:#010x} value={value:#010x}"
                ));
            }
        }
        Ok(())
    }
}

impl Machine {
    // PATH1 output from the preceding tick is always forwarded before
    // the next VIF1 or GIF transfer, including when clocks are batched.
    #[inline(always)]
    pub(super) fn tick_graphics_dma(&mut self, pc: u32) -> Result<bool, String> {
        let error = |e| format!("EE at {pc:#010x}: {e}");
        if self.io.setup[1].has_path1() {
            self.io.setup[1].forward(&mut self.gs).map_err(error)?;
        }
        if self.io.vif1.ctrl & DMA_START != 0 {
            self.tick_vif1()
        } else {
            self.tick_gif()
        }
        .map_err(error)
    }

    // native_dma_window excludes tags, completion and page crossings.
    // VIF can produce PATH1/2 traffic on any word, including the last:
    // keep the final output pending for the following device tick.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(super) fn advance_native_dma(&mut self, count: u32) -> Result<(), String> {
        let io = &mut self.io;
        let setup = &mut io.setup[1];
        let vif = io.vif1.ctrl & DMA_START != 0;
        let addr = if vif { io.vif1.addr } else { io.gif_addr } as usize;
        let bytes = &self.mem.ram[addr..addr + count as usize * 16];
        let words = bytes.as_chunks::<16>().0;
        if vif {
            let dma = &mut io.vif1;
            debug_assert!(count < dma.count);
            for &word in words {
                if setup.has_path1() {
                    setup.forward(&mut self.gs)?;
                }
                dma.payload_word(setup, &mut io.vif[1], 1, u128::from_le_bytes(word))?;
                dma.addr += 16;
                dma.count -= 1;
            }
        } else {
            debug_assert!(count < io.gif_count);
            if setup.has_path1() {
                setup.forward(&mut self.gs)?;
            }
            // PATH3 must not overtake a pending VU1 program or its output.
            if !setup.has_queued() && self.gs.try_queue_gif_dma(words) {
                io.gif_addr += count * 16;
                io.gif_count -= count;
                return Ok(());
            }
            for &word in words {
                setup.push_gif(&mut self.gs, u128::from_le_bytes(word))?;
                io.gif_addr += 16;
                io.gif_count -= 1;
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn tick_vif1(&mut self) -> Result<bool, String> {
        let io = &mut self.io;
        let done = io.vif1.tick(
            &mut self.mem,
            &mut self.gs,
            1,
            &mut io.setup[1],
            &mut io.vif[1],
        )?;
        if done {
            io.dma_stat |= 2;
        }
        Ok(done)
    }

    pub(super) fn tick_devices(&mut self) -> Result<(), String> {
        self.cop0.tick();
        let boundary = self.gs.field_ticks == crate::gs::FIELD_TICKS - 1;
        if boundary {
            self.sync_gif()?;
        }
        let frames = self.gs.frames;
        let field = if boundary && self.native_scanout.valid(&self.gs) {
            self.native_scanout.field(&mut self.gs)?;
            true
        } else {
            self.gs.tick()?
        };
        if field {
            let drawn = self.gs.frames != frames;
            if let Some(display) = &mut self.display_2x
                && display.field(&mut self.gs, drawn).is_none()
            {
                self.set_double_resolution(false)?;
            }
            let io = &mut self.io;
            io.status |= 1 << 2;
            if let Some(iop) = &mut self.iop {
                iop.vblank(true);
            }
        } else if self.gs.blank_ended() {
            self.io.status |= 1 << 3;
            if let Some(iop) = &mut self.iop {
                iop.vblank(false);
            }
        }
        let io = &mut self.io;
        for (i, t) in io.timers.iter_mut().enumerate() {
            if t.tick() {
                io.status |= 1 << (9 + i);
            }
        }
        if io.setup[1].has_path1() {
            io.setup[1].forward(&mut self.gs)?;
        }
        if io.ipu.active() && io.dma_ctrl & 1 != 0 && io.dma_enable & 0x10000 == 0 {
            io.dma_stat |= io.ipu.tick(&mut self.mem)?;
        }
        if io.dma_ctrl & 1 == 0 || io.dma_enable & 0x10000 != 0 || !io.dma_active() {
            return Ok(());
        }
        if io.vif0.ctrl & DMA_START != 0
            && io.vif0.tick(
                &mut self.mem,
                &mut self.gs,
                0,
                &mut io.setup[0],
                &mut io.vif[0],
            )?
        {
            io.dma_stat |= 1;
        }
        // A reverse transfer reads the GS directly.
        if io.vif1.ctrl & (DMA_START | 1) == DMA_START && io.vif1.reverse {
            io.setup[1].drain(&mut self.gs, true)?;
        }
        if io.vif1.ctrl & DMA_START != 0 {
            self.tick_vif1()?;
        }
        let io = &mut self.io;
        for (i, channel) in io.spr.iter_mut().enumerate() {
            if channel.ctrl & DMA_START != 0 && channel.tick(&mut self.mem, i == 1)? {
                io.dma_stat |= 1 << (8 + i);
            }
        }
        if io.gif_ctrl & DMA_START == 0 || io.setup[1].mask_path3 {
            return Ok(());
        }
        self.tick_gif().map(|_| ())
    }

    #[inline(never)]
    fn tick_gif(&mut self) -> Result<bool, String> {
        let io = &mut self.io;
        // Transfer at most one quadword per tick so a guest cannot bypass the budget.
        if io.gif_count > 0 {
            let word = Io::dma_word(&self.mem, io.gif_addr)?;
            io.setup[1].push_gif(&mut self.gs, word)?;
            io.gif_addr = io.gif_addr.wrapping_add(16);
            io.gif_count -= 1;
        } else if !io.gif_end {
            io.gif_chain(&self.mem)?;
        }
        let done = io.gif_count == 0 && io.gif_end;
        if done {
            io.gif_ctrl &= !DMA_START;
            io.dma_stat |= D2_DONE;
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vu0_redecodes_overlapping_blocks_after_mpg_and_state_restore() {
        let mut setup = VifSetup::default();
        let mut vif = [0; 2];
        // Start at the last pair so the E-bit delay slot wraps to pair 0.
        let write = |setup: &mut VifSetup, vif: &mut [u32; 2], at, lo, hi| {
            for w in [0x4a01_0000u32 | at, lo, hi] {
                setup.command(vif, 0, w).unwrap();
            }
        };
        write(&mut setup, &mut vif, 510, 0x8000_033c, 0x0000_02ff);
        write(&mut setup, &mut vif, 511, 0x1001_0801, 0x4000_02ff);
        write(&mut setup, &mut vif, 0, 0x1001_0802, 0x0000_02ff);
        setup.data.resize(4096, 0);
        let before = bincode::serialize(&setup).unwrap();
        for pc in [510, 511] {
            setup.vu.vi[1] = 0;
            setup.run_vu0(Some(pc)).unwrap();
            assert_eq!(setup.vu.vi[1], 3);
        }
        assert_eq!(before, bincode::serialize(&setup).unwrap());
        write(&mut setup, &mut vif, 511, 0x1001_0804, 0x4000_02ff);
        for pc in [511, 510] {
            setup.vu.vi[1] = 0;
            setup.run_vu0(Some(pc)).unwrap();
            assert_eq!(setup.vu.vi[1], 6);
        }
        let mut restored: VifSetup = bincode::deserialize(&before).unwrap();
        assert!(restored.vu0_blocks.is_none());
        restored.run_vu0(Some(510)).unwrap();
        assert_eq!(restored.vu.vi[1], 3);
    }

    #[test]
    fn packed_vectors_extend_and_wrap_on_both_sides_of_the_worker_queue() {
        for (cmd, expected) in [
            (0x6502_03ff, [0xffff_80ff, 0x7f01, 0xffff_80ff, 0x7f01]),
            (0x6502_43ff, [0x80ff, 0x7f01, 0x80ff, 0x7f01]),
            (0x6e02_03ff, [u32::MAX, 0xffff_ff80, 1, 127]),
            (0x6e02_43ff, [255, 128, 1, 127]),
        ] {
            for threaded in [false, true] {
                let mut setup = VifSetup::default();
                if threaded {
                    setup.worker = Some(crate::vu1::Worker::start().unwrap());
                    setup.micro = 0x4000_02ff_8000_033cu64.to_le_bytes().repeat(2048);
                    setup.begin_batch();
                    setup.run_vu1(Some(0)).unwrap();
                }
                let mut vif = [0x103, 0];
                for word in [cmd, 0x7f01_80ff, 0x7f01_80ff] {
                    setup.command(&mut vif, 1, word).unwrap();
                }
                setup.end_batch().unwrap();
                let bytes = expected.map(u32::to_le_bytes);
                assert_eq!(&setup.data[16368..], bytes.as_flattened());
                assert_eq!(&setup.data[..32], &[0; 32]);
                assert_eq!(&setup.data[32..48], bytes.as_flattened());
                assert!(setup.payload.is_none());
            }
        }
    }

    #[test]
    fn aligned_unpack_matches_single_words_across_cycle_gaps_and_wrap() {
        for (id, threaded) in [(0, false), (1, false), (1, true)] {
            for (cmd, cycle) in [
                (0x6c03_03ff, 0x103),
                (0x650c_03ff, 0x203),
                (0x650c_43ff, 0x101),
                (0x6d06_03ff, 0x103),
                (0x6d06_43ff, 0x203),
                (0x6e0c_03ff, 0x203),
                (0x6e0c_43ff, 0x103),
            ] {
                let mut dma = VifDma {
                    ctrl: DMA_START | 1,
                    count: 3,
                    ..Default::default()
                };
                let mut mem = crate::memory::Memory::new(vec![0; 64], vec![]);
                let mut gs = crate::gs::Graphics::new();
                let mut vif = [cycle, 0];
                let mut fast = VifSetup::default();
                if threaded {
                    fast.worker = Some(crate::vu1::Worker::start().unwrap());
                    fast.micro = 0x4000_02ff_8000_033cu64.to_le_bytes().repeat(2048);
                    fast.begin_batch();
                    fast.run_vu1(Some(0)).unwrap();
                }
                let mut slow = VifSetup::default();
                for setup in [&mut fast, &mut slow] {
                    setup.command(&mut vif, id, cmd).unwrap();
                }
                for i in 0..3 {
                    let words = [i + 1u32, 0xff80_7f02, 0x80ff_8032, u32::MAX];
                    mem.write(i * 16, words.map(u32::to_le_bytes).as_flattened())
                        .unwrap();
                    dma.tick(&mut mem, &mut gs, id, &mut fast, &mut vif)
                        .unwrap();
                    for word in words {
                        slow.command(&mut vif, id, word).unwrap();
                    }
                    if !threaded || i == 2 {
                        fast.end_batch().unwrap();
                        assert_eq!(fast.data, slow.data);
                    }
                    assert_eq!(fast.vu.cycle, slow.vu.cycle);
                    assert_eq!(fast.payload.is_none(), i == 2);
                }
            }
        }
    }

    #[test]
    fn split_unpack_matches_words_across_wrap_and_cycle_gaps() {
        let mut mem = crate::memory::Memory::new(vec![0; 64], vec![]);
        let mut gs = crate::gs::Graphics::new();
        let words = [11u32, 12, 13, 14];
        mem.write(0, words.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        for id in 0..=1 {
            for cycle in [0, 0x101, 0x202, 0x103, 0x203] {
                for first in 1..=3 {
                    let mut vif = [cycle, 0];
                    let (mut fast, mut slow) = (VifSetup::default(), VifSetup::default());
                    for setup in [&mut fast, &mut slow] {
                        setup.command(&mut vif, id, 0x6c04_03ff).unwrap();
                        for n in 0..first {
                            setup.command(&mut vif, id, n).unwrap();
                        }
                    }
                    let mut dma = VifDma {
                        ctrl: DMA_START | 1,
                        count: 2,
                        ..Default::default()
                    };
                    mem.write(16, words.map(u32::to_le_bytes).as_flattened())
                        .unwrap();
                    for _ in 0..2 {
                        dma.tick(&mut mem, &mut gs, id, &mut fast, &mut vif)
                            .unwrap();
                        for word in words {
                            slow.command(&mut vif, id, word).unwrap();
                        }
                        assert_eq!(fast.data, slow.data);
                        assert_eq!(fast.vu.cycle, slow.vu.cycle);
                        assert_eq!(
                            fast.payload.as_ref().unwrap().offset,
                            slow.payload.as_ref().unwrap().offset
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn deferred_split_v4_32_matches_feed_through_gaps_and_wrap() {
        let mut mem = crate::memory::Memory::new(vec![0; 16], vec![]);
        let mut gs = crate::gs::Graphics::new();
        let mut fast = VifSetup {
            worker: Some(crate::vu1::Worker::start().unwrap()),
            micro: 0x4000_02ff_8000_033cu64.to_le_bytes().repeat(2048),
            ..Default::default()
        };
        for cycle in [0, 0x101, 0x103, 0x203, 0x305, 0x1ff] {
            for first in 1..=3 {
                let mut vif = [cycle, 0];
                let mut slow = VifSetup::default();
                let mut reference = VifDma::default();
                fast.data = vec![0x55; 16384];
                slow.data.clone_from(&fast.data);
                fast.begin_batch();
                fast.run_vu1(Some(0)).unwrap();
                // Start at the last vector. Later ticks also split away
                // from the memory boundary, with and without STCYCL gaps.
                for setup in [&mut fast, &mut slow] {
                    setup.command(&mut vif, 1, 0x6c09_43ff).unwrap();
                    for n in 0..first {
                        setup.command(&mut vif, 1, n).unwrap();
                    }
                }
                let mut dma = VifDma {
                    ctrl: DMA_START | 1,
                    count: 9,
                    ..Default::default()
                };
                for i in 0..9 {
                    let words: [u32; 4] = std::array::from_fn(|lane| {
                        let n = first + 4 * i + lane as u32;
                        if n < 36 { 0x8000_0000 | n } else { 0 }
                    });
                    mem.write(0, words.map(u32::to_le_bytes).as_flattened())
                        .unwrap();
                    dma.addr = 0;
                    assert_eq!(
                        dma.tick(&mut mem, &mut gs, 1, &mut fast, &mut vif).unwrap(),
                        i == 8
                    );
                    for word in words {
                        reference.feed(&mut slow, &mut vif, 1, word).unwrap();
                    }
                    let progress = |s: &VifSetup| s.payload.as_ref().map(|p| (p.offset, p.words));
                    assert_eq!(progress(&fast), progress(&slow));
                    assert_eq!(fast.vu.cycle, slow.vu.cycle);
                }
                fast.end_batch().unwrap();
                assert!(fast.payload.is_none());
                assert!(fast.data == slow.data, "cycle {cycle:#x}, first {first}");
            }
        }
    }

    #[test]
    fn chain_tag_supplies_vif_commands_and_payload_spans_quadwords() {
        let mut io = Io::new();
        let mut gs = crate::gs::Graphics::new();
        let mut mem = crate::memory::Memory::new(vec![0; 64], vec![]);
        let words: [u32; 12] = [
            0x70000002, 0, 0x10000000, 0x01000404, // END, FLUSHE, STCYCL
            0x6c010001, 1, 2, 3, // V4-32 at vector 1
            4, 0x4a010002, 0x50000011, 0x14000000, // MPG at instruction 2
        ];
        mem.write(0, words.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        io.write(0x10008030, 0).unwrap();
        io.write(0x10008000, 0x145).unwrap();
        for i in 0..3 {
            assert_eq!(
                io.vif0
                    .tick(&mut mem, &mut gs, 0, &mut io.setup[0], &mut io.vif[0])
                    .unwrap(),
                i == 2
            );
        }
        assert_eq!(io.read(0x10008000).unwrap() & DMA_START, 0);
        assert_eq!(io.read(0x10003840).unwrap(), 0x404);
        assert_eq!(&io.setup[0].data[16..32], &mem.ram[20..36]);
        assert_eq!(&io.setup[0].micro[16..24], &mem.ram[40..48]);
        assert!(io.vif_fifo(0x10004000, 0x14000000).is_err());
        io.write(0x10003810, 1).unwrap();
        assert_eq!(&io.setup[0].micro[16..24], &mem.ram[40..48]);
    }
}
