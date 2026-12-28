//! Direct loading for bare-metal, little-endian MIPS ELF32 executables.
use super::RAM_BYTES;

pub(super) fn load(file: &[u8]) -> Result<(u32, Vec<u8>), String> {
    if file.len() < 52 || &file[..7] != b"\x7fELF\x01\x01\x01" {
        return Err("expected little-endian ELF32".into());
    }
    let half = |i: usize| u16::from_le_bytes(file[i..i + 2].try_into().unwrap()) as usize;
    let word = |i: usize| u32::from_le_bytes(file[i..i + 4].try_into().unwrap()) as usize;
    if half(16) != 2 || half(18) != 8 || word(20) != 1 || half(40) != 52 || half(42) != 32 {
        return Err("expected MIPS executable with ELF32 program headers".into());
    }
    let entry = word(24);
    if entry & 3 != 0 || entry > RAM_BYTES - 4 {
        return Err("invalid EE entry address".into());
    }
    let table = word(28);
    let count = half(44);
    let end = table
        .checked_add(count * 32)
        .filter(|&n| n <= file.len())
        .ok_or("truncated program headers")?;
    let mut ram = vec![0; RAM_BYTES];
    let mut has_entry = false;
    for p in (table..end).step_by(32) {
        const PT_LOAD: usize = 1;
        if word(p) != PT_LOAD {
            continue;
        }
        let (offset, addr, size, mem) = (word(p + 4), word(p + 8), word(p + 16), word(p + 20));
        if size > mem
            || offset > file.len()
            || size > file.len() - offset
            || addr > ram.len()
            || mem > ram.len() - addr
        {
            return Err("invalid ELF segment or address outside EE RAM".into());
        }
        if entry < addr + mem && entry + 4 > addr {
            if has_entry || word(p + 24) & 1 == 0 || entry < addr || entry + 4 > addr + size {
                return Err("invalid or overlapping entry segment".into());
            }
            has_entry = true;
        }
        ram[addr..addr + size].copy_from_slice(&file[offset..offset + size]);
        ram[addr + size..addr + mem].fill(0);
    }
    if !has_entry {
        return Err("entry outside executable segments".into());
    }
    Ok((entry as u32, ram))
}
