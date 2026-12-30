//! File-level MCSERV for the optional OpenPS2BIOS extension. No guest
//! pathname reaches the host filesystem. Slot 1 is a private virtual volume.
use crate::memory::Memory;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const CLUSTERS: usize = 8192;
const MAX_FILES: usize = 1024;
const INVALID: i32 = -5;
const MISSING: i32 = -4;
const FULL: i32 = -3;
type Result<T> = std::result::Result<T, i32>;

#[derive(Serialize, Deserialize, Default)]
pub(super) struct Volume {
    entries: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    #[serde(skip)]
    pub dirty: bool,
}
fn cost(n: usize) -> usize {
    1 + n.div_ceil(1024)
}
fn valid(path: &[u8]) -> bool {
    path.len() <= 1023
        && path
            .split(|&x| x == b'/')
            .all(|p| (1..=32).contains(&p.len()) && p != b"." && p != b".." && !p.contains(&0))
}
fn parent(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|&x| x == b'/')
        .map_or(&[], |i| &path[..i])
}
fn cstr(bytes: &[u8]) -> &[u8] {
    bytes.split(|&b| b == 0).next().unwrap()
}
fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').next().unwrap()
}
fn resolve(volume: &Volume, cwd: &[u8], input: &[u8]) -> Result<Vec<u8>> {
    let mut path = if input.starts_with(b"/") {
        Vec::new()
    } else {
        cwd.to_vec()
    };
    for part in input.split(|&b| b == b'/') {
        // Never collapse a missing component or a file followed by /..
        // into a different, existing save path.
        if !volume.is_dir(&path) {
            return Err(MISSING);
        }
        match part {
            b"" | b"." => continue,
            b".." => {
                if path.is_empty() {
                    return Err(INVALID);
                }
                path.truncate(parent(&path).len());
            }
            name => {
                if !path.is_empty() {
                    path.push(b'/');
                }
                path.extend_from_slice(name);
            }
        }
    }
    if !path.is_empty() && !valid(&path) {
        return Err(INVALID);
    }
    Ok(path)
}

// Match bytes, including non-UTF8 card names. Keep the last star as the
// only backtracking point so a guest pattern cannot cause recursion.
fn matches_name(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                p += 1;
                star = Some((p, n));
            }
            Some(&b) if b == b'?' || b == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((resume, used)) = star else {
                    return false;
                };
                p = resume;
                n = used + 1;
                star = Some((p, n));
            }
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

impl Volume {
    fn used(&self) -> usize {
        self.entries
            .values()
            .map(|e| e.as_ref().map_or(1, |v| cost(v.len())))
            .sum()
    }
    pub fn valid(&self) -> bool {
        self.entries.len() <= MAX_FILES
            && self.used() <= CLUSTERS
            && self
                .entries
                .keys()
                .all(|p| valid(p) && self.is_dir(parent(p)))
    }
    fn is_dir(&self, p: &[u8]) -> bool {
        p.is_empty() || matches!(self.entries.get(p), Some(None))
    }
}

#[derive(Serialize, Deserialize)]
struct Handle {
    path: Vec<u8>,
    pos: usize,
    flags: u32,
}
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Card {
    #[serde(skip)]
    pub volume: Volume,
    #[serde(skip)]
    pub cwd: Vec<u8>,
    handles: [Option<Handle>; 8],
    cursor: usize,
    pub addr: u32,
    pub len: u32,
    pub result: u32,
}

fn ee_range(addr: u32, n: usize) -> Result<std::ops::Range<usize>> {
    let start = crate::memory::physical(addr) as usize;
    if addr == 0 || start + n > crate::RAM_BYTES {
        return Err(INVALID);
    }
    Ok(start..start + n)
}
pub(super) type WriteTargets = [Option<[u8; 32]>; 8];

impl Card {
    pub fn write_targets(&self) -> WriteTargets {
        self.handles.each_ref().map(|slot| {
            let h = slot.as_ref().filter(|h| h.flags & 2 != 0)?;
            let file = self.volume.entries.get(&h.path)?.as_ref()?;
            Some(Sha256::digest(file).into())
        })
    }

    // A snapshot rewinds the IOP but keeps the current memory card. Never
    // continue a partial save into a changed file. Keep its fd until close.
    pub fn check_write_targets(&mut self, saved: WriteTargets) {
        let current = self.write_targets();
        for (i, slot) in self.handles.iter_mut().enumerate() {
            if let Some(h) = slot
                && h.flags & 2 != 0
                && (saved[i].is_none() || current[i] != saved[i])
            {
                h.flags &= !2;
            }
        }
    }

    pub fn valid(&self) -> bool {
        (self.cwd.is_empty() || valid(&self.cwd))
            && self.cursor <= MAX_FILES
            && self
                .handles
                .iter()
                .flatten()
                .all(|h| valid(&h.path) && h.pos <= CLUSTERS * 1024)
    }

    pub fn command(&mut self, mem: &mut Memory, fno: u32) {
        self.result = self.dispatch(mem, fno, self.addr, self.len);
    }

    // OpenPS2BIOS dispatches dynamically registered servers before its
    // built-in mailbox. Route game-loaded MCSERV through the same volume.
    // Validate SifRpcServerData against the callback and all three arguments.
    pub fn module_call(
        &mut self,
        mem: &mut Memory,
        server: u32,
        callback: u32,
        args: [u32; 3],
    ) -> bool {
        let offset = crate::memory::kernel_alias(server) as usize;
        let Some(desc) = mem.iop_ram.get(offset..offset + 48) else {
            return false;
        };
        let word = |i: usize| u32::from_le_bytes(desc[i * 4..i * 4 + 4].try_into().unwrap());
        let [fno, buf, len] = args;
        let addr = crate::memory::kernel_alias(buf);
        let size = word(11);
        if word(0) != 0x8000_0400
            || word(1) != callback
            || word(2) != buf
            || word(3) != len
            || word(9) != fno
            || len > 1056
            || size > 16
            || addr == 0
            || addr & 3 != 0
            || addr as usize + len.max(16) as usize > mem.iop_ram.len()
        {
            return false;
        }
        let result = self.dispatch(mem, fno, addr, len);
        // The loaded IRX must report its own module versions and perform
        // its initialization. Reset our handles but leave its input intact.
        if matches!(fno, 0xfe | 0x70) {
            return false;
        }
        let out = &mut mem.iop_ram[addr as usize..][..16];
        out.fill(0);
        out[..4].copy_from_slice(&result.to_le_bytes());
        true
    }

    fn dispatch(&mut self, mem: &mut Memory, fno: u32, addr: u32, len: u32) -> u32 {
        // RPCs can write several non-contiguous EE buffers via raw slices.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        mem.code.invalidate_all();
        let start = addr as usize;
        let args = mem.iop_ram.get(start..start + len.min(1056) as usize);
        args.ok_or(INVALID)
            .and_then(|args| self.call(&mut mem.ram, fno, args))
            .unwrap_or_else(|e| e) as u32
    }
    fn call(&mut self, ram: &mut [u8], fno: u32, p: &[u8]) -> Result<i32> {
        let word = |i: usize| -> Result<u32> {
            Ok(u32::from_le_bytes(
                p.get(4 * i..4 * i + 4).ok_or(INVALID)?.try_into().unwrap(),
            ))
        };
        match fno {
            0xfe | 0x70 => {
                self.handles = Default::default();
                self.cwd.clear();
                self.cursor = 0;
                Ok(0)
            }
            0x01 | 0x78 => {
                let present = word(1)? == 0 && word(2)? == 0;
                let info = &mut ram[ee_range(word(7)?, if fno == 1 { 192 } else { 64 })?];
                info.fill(0);
                if !present {
                    return Err(-12);
                }
                info[0] = 2;
                info[4..8].copy_from_slice(&((CLUSTERS - self.volume.used()) as u32).to_le_bytes());
                if fno == 1 {
                    info[144] = 1;
                }
                Ok(0)
            }
            2 | 0x71 | 12 | 0x7b | 13 | 0x76 | 14 | 0x7c | 15 | 0x79 | 0x12 => {
                if word(0)? != 0 || word(1)? != 0 {
                    return Err(-12);
                }
                let flags = word(2)?;
                let raw = cstr(p.get(20..).ok_or(INVALID)?);
                if !matches!(fno, 12 | 0x7b | 0x12) && matches!(basename(raw), b"" | b"." | b"..") {
                    return Err(INVALID);
                }
                let resolved = resolve(&self.volume, &self.cwd, raw)?;
                let path = resolved.as_slice();
                match fno {
                    12 | 0x7b => {
                        if !self.volume.is_dir(path) {
                            return Err(MISSING);
                        }
                        if path.len() > 1022 {
                            return Err(INVALID);
                        }
                        let addr = word(4)?;
                        if addr != 0 {
                            let dst = &mut ram[ee_range(addr, path.len() + 2)?];
                            dst[0] = b'/';
                            dst[1..=path.len()].copy_from_slice(path);
                            dst[path.len() + 1] = 0;
                        }
                        self.cwd = resolved;
                        self.cursor = 0;
                        Ok(0)
                    }
                    0x12 => {
                        if !self.volume.is_dir(path) {
                            return Err(MISSING);
                        }
                        // Each 1 KiB directory cluster holds two 512-byte records.
                        let count = self
                            .volume
                            .entries
                            .keys()
                            .filter(|k| parent(k) == path)
                            .count();
                        Ok((count & 1) as i32)
                    }
                    _ if path.is_empty() => Err(INVALID),
                    14 | 0x7c => {
                        let info = &ram[ee_range(word(4)?, 64)?];
                        self.set_info(path, flags, info)
                    }
                    2 | 0x71 => self.open(path, flags),
                    13 | 0x76 => {
                        if flags == 0 {
                            self.cursor = 0;
                        }
                        let dir = parent(path);
                        let pattern = basename(path);
                        if !self.volume.is_dir(dir) {
                            return Err(MISSING);
                        }
                        let max = word(3)? as usize;
                        let mut n = 0;
                        for (key, entry) in self
                            .volume
                            .entries
                            .iter()
                            .filter(|(k, _)| parent(k) == dir && matches_name(pattern, basename(k)))
                            .skip(self.cursor)
                            .take(max)
                        {
                            let name = basename(key);
                            let addr = word(4)?.checked_add(n * 64).ok_or(INVALID)?;
                            let dst = &mut ram[ee_range(addr, 64)?];
                            dst.fill(0);
                            let size = entry.as_ref().map_or(0, Vec::len) as u32;
                            dst[16..20].copy_from_slice(&size.to_le_bytes());
                            let mode: u16 = if entry.is_none() { 0x8427 } else { 0x8497 };
                            dst[20..22].copy_from_slice(&mode.to_le_bytes());
                            dst[32..32 + name.len()].copy_from_slice(name);
                            n += 1;
                        }
                        self.cursor += n as usize;
                        Ok(n as i32)
                    }
                    _ => {
                        if self.cwd == path || self.handles.iter().flatten().any(|h| h.path == path)
                        {
                            return Err(INVALID);
                        }
                        if self.volume.entries.keys().any(|k| parent(k) == path) {
                            return Err(-6);
                        }
                        self.volume.entries.remove(path).ok_or(MISSING)?;
                        self.volume.dirty = true;
                        Ok(0)
                    }
                }
            }
            _ => {
                let slot = self.handles.get_mut(word(0)? as usize).ok_or(INVALID)?;
                // A restored handle may point to a file deleted since the save.
                // Always allow the guest to release that descriptor.
                if matches!(fno, 3 | 0x72) {
                    slot.take().ok_or(INVALID)?;
                    return Ok(0);
                }
                let h = slot.as_mut().ok_or(INVALID)?;
                let used = self.volume.used();
                let file = self
                    .volume
                    .entries
                    .get_mut(&h.path)
                    .and_then(Option::as_mut)
                    .ok_or(MISSING)?;
                match fno {
                    10 | 0x7a => Ok(0),
                    4 | 0x75 => {
                        let base = match word(5)? {
                            0 => 0,
                            1 => h.pos,
                            2 => file.len(),
                            _ => return Err(INVALID),
                        };
                        let pos = base as i64 + word(4)? as i32 as i64;
                        if !(0..=CLUSTERS as i64 * 1024).contains(&pos) {
                            return Err(INVALID);
                        }
                        h.pos = pos as usize;
                        Ok(pos as i32)
                    }
                    5 | 0x73 if h.flags & 1 != 0 => {
                        let n = (word(3)? as usize).min(file.len().saturating_sub(h.pos));
                        ram[ee_range(word(7)?, if fno == 5 { 192 } else { 64 })?].fill(0);
                        if n > 0 {
                            ram[ee_range(word(6)?, n)?].copy_from_slice(&file[h.pos..h.pos + n]);
                            h.pos += n;
                        }
                        Ok(n as i32)
                    }
                    6 | 0x74 if h.flags & 2 != 0 => {
                        let prefix = word(5)? as usize;
                        let n = word(3)? as usize;
                        if prefix > 16 || n > CLUSTERS * 1024 {
                            return Err(INVALID);
                        }
                        let head = p.get(32..32 + prefix).ok_or(INVALID)?;
                        let body = if n > 0 {
                            &ram[ee_range(word(6)?, n)?]
                        } else {
                            &[]
                        };
                        let pos = if h.flags & 0x100 != 0 {
                            file.len()
                        } else {
                            h.pos
                        };
                        let end = pos.checked_add(n + prefix).ok_or(FULL)?;
                        if end > CLUSTERS * 1024 || used - cost(file.len()) + cost(end) > CLUSTERS {
                            return Err(FULL);
                        }
                        if end > file.len() {
                            file.resize(end, 0);
                        }
                        file[pos..pos + prefix].copy_from_slice(head);
                        file[pos + prefix..end].copy_from_slice(body);
                        h.pos = end;
                        self.volume.dirty = true;
                        Ok((n + prefix) as i32)
                    }
                    _ => Err(INVALID),
                }
            }
        }
    }
    // SetFileInfo flag 0x10 renames within one directory. Validate all
    // descendant paths before moving any entries, including open files.
    fn set_info(&mut self, path: &[u8], flags: u32, info: &[u8]) -> Result<i32> {
        if flags != 0x10 {
            return Err(INVALID);
        }
        if !self.volume.entries.contains_key(path) {
            return Err(MISSING);
        }
        let name = cstr(&info[32..64]);
        if !valid(name) || name.contains(&b'/') {
            return Err(INVALID);
        }
        let new = resolve(&self.volume, parent(path), name)?;
        if self.volume.entries.contains_key(&new) {
            return Err(INVALID);
        }
        let inside =
            |p: &[u8]| p == path || p.strip_prefix(path).is_some_and(|v| v.starts_with(b"/"));
        if inside(&self.cwd) || self.handles.iter().flatten().any(|h| inside(&h.path)) {
            return Err(INVALID);
        }
        let mut moves = Vec::new();
        for key in self.volume.entries.keys().filter(|k| inside(k)) {
            let dst = [new.as_slice(), &key[path.len()..]].concat();
            if !valid(&dst) {
                return Err(INVALID);
            }
            moves.push((key.clone(), dst));
        }
        for (src, dst) in moves {
            let entry = self.volume.entries.remove(&src).unwrap();
            self.volume.entries.insert(dst, entry);
        }
        self.volume.dirty = true;
        Ok(0)
    }

    fn open(&mut self, path: &[u8], flags: u32) -> Result<i32> {
        let mkdir = flags & 0x40 != 0;
        let fd = self.handles.iter().position(Option::is_none).ok_or(-7)?;
        if !self.volume.entries.contains_key(path) {
            if flags & 0x240 == 0 || !self.volume.is_dir(parent(path)) {
                return Err(MISSING);
            }
            if self.volume.used() >= CLUSTERS || self.volume.entries.len() >= MAX_FILES {
                return Err(FULL);
            }
            self.volume
                .entries
                .insert(path.to_vec(), (!mkdir).then(Vec::new));
            self.volume.dirty = true;
            if mkdir {
                return Ok(0);
            }
        } else if mkdir || flags & 0xa00 == 0xa00 {
            return Err(INVALID);
        }
        let file = self
            .volume
            .entries
            .get_mut(path)
            .and_then(Option::as_mut)
            .ok_or(INVALID)?;
        // MCMAN recreates an existing file on writable CreateFile (0x200).
        if flags & 2 != 0 && flags & 0x600 != 0 {
            file.clear();
            self.volume.dirty = true;
        }
        self.handles[fd] = Some(Handle {
            path: path.to_vec(),
            pos: 0,
            flags,
        });
        Ok(fd as i32)
    }
}
