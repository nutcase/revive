//! Per-ROM state slots. The ROM identity is fixed when the game is opened.
use crate::paths::{readable_state_path, rom_stem};
use crate::system::{FrameView, PixelFormat, Result, SystemKind};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const MAGIC: &[u8; 8] = b"RVSTATE1";
const HEADER: usize = 8 + 32 + 32 + 4 + 4;
const LIMIT: u64 = 128 * 1024 * 1024;

pub(crate) struct Slots {
    system: SystemKind,
    rom: PathBuf,
    digest: [u8; 32],
    pub dir: PathBuf,
    // Only NES and PS1 have host video that the core cannot reconstruct.
    restored: Option<Picture>,
}

struct Picture {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Slots {
    pub fn new(system: SystemKind, path: &Path, rom: &[u8]) -> Self {
        Self::with_digest(system, path, Sha256::digest(rom).into())
    }

    pub fn with_digest(system: SystemKind, path: &Path, digest: [u8; 32]) -> Self {
        let dir = Path::new("states")
            .join(system.storage_dir())
            .join(rom_stem(path))
            .join(format!(
                "{:x}",
                sha2::digest::Output::<Sha256>::from(digest)
            ));
        Self {
            system,
            rom: path.into(),
            digest,
            dir,
            restored: None,
        }
    }

    fn path(&self, slot: u8) -> PathBuf {
        self.dir
            .join(format!("slot{slot}.{}", self.system.state_extension()))
    }

    fn identity(&self) -> String {
        format!(
            "{}/{}",
            self.system.storage_dir(),
            self.dir.file_name().unwrap().to_string_lossy()
        )
    }

    pub fn save(&self, slot: u8, raw: &[u8], frame: Option<FrameView<'_>>) -> Result<()> {
        self.save_at(&self.path(slot), raw, frame)
    }

    pub fn save_recovery(&self, raw: &[u8]) -> Result<PathBuf> {
        let path = self.recovery_path();
        self.save_at(&path, raw, None)?;
        Ok(path)
    }

    fn recovery_path(&self) -> PathBuf {
        self.dir
            .join(format!("recovery.{}", self.system.state_extension()))
    }

    fn save_at(&self, path: &Path, raw: &[u8], frame: Option<FrameView<'_>>) -> Result<()> {
        let (w, h, pixels) = frame.map_or((0, 0, &[][..]), |f| (f.width, f.height, f.data));
        if self.pixel_len(w, h)? != pixels.len()
            || raw.is_empty()
            || HEADER + raw.len() + pixels.len() > LIMIT as usize
        {
            return Err("Invalid state size".into());
        }
        let mut bytes = Vec::with_capacity(HEADER + raw.len() + pixels.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.digest);
        bytes.resize(72, 0);
        bytes.extend_from_slice(&(w as u32).to_le_bytes());
        bytes.extend_from_slice(&(h as u32).to_le_bytes());
        bytes.extend_from_slice(raw);
        bytes.extend_from_slice(pixels);
        let sum = self.checksum(&bytes[72..]);
        bytes[40..72].copy_from_slice(&sum);
        atomic_write(path, &bytes)
    }

    fn checksum(&self, payload: &[u8]) -> [u8; 32] {
        Sha256::new()
            .chain_update(self.system.storage_dir())
            .chain_update(self.digest)
            .chain_update(payload)
            .finalize()
            .into()
    }

    fn pixel_len(&self, w: usize, h: usize) -> Result<usize> {
        match self.system {
            SystemKind::Nes if (w, h) == (256, 240) => Ok(w * h * 3),
            SystemKind::PlayStation if (1..=1024).contains(&w) && (1..=512).contains(&h) => {
                Ok(w * h * 4)
            }
            SystemKind::Nes | SystemKind::PlayStation => {
                Err("Invalid state frame dimensions".into())
            }
            _ if (w, h) == (0, 0) => Ok(0),
            _ => Err("Unexpected state frame".into()),
        }
    }

    pub fn load(&mut self, slot: u8, apply: impl FnOnce(&[u8]) -> Result<()>) -> Result<()> {
        let path = self.path(slot);
        let (file, legacy) = match fs::File::open(&path) {
            Ok(f) => (f, None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if self.system == SystemKind::PlayStation2 {
                    return Err(format!("no saved state file found for slot {slot}"));
                }
                let old = readable_state_path(
                    self.system,
                    &self.rom,
                    slot,
                    self.system.state_extension(),
                )?;
                (fs::File::open(&old).map_err(|e| e.to_string())?, Some(old))
            }
            Err(e) => return Err(e.to_string()),
        };
        self.read_state(file, legacy, apply)
    }

    pub fn load_recovery(&mut self, apply: impl FnOnce(&[u8]) -> Result<()>) -> Result<()> {
        let file = fs::File::open(self.recovery_path()).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                "no saved state file found for recovery".to_owned()
            } else {
                e.to_string()
            }
        })?;
        self.read_state(file, None, apply)
    }

    fn read_state(
        &mut self,
        file: fs::File,
        legacy: Option<PathBuf>,
        apply: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut data = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut data)
            .map_err(|e| e.to_string())?;
        if data.is_empty() || data.len() > LIMIT as usize {
            return Err("Invalid state size".into());
        }
        if let Some(old) = legacy.filter(|_| !data.starts_with(MAGIC)) {
            // These older formats lack ROM identifiers. Other cores verify
            // embedded cartridges or checksums before applying a snapshot.
            let raw_pce = self.system == SystemKind::Pce
                && !self
                    .rom
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("pce"));
            if raw_pce || matches!(self.system, SystemKind::Nes | SystemKind::PlayStation) {
                let id = self.identity();
                let owner = claim(&old, &id, &[])?;
                if owner == Claim::Other {
                    return Err("Legacy slot belongs to another game".into());
                }
                if let Err(e) = apply(&data) {
                    // A rejected legacy import must not lock out its real owner.
                    if owner == Claim::New {
                        fs::remove_file(owner_path(&old)).map_err(|err| format!("{e} ({err})"))?;
                    }
                    return Err(e);
                }
            } else {
                apply(&data)?;
            }
            self.restored = None;
            return Ok(());
        }
        if data.len() <= HEADER
            || !data.starts_with(MAGIC)
            || data[8..40] != self.digest
            || data[40..72] != self.checksum(&data[72..])
        {
            return Err("Wrong ROM or damaged state".into());
        }
        let width = u32::from_le_bytes(data[72..76].try_into().unwrap()) as usize;
        let height = u32::from_le_bytes(data[76..80].try_into().unwrap()) as usize;
        let size = self.pixel_len(width, height)?;
        if size >= data.len() - HEADER {
            return Err("Truncated state".into());
        }
        let (raw, pixels) = data[HEADER..].split_at(data.len() - HEADER - size);
        apply(raw)?;
        self.restored = (!pixels.is_empty()).then(|| Picture {
            width,
            height,
            pixels: pixels.to_vec(),
        });
        Ok(())
    }

    pub fn restored_frame(&self) -> Option<FrameView<'_>> {
        self.restored.as_ref().map(|f| FrameView {
            width: f.width,
            height: f.height,
            format: if self.system == SystemKind::Nes {
                PixelFormat::Rgb24
            } else {
                PixelFormat::Rgba8888
            },
            data: &f.pixels,
        })
    }

    pub fn frame_advanced(&mut self) {
        self.restored = None;
    }

    // Keep existing battery files next to ROMs. An identically named
    // cartridge (even a different system sharing .sav) gets a private path.
    pub fn read_battery(&self, ext: &str, sizes: &[usize]) -> Result<Option<Vec<u8>>> {
        let path = self.battery_path(ext, false, sizes)?;
        match fs::read(&path) {
            Ok(data) if sizes.contains(&data.len()) => Ok(Some(data)),
            Ok(_) => Err(format!("Unexpected save size for {}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
        }
    }

    pub fn write_battery(&self, ext: &str, data: Option<&[u8]>) -> Result<()> {
        if let Some(bytes) = data {
            atomic_write(&self.battery_path(ext, true, &[bytes.len()])?, bytes)?;
        }
        Ok(())
    }

    pub fn battery_path(&self, ext: &str, writing: bool, sizes: &[usize]) -> Result<PathBuf> {
        let path = self.rom.with_extension(ext);
        if !writing
            && !path.try_exists().map_err(|e| e.to_string())?
            && !owner_path(&path).try_exists().map_err(|e| e.to_string())?
        {
            return Ok(path);
        }
        if claim(&path, &self.identity(), sizes)? != Claim::Other {
            Ok(path)
        } else {
            let private = self.dir.join(format!("cartridge.{ext}"));
            if writing {
                fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
            }
            if !writing {
                check_save_size(&private, sizes)?;
            }
            Ok(private)
        }
    }

    pub fn old_card(&self, size: usize) -> Result<Option<PathBuf>> {
        let old = self.dir.parent().unwrap().join("memory-card.mcd");
        Ok(
            if old.try_exists().map_err(|e| e.to_string())?
                && claim(&old, &self.identity(), &[size])? != Claim::Other
            {
                Some(old)
            } else {
                None
            },
        )
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let dir = parent(path);
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut tmp = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    tmp.write_all(data)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    tmp.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}

fn owner_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".owner");
    PathBuf::from(name)
}

#[derive(PartialEq)]
enum Claim {
    New,
    Existing,
    Other,
}

fn check_save_size(path: &Path, sizes: &[usize]) -> Result<()> {
    match fs::metadata(path) {
        Ok(meta) if sizes.iter().any(|&size| size as u64 == meta.len()) => Ok(()),
        Ok(meta) => Err(format!(
            "Unexpected save size for {} ({} bytes, expected one of {sizes:?})",
            path.display(),
            meta.len()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot inspect {}: {e}", path.display())),
    }
}

fn claim(path: &Path, id: &str, sizes: &[usize]) -> Result<Claim> {
    let owner = owner_path(path);
    let read = || {
        fs::read_to_string(&owner).map(|current| {
            if current == id {
                Claim::Existing
            } else {
                Claim::Other
            }
        })
    };
    match read() {
        Ok(same) => return Ok(same),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    // An unmarked save may belong to another system sharing the extension.
    // Check before creating the marker, even if the core accepts partial data.
    if !sizes.is_empty() {
        check_save_size(path, sizes)?;
    }
    let mut marker = NamedTempFile::new_in(parent(path)).map_err(|e| e.to_string())?;
    marker
        .write_all(id.as_bytes())
        .and_then(|_| marker.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    match marker.persist_noclobber(&owner) {
        Ok(_) => Ok(Claim::New),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
            read().map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ALL_SYSTEMS;

    #[test]
    fn same_stem_slots_reject_foreign_and_corrupt_snapshots_before_loading() {
        let root = tempfile::tempdir().unwrap();
        for system in ALL_SYSTEMS {
            if system == SystemKind::Nintendo64 || !system.supports_save_state() {
                continue;
            } // separate native format
            let make = |bytes: &[u8]| {
                let mut slots = Slots::new(system, Path::new("game.rom"), bytes);
                slots.dir = root.path().join(&slots.dir);
                slots
            };
            let mut a = make(b"first");
            let mut b = make(b"second");
            assert_ne!(a.dir, b.dir);
            let pixels = vec![0x55; 256 * 240 * 3];
            let frame = match system {
                SystemKind::Nes => Some(FrameView {
                    width: 256,
                    height: 240,
                    format: PixelFormat::Rgb24,
                    data: &pixels,
                }),
                SystemKind::PlayStation => Some(FrameView {
                    width: 2,
                    height: 3,
                    format: PixelFormat::Rgba8888,
                    data: &pixels[..24],
                }),
                _ => None,
            };
            a.save(1, b"state", frame).unwrap();
            a.load(1, |raw| {
                assert_eq!(raw, b"state");
                Ok(())
            })
            .unwrap();
            let mut data = fs::read(a.path(1)).unwrap();
            atomic_write(&b.path(1), &data).unwrap();
            assert!(b.load(1, |_| panic!("foreign state reached core")).is_err());
            *data.last_mut().unwrap() ^= 1;
            atomic_write(&a.path(1), &data).unwrap();
            assert!(a.load(1, |_| panic!("corrupt state reached core")).is_err());
            atomic_write(&a.path(1), b"short").unwrap();
            assert!(a.load(1, |_| panic!("short state reached core")).is_err());
        }
    }

    #[test]
    fn incompatible_save_stays_unclaimed_until_the_right_cartridge_opens_it() {
        let root = tempfile::tempdir().unwrap();
        let mut gb = Slots::new(SystemKind::GameBoy, &root.path().join("same.gb"), b"gb");
        gb.dir = root.path().join(&gb.dir);
        let gba = Slots::new(
            SystemKind::GameBoyAdvance,
            &root.path().join("same.gba"),
            b"gba",
        );
        let legacy = root.path().join("same.sav");
        let original = vec![0x42; 128 * 1024];
        fs::write(&legacy, &original).unwrap();
        assert!(gb.read_battery("sav", &[8192]).is_err());
        assert!(gb.write_battery("sav", Some(&[0; 8192])).is_err());
        assert!(!owner_path(&legacy).exists());
        assert_eq!(
            gba.read_battery("sav", &[original.len()]).unwrap().unwrap(),
            original
        );
        assert!(gb.read_battery("sav", &[8192]).unwrap().is_none());
        gb.write_battery("sav", Some(&[0; 8192])).unwrap();
        assert_eq!(fs::read(legacy).unwrap(), original);
    }

    #[test]
    fn a_shared_battery_filename_has_one_owner() {
        let root = tempfile::tempdir().unwrap();
        let a = Slots::new(SystemKind::GameBoy, &root.path().join("same.gb"), b"first");
        let mut b = Slots::new(
            SystemKind::GameBoyColor,
            &root.path().join("same.gbc"),
            b"second",
        );
        b.dir = root.path().join(&b.dir);
        let legacy = root.path().join("same.sav");
        fs::write(&legacy, b"original").unwrap();
        assert_eq!(a.read_battery("sav", &[8]).unwrap().unwrap(), b"original");
        assert!(b.read_battery("sav", &[5]).unwrap().is_none());
        b.write_battery("sav", Some(b"other")).unwrap();
        assert_eq!(b.read_battery("sav", &[5]).unwrap().unwrap(), b"other");
        assert_eq!(fs::read(legacy).unwrap(), b"original");
    }
}
