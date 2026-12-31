//! Read-only 2048-byte data tracks. The guest BIOS handles directories and BOOT2.
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::{Arc, Mutex, mpsc},
};

pub(super) const SECTOR: usize = 2048;
const CD_MAX: u32 = 80 * 60 * 75;
const DVD_MAX: u32 = 2_298_496;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    Cd,
    Dvd,
}

pub(super) struct Disc {
    file: Arc<Mutex<File>>,
    reader: Option<Reader>,
    pending: Option<(u32, u32)>,
    cache: Option<(u32, Vec<u8>)>,
    pub sectors: u32,
    pub media: Media,
}
// One bounded read ahead per drive. Only the emulated DMA tick publishes
// data or errors. The cache and in-flight window are never guest state.
struct Reader {
    send: mpsc::SyncSender<(u32, u32)>,
    receive: mpsc::Receiver<Option<Vec<u8>>>,
}

fn read_at(file: &Mutex<File>, lba: u32, bytes: &mut [u8]) -> std::io::Result<()> {
    let mut file = file.lock().unwrap();
    file.seek(SeekFrom::Start(u64::from(lba) * SECTOR as u64))?;
    file.read_exact(bytes)
}

impl Reader {
    fn start(file: Arc<Mutex<File>>) -> std::io::Result<Self> {
        let (send, requests) = mpsc::sync_channel::<(u32, u32)>(1);
        let (ready, receive) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("ps2-disc".into())
            .spawn(move || {
                crate::parallel::set_worker_qos();
                for (first, count) in requests {
                    let mut bytes = vec![0; count as usize * SECTOR];
                    let data = read_at(&file, first, &mut bytes).ok().map(|_| bytes);
                    if ready.send(data).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { send, receive })
    }
}

impl Disc {
    pub fn open(path: &Path, media: Option<Media>) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let bytes = file.metadata().map_err(|e| e.to_string())?.len();
        if !bytes.is_multiple_of(SECTOR as u64)
            || !(17..=DVD_MAX as u64).contains(&(bytes / SECTOR as u64))
        {
            return Err("expected a 2048-byte-sector CD or single-layer DVD ISO".into());
        }
        let sectors = (bytes / SECTOR as u64) as u32;
        let media = media.unwrap_or(if sectors <= CD_MAX {
            Media::Cd
        } else {
            Media::Dvd
        });
        if media == Media::Cd && sectors > CD_MAX {
            return Err("image too large for a single data CD".into());
        }
        let mut disc = Self {
            file: Arc::new(Mutex::new(file)),
            reader: None,
            pending: None,
            cache: None,
            sectors,
            media,
        };
        // Allow a boot record or other descriptors before the primary descriptor.
        let mut block = [0; SECTOR];
        for lba in 16..sectors.min(80) {
            disc.read(lba, &mut block)?;
            if &block[1..7] != b"CD001\x01" || block[0] == 255 {
                break;
            }
            if block[0] != 1 {
                continue;
            }
            let size = u32::from_le_bytes(block[80..84].try_into().unwrap());
            if block[128..132] != [0, 8, 8, 0]
                || block[84..88] != size.to_be_bytes()
                || size <= lba
                || size > sectors
            {
                return Err("invalid ISO9660 block size or truncated volume".into());
            }
            disc.reader = Reader::start(disc.file.clone()).ok();
            return Ok(disc);
        }
        Err("missing ISO9660 primary volume descriptor".into())
    }
    pub fn digest(&mut self) -> Result<[u8; 32], String> {
        // Sector reads always seek, so hashing may leave the cursor at EOF.
        let mut hash = Sha256::new();
        let mut file = self.file.lock().unwrap();
        file.rewind().map_err(|e| e.to_string())?;
        let len = std::io::copy(&mut *file, &mut hash).map_err(|e| e.to_string())?;
        if len != u64::from(self.sectors) * SECTOR as u64 {
            return Err("ISO size changed while mounting".into());
        }
        Ok(hash.finalize().into())
    }

    pub fn read(&mut self, lba: u32, dst: &mut [u8]) -> Result<(), String> {
        if lba >= self.sectors || dst.len() != SECTOR {
            return Err(format!("invalid ISO sector {lba}"));
        }
        if let Some((first, bytes)) = &self.cache
            && let Some(i) = lba.checked_sub(*first)
            && let Some(block) = bytes.as_chunks::<SECTOR>().0.get(i as usize)
        {
            dst.copy_from_slice(block);
            return Ok(());
        }
        if let Some((first, count)) = self.pending.take()
            && let Some(reader) = &self.reader
            && let Ok(Some(bytes)) = reader.receive.recv()
            && (first..first + count).contains(&lba)
        {
            self.cache = Some((first, bytes));
            return self.read(lba, dst);
        }
        // A failed speculative read of a later sector cannot fail this one.
        read_at(&self.file, lba, dst).map_err(|e| format!("ISO sector {lba}: {e}"))
    }

    pub fn prefetch(&mut self, lba: u32, count: u32) {
        let Some(reader) = &self.reader else { return };
        if let Some((first, n)) = self.pending {
            if (first..first + n).contains(&lba) {
                return;
            }
            // Aborted command or restored snapshot: discard only when ready.
            if matches!(reader.receive.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                return;
            }
            self.pending = None;
        }
        if let Some((first, bytes)) = &self.cache
            && (*first..*first + (bytes.len() / SECTOR) as u32).contains(&lba)
        {
            return;
        }
        let n = count.min(32).min(self.sectors.saturating_sub(lba));
        if n > 0 && reader.send.send((lba, n)).is_ok() {
            self.pending = Some((lba, n));
        }
    }

    // Minimal synthetic TOC for a single data track or single-layer DVD.
    pub fn toc(&self, buf: &mut [u8; 2064]) -> usize {
        buf.fill(0);
        match self.media {
            Media::Dvd => {
                buf[..4].copy_from_slice(&[0x04, 0x02, 0xf2, 0]);
                buf[12..16].copy_from_slice(&[1, 0x0f, 1, 0]);
                buf[16..20].copy_from_slice(&0x30000u32.to_be_bytes());
                buf[20..24].copy_from_slice(&(0x30000 + self.sectors - 1).to_be_bytes());
                2064
            }
            Media::Cd => {
                let bcd = |v: u32| (((v / 10) << 4) | (v % 10)) as u8;
                let end = self.sectors + 150;
                for (i, point) in [0xa0, 0xa1, 0xa2, 1].into_iter().enumerate() {
                    buf[i * 10] = 0x41;
                    buf[i * 10 + 2] = point;
                }
                buf[7] = 1;
                buf[17] = 1;
                buf[27..30].copy_from_slice(&[bcd(end / 4500), bcd(end / 75 % 60), bcd(end % 75)]);
                buf[38] = 2;
                1024
            }
        }
    }
}
