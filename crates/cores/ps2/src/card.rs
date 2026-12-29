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
        self.cursor <= MAX_FILES
            && self
                .handles
                .iter()
                .flatten()
                .all(|h| valid(&h.path) && h.pos <= CLUSTERS * 1024)
    }

    pub fn command(&mut self, mem: &mut Memory, fno: u32) {
        let start = self.addr as usize;
        let args = mem.iop_ram.get(start..start + self.len.min(1056) as usize);
        self.result = args
            .ok_or(INVALID)
            .and_then(|args| self.call(&mut mem.ram, fno, args))
            .unwrap_or_else(|e| e) as u32;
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
            2 | 0x71 | 13 | 0x76 | 15 | 0x79 => {
                if word(0)? != 0 || word(1)? != 0 {
                    return Err(-12);
                }
                let flags = word(2)?;
                let mut path = p
                    .get(20..)
                    .ok_or(INVALID)?
                    .split(|&x| x == 0)
                    .next()
                    .unwrap();
                if let Some(rest) = path.strip_prefix(b"/") {
                    path = rest;
                }
                if !valid(path) {
                    return Err(INVALID);
                }
                match fno {
                    2 | 0x71 => self.open(path, flags),
                    13 | 0x76 => {
                        if flags == 0 {
                            self.cursor = 0;
                        }
                        let dir = parent(path);
                        let pattern = path.rsplit(|&x| x == b'/').next().unwrap();
                        if !self.volume.is_dir(dir) {
                            return Err(MISSING);
                        }
                        let max = word(3)? as usize;
                        let mut n = 0;
                        for (key, entry) in self
                            .volume
                            .entries
                            .iter()
                            .filter(|(k, _)| {
                                parent(k) == dir && (pattern == b"*" || k.as_slice() == path)
                            })
                            .skip(self.cursor)
                            .take(max)
                        {
                            let name = key.rsplit(|&x| x == b'/').next().unwrap();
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
                        if self.handles.iter().flatten().any(|h| h.path == path) {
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
        if flags & 0x402 == 0x402 {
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
