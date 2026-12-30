//! Direct EE memory windows used before a kernel configures the TLB.

const ROM: u32 = 0x1fc0_0000;
const SCRATCH: u32 = 0x7000_0000;

pub(super) fn kernel_alias(addr: u32) -> u32 {
    match addr {
        0x8000_0000..=0xbfff_ffff => addr & 0x1fff_ffff,
        _ => addr,
    }
}
pub(super) fn physical(addr: u32) -> u32 {
    match addr {
        0x2000_0000..=0x21ff_ffff | 0x3010_0000..=0x31ff_ffff => addr & 0x01ff_ffff,
        _ => kernel_alias(addr),
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Memory {
    #[serde(with = "crate::state::bytes")]
    pub iop_ram: Vec<u8>,
    #[serde(with = "crate::state::bytes")]
    pub ram: Vec<u8>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(skip)]
    pub code: crate::jit::CodePages,
    #[serde(skip)]
    pub rom: Vec<u8>,
    #[serde(with = "crate::state::bytes")]
    pub scratch: Vec<u8>,
}

impl Memory {
    pub fn new(ram: Vec<u8>, rom: Vec<u8>) -> Self {
        Self {
            iop_ram: vec![0; 0x200000],
            ram,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            code: Default::default(),
            rom,
            scratch: vec![0; 0x4000],
        }
    }

    pub fn read<const N: usize>(&self, addr: u32) -> Result<[u8; N], String> {
        let (bank, base) = match addr {
            0x1c000000..=0x1c1fffff => (&self.iop_ram, 0x1c000000),
            0..=0x01ff_ffff => (&self.ram, 0),
            0x7000_0000..=0x7000_3fff => (&self.scratch, SCRATCH),
            0x1fc0_0000..=0x1fff_ffff => (&self.rom, ROM),
            _ => return Err(format!("read outside RAM/ROM at {addr:#010x} ({N} bytes)")),
        };
        let start = (addr - base) as usize;
        let bytes = bank
            .get(start..start + N)
            .ok_or_else(|| format!("unmapped read at {addr:#010x} ({N} bytes)"))?;
        Ok(bytes.try_into().unwrap())
    }

    // CPU stores, SIF/DMA writes and external edits must all invalidate
    // native instructions by physical page, regardless of the virtual alias.
    #[inline(always)]
    pub fn note_write(&mut self, _start: usize, _len: usize) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.code.write(_start, _len);
    }

    pub fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<(), String> {
        if (addr as usize) < crate::RAM_BYTES {
            self.note_write(addr as usize, bytes.len());
        }
        let (bank, base) = match addr {
            0x1c000000..=0x1c1fffff => (&mut self.iop_ram, 0x1c000000),
            0..=0x01ff_ffff => (&mut self.ram, 0),
            0x7000_0000..=0x7000_3fff => (&mut self.scratch, SCRATCH),
            0x1fc0_0000..=0x1fff_ffff => {
                return Err(format!("write to read-only ROM at {addr:#010x}"));
            }
            _ => {
                return Err(format!(
                    "write outside RAM at {addr:#010x} ({} bytes)",
                    bytes.len()
                ));
            }
        };
        let start = (addr - base) as usize;
        bank.get_mut(start..start + bytes.len())
            .ok_or_else(|| format!("write across memory boundary at {addr:#010x}"))?
            .copy_from_slice(bytes);
        Ok(())
    }
}
