//! CDVD N commands, S command clock reads and IOP DMA channel 3. Sector delivery is paced by
//! the IOP clock and can span multiple separately armed DMA buffers.
use crate::{
    disc::{Disc, Media, SECTOR},
    memory::Memory,
};

// Approximate sustained throughput at 4x DVD and 24x CD. No seek model yet.
const IOP_HZ: u32 = 36_864_000;
const DVD_TICKS: u32 = IOP_HZ.div_ceil(675 * 4);
const CD_TICKS: u32 = IOP_HZ / (75 * 24);

const START: u32 = 1 << 24;
const PAUSED: u8 = 0x0a;
const BAD_ARGUMENT: u8 = 0x22;
const NO_DISC: u8 = 0x12;
const OUT_OF_RANGE: u8 = 0x30;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Drive {
    #[serde(skip)]
    pub disc: Option<Disc>,
    pub sectors_read: u64,
    command: u8,
    params: [u8; 16],
    param_count: usize,
    error: u8,
    status: u8,
    sticky: u8,
    irq: u8,
    lba: u32,
    remaining: u32,
    data: Vec<u8>,
    offset: usize,
    madr: u32,
    bcr: u32,
    chcr: u32,
    dma_left: u64,
    #[serde(skip)]
    pub sub: Subcommand,
    // Serialized separately to keep the embedded drive layout compatible.
    #[serde(skip)]
    pub sector_wait: u32,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Subcommand {
    command: u8,
    params: Vec<u8>,
    result: std::collections::VecDeque<u8>,
}

// The CDVD real-time clock returns packed BCD in Japan Standard Time.
// Limit the calendar to the two-digit years 2000..2099.
fn rtc(unix: u64) -> [u8; 8] {
    let seconds = unix.saturating_add(9 * 3600).saturating_sub(946684800);
    let mut days = seconds / 86400;
    if days >= 36525 {
        return [0x80, 0, 0, 0, 0, 0, 0, 0];
    }
    let mut year = 0;
    let leap = |y: u64| u64::from(y.is_multiple_of(4));
    while days >= 365 + leap(year) {
        days -= 365 + leap(year);
        year += 1;
    }
    let mut month = 1;
    for length in [31, 28 + leap(year), 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    [
        0,
        seconds % 60,
        seconds / 60 % 60,
        seconds / 3600 % 24,
        0,
        days + 1,
        month,
        year,
    ]
    .map(|v| ((v / 10) << 4 | (v % 10)) as u8)
}

fn sector_ticks(media: Media) -> u32 {
    match media {
        Media::Cd => CD_TICKS,
        Media::Dvd => DVD_TICKS,
    }
}

impl Drive {
    pub fn valid(&self) -> bool {
        self.sector_wait < CD_TICKS
            && (self.sector_wait == 0
                || (self.remaining != 0 && self.offset == 0 && matches!(self.command, 6 | 8)))
            && self.sub.params.len() <= 16
            && self.sub.result.len() <= 16
            && self.offset <= self.data.len()
            && self.data.len() <= 2064
            && self.madr <= 0xffffff
    }

    pub fn insert(&mut self, disc: Disc) {
        self.disc = Some(disc);
        self.set_status(PAUSED);
    }
    fn set_status(&mut self, s: u8) {
        self.status = s;
        self.sticky |= s;
    }
    fn finish(&mut self, error: u8) {
        self.error = error;
        self.remaining = 0;
        self.sector_wait = 0;
        self.offset = 0;
        self.irq |= 2;
        if error != 0 {
            self.set_status(0x20);
            self.chcr &= !START;
        }
    }

    pub fn read(&mut self, p: u32) -> Result<u32, String> {
        Ok(match p {
            0x1f402016 => self.sub.command.into(),
            0x1f402017 => {
                if self.sub.result.is_empty() {
                    0x40
                } else {
                    0
                }
            }
            0x1f402018 => self.sub.result.pop_front().unwrap_or(0).into(),
            0x1f402004 => self.command.into(),
            0x1f402005 => {
                if self.remaining != 0 {
                    0x80
                } else {
                    0x40 | u32::from(self.error != 0)
                }
            }
            0x1f402006 => self.error.into(),
            0x1f402008 => self.irq.into(),
            0x1f40200a => self.status.into(),
            0x1f40200b => self.sticky.into(),
            0x1f40200f => match self.disc.as_ref().map(|d| d.media) {
                None => 0,
                Some(Media::Cd) => 0x12,
                Some(Media::Dvd) => 0x14,
            },
            0x1f8010b0 => self.madr,
            0x1f8010b4 => self.bcr,
            0x1f8010b8 => self.chcr,
            _ => return Err(format!("unsupported CDVD read {p:#010x}")),
        })
    }

    pub fn write(&mut self, p: u32, v: u32) -> Result<(), String> {
        match p {
            0x1f402017 if self.sub.params.len() < 16 => self.sub.params.push(v as u8),
            0x1f402016 => {
                self.sub.command = v as u8;
                self.sub.result.clear();
                match (self.sub.command, self.sub.params.as_slice()) {
                    (5, []) => {
                        self.sticky = self.status;
                        self.sub.result.push_back(0);
                    }
                    (8, []) => {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default();
                        self.sub.result.extend(rtc(now.as_secs()));
                    }
                    _ => self.sub.result.push_back(0x80),
                }
                self.sub.params.clear();
            }
            0x1f402004 => self.start(v as u8),
            0x1f402005 => {
                if self.param_count < self.params.len() {
                    self.params[self.param_count] = v as u8;
                }
                self.param_count = self.param_count.saturating_add(1);
            }
            0x1f402006 if matches!(v, 0x80 | 0x84) => (), // transfer mode selected by TOC media
            0x1f402007 => {
                self.param_count = 0;
                self.chcr &= !START;
                self.set_status(if self.disc.is_some() { PAUSED } else { 0 });
                self.finish(0);
            }
            0x1f402008 => self.irq &= !(v as u8),
            0x1f40203a if v == 0 => (), // plain data only
            0x1f8010b0 => self.madr = v & 0x00ff_fffc,
            0x1f8010b4 => self.bcr = v,
            0x1f8010b8 => {
                self.chcr = v;
                if v & START != 0 {
                    if v & 0x703 != 0x200 || self.bcr >> 16 == 0 {
                        return Err(format!("unsupported DMA3 CHCR={v:#x} BCR={:#x}", self.bcr));
                    }
                    self.dma_left = self.block_bytes() * u64::from(self.bcr >> 16);
                }
            }
            _ => return Err(format!("unsupported CDVD write {p:#010x}={v:#x}")),
        }
        Ok(())
    }

    fn block_bytes(&self) -> u64 {
        match self.bcr & 0xffff {
            0 => 65536 * 4,
            n => u64::from(n) * 4,
        }
    }

    fn start(&mut self, cmd: u8) {
        let count = std::mem::take(&mut self.param_count);
        let Some(params) = self.params.get(..count) else {
            return self.finish(BAD_ARGUMENT);
        };
        self.command = cmd;
        self.error = 0;
        self.offset = 0;
        if self.remaining != 0 {
            return self.finish(BAD_ARGUMENT);
        }
        if cmd <= 1 && params.is_empty() {
            return self.finish(0);
        }
        let Some(disc) = &mut self.disc else {
            return self.finish(NO_DISC);
        };
        match cmd {
            2..=4 if params.is_empty() => {
                if cmd != 4 {
                    self.lba = 0;
                }
                self.set_status(if cmd == 3 { 0 } else { PAUSED });
            }
            5 if params.len() == 4 => {
                let lba = u32::from_le_bytes(params[..4].try_into().unwrap());
                if lba >= disc.sectors {
                    return self.finish(OUT_OF_RANGE);
                }
                self.lba = lba;
                self.set_status(PAUSED);
            }
            6 | 8 if (8..=11).contains(&params.len()) => {
                let lba = u32::from_le_bytes(params[..4].try_into().unwrap());
                let count = u32::from_le_bytes(params[4..8].try_into().unwrap());
                if count == 0
                    || (cmd == 8 && disc.media != Media::Dvd)
                    || (cmd == 6 && matches!(params.get(10), Some(1 | 2)))
                {
                    return self.finish(BAD_ARGUMENT);
                }
                if lba >= disc.sectors || count > disc.sectors - lba {
                    return self.finish(OUT_OF_RANGE);
                }
                self.lba = lba;
                self.remaining = count;
                disc.prefetch(lba, count);
                self.sector_wait = sector_ticks(disc.media) - 1;
                self.set_status(6);
                return;
            }
            9 if params.len() <= 1 => {
                let mut toc = [0; 2064];
                let len = disc.toc(&mut toc);
                self.data.clear();
                self.data.extend_from_slice(&toc[..len]);
                self.remaining = 1;
                return;
            }
            _ => return self.finish(BAD_ARGUMENT),
        }
        self.finish(0)
    }

    pub fn interrupt(&self) -> bool {
        self.irq != 0
    }

    pub fn transferring(&self) -> bool {
        self.remaining != 0 && self.chcr & START != 0
    }

    // Stop batching before the tick that makes a sector visible to DMA3.
    pub fn quiet_ticks(&self) -> u32 {
        if self.transferring() {
            self.sector_wait
        } else {
            u32::MAX
        }
    }

    pub fn advance_idle(&mut self, ticks: u32) {
        self.sector_wait = self.sector_wait.saturating_sub(ticks);
    }

    // True on DMA completion. Disc completion is separate from DMA completion.
    pub fn tick(&mut self, mem: &mut Memory) -> Result<bool, String> {
        if self.sector_wait != 0 || !self.transferring() {
            return Ok(false);
        }
        if self.offset == 0 && self.command != 9 {
            let header = if self.command == 8 { 12 } else { 0 };
            self.data.resize(if header == 0 { SECTOR } else { 2064 }, 0);
            if header != 0 {
                self.data.fill(0);
                self.data[..4].copy_from_slice(&(0x20030000 + self.lba).to_be_bytes());
            }
            self.disc
                .as_mut()
                .ok_or("read without disc")?
                .read(self.lba, &mut self.data[header..header + SECTOR])?;
            self.sectors_read += 1;
        }
        let n = self.dma_left.min((self.data.len() - self.offset) as u64) as usize;
        if self.madr + n as u32 > 0x200000 {
            return Err(format!("DMA3 outside IOP RAM at {:#010x}", self.madr));
        }
        mem.write(
            0x1c000000 + self.madr,
            &self.data[self.offset..self.offset + n],
        )?;
        self.madr += n as u32;
        self.offset += n;
        self.dma_left -= n as u64;
        self.bcr = (self.bcr & 65535) | ((self.dma_left.div_ceil(self.block_bytes()) as u32) << 16);
        if self.offset == self.data.len() {
            self.offset = 0;
            self.remaining -= 1;
            if self.command != 9 {
                self.lba += 1;
                if self.remaining != 0 {
                    let disc = self.disc.as_mut().ok_or("read without disc")?;
                    disc.prefetch(self.lba, self.remaining);
                    self.sector_wait = sector_ticks(disc.media) - 1;
                }
            }
            if self.remaining == 0 {
                if self.dma_left != 0 {
                    return Err(format!(
                        "DMA3 requests {} bytes beyond CDVD payload",
                        self.dma_left
                    ));
                }
                self.set_status(PAUSED);
                self.finish(0);
            }
        }
        if self.dma_left == 0 {
            self.chcr &= !START;
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::Write,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn clock_returns_jst_bcd_and_drains_result_fifo() {
        let epoch = 946684800 - 9 * 3600;
        assert_eq!(
            rtc(epoch + 60 * 86400 - 1),
            [0, 0x59, 0x59, 0x23, 0, 0x29, 0x02, 0]
        );
        assert_eq!(rtc(epoch + 366 * 86400), [0, 0, 0, 0, 0, 1, 1, 1]);
        let mut d = Drive::default();
        d.write(0x1f402016, 8).unwrap();
        for _ in 0..8 {
            assert_eq!(d.read(0x1f402017).unwrap(), 0);
            d.read(0x1f402018).unwrap();
        }
        assert_eq!(d.read(0x1f402017).unwrap(), 0x40);
    }

    struct Image(PathBuf);
    impl Drop for Image {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    impl Image {
        fn new() -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "revive-{}-{}.iso",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = File::create_new(&path).unwrap();
            for lba in 0..32u8 {
                let mut sector = [lba; SECTOR];
                if lba == 16 {
                    sector[..7].copy_from_slice(b"\x01CD001\x01");
                    sector[80..88].copy_from_slice(&[32, 0, 0, 0, 0, 0, 0, 32]);
                    sector[128..132].copy_from_slice(&[0, 8, 8, 0]);
                }
                file.write_all(&sector).unwrap();
            }
            Self(path)
        }
        fn drive(&self, media: Media) -> Drive {
            let mut drive = Drive::default();
            drive.insert(Disc::open(&self.0, Some(media)).unwrap());
            drive
        }
    }
    fn dma(d: &mut Drive, dst: u32, words: u32, blocks: u32) {
        d.write(0x1f8010b0, dst).unwrap();
        d.write(0x1f8010b4, (blocks << 16) | words).unwrap();
        d.write(0x1f8010b8, 0x41000200).unwrap();
    }
    fn read(d: &mut Drive, cmd: u32, lba: u32, count: u32) {
        for byte in lba
            .to_le_bytes()
            .into_iter()
            .chain(count.to_le_bytes())
            .chain([16, 0x85, 0])
        {
            d.write(0x1f402005, byte.into()).unwrap();
        }
        d.write(0x1f402004, cmd).unwrap();
    }
    #[test]
    fn cancelled_prefetch_cannot_replace_a_different_sector() {
        let img = Image::new();
        let mut d = Disc::open(&img.0, None).unwrap();
        let mut block = [0; SECTOR];
        for lba in [31, 22, 24, 0, 29] {
            d.prefetch(17, 4);
            d.prefetch(lba, 2);
            d.read(lba, &mut block).unwrap();
            assert_eq!(block, [lba as u8; SECTOR]);
        }
        d.prefetch(6, 8);
        assert_eq!(
            d.digest().unwrap(),
            Disc::open(&img.0, None).unwrap().digest().unwrap()
        );
        d.read(9, &mut block).unwrap();
        assert_eq!(block, [9; SECTOR]);
    }
    #[test]
    fn descriptor_and_track_bounds() {
        let img = Image::new();
        let mut disc = Disc::open(&img.0, None).unwrap();
        assert_eq!(disc.media, Media::Cd);
        assert!(disc.read(32, &mut [0; SECTOR]).is_err());
        let f = File::options().write(true).open(&img.0).unwrap();
        f.set_len(31 * 2048).unwrap();
        assert!(Disc::open(&img.0, None).is_err());
        assert!(disc.read(31, &mut [0; SECTOR]).is_err());
        f.set_len(32 * 2048 - 1).unwrap();
        assert!(Disc::open(&img.0, None).is_err());
        f.set_len(0).unwrap();
        f.set_len(32 * 2048).unwrap();
        assert!(Disc::open(&img.0, None).is_err());
    }
    #[test]
    fn split_dma_and_command_completion_are_independent() {
        let img = Image::new();
        let mut d = img.drive(Media::Cd);
        let mut mem = Memory::new(vec![], vec![]);
        assert_eq!(d.read(0x1f40200f).unwrap(), 0x12);
        read(&mut d, 6, 29, 3);
        assert!(!d.tick(&mut mem).unwrap());
        dma(&mut d, 0, 512, 2);
        d.advance_idle(CD_TICKS - 1);
        assert!(!d.tick(&mut mem).unwrap());
        assert_eq!(d.read(0x1f8010b4).unwrap(), 0x10200);
        d.advance_idle(CD_TICKS - 1);
        assert!(d.tick(&mut mem).unwrap());
        assert_eq!(d.read(0x1f402005).unwrap(), 0x80);
        assert!(!d.interrupt());
        assert_eq!(mem.read::<4>(0x1c0007fe).unwrap(), [29, 29, 30, 30]);
        dma(&mut d, 0x1000, 256, 1);
        d.advance_idle(CD_TICKS - 1);
        assert!(d.tick(&mut mem).unwrap());
        assert!(!d.interrupt());
        dma(&mut d, 0x1800, 256, 1);
        assert!(d.tick(&mut mem).unwrap());
        assert_eq!(mem.read::<4>(0x1c001bfc).unwrap(), [31; 4]);
        assert_eq!(d.sectors_read, 3);
        assert_eq!(d.read(0x1f402005).unwrap(), 0x40);
        assert_eq!(d.read(0x1f402008).unwrap(), 2);
        d.write(0x1f402008, 2).unwrap();
        assert!(!d.interrupt());
    }
    #[test]
    fn sector_deadline_survives_snapshot_and_gates_dma_and_irq() {
        let img = Image::new();
        let mut machine =
            crate::Machine::from_iso(&vec![0; crate::ROM_BYTES], &img.0, Some(Media::Dvd)).unwrap();
        let drive = &mut machine.iop.as_mut().unwrap().drive;
        dma(drive, 0, 512, 2);
        read(drive, 6, 29, 2);
        assert_eq!(drive.quiet_ticks(), DVD_TICKS - 1);
        drive.advance_idle(DVD_TICKS - 1);
        assert!(!drive.tick(&mut machine.mem).unwrap());
        assert_eq!(drive.sectors_read, 1);
        drive.advance_idle(100);
        let state = machine.save_state().unwrap();
        machine.load_state(&state).unwrap();

        let drive = &mut machine.iop.as_mut().unwrap().drive;
        assert_eq!(drive.quiet_ticks(), DVD_TICKS - 101);
        drive.advance_idle(DVD_TICKS - 102);
        assert!(!drive.tick(&mut machine.mem).unwrap());
        assert_eq!(drive.sectors_read, 1);
        assert!(!drive.interrupt());
        assert_eq!(machine.mem.read::<4>(0x1c000800).unwrap(), [0; 4]);
        drive.advance_idle(1);
        assert_eq!(drive.quiet_ticks(), 0);
        assert!(drive.tick(&mut machine.mem).unwrap());
        assert_eq!(machine.mem.read::<4>(0x1c000800).unwrap(), [30; 4]);
        assert!(drive.interrupt());
        assert_eq!(drive.quiet_ticks(), u32::MAX);
    }

    #[test]
    fn dvd_toc_and_framed_sector() {
        let img = Image::new();
        let mut d = img.drive(Media::Dvd);
        let mut mem = Memory::new(vec![], vec![]);
        assert_eq!(d.read(0x1f40200f).unwrap(), 0x14);
        dma(&mut d, 0, 4, 129);
        d.write(0x1f402004, 9).unwrap();
        assert!(d.tick(&mut mem).unwrap());
        assert_eq!(mem.read::<4>(0x1c000014).unwrap(), [0, 3, 0, 31]);
        dma(&mut d, 0, 516, 1);
        read(&mut d, 8, 21, 1);
        d.advance_idle(DVD_TICKS - 1);
        assert!(d.tick(&mut mem).unwrap());
        assert_eq!(mem.read::<4>(0x1c000000).unwrap(), [0x20, 3, 0, 21]);
        assert_eq!(mem.read::<SECTOR>(0x1c00000c).unwrap(), [21; SECTOR]);
        assert_eq!(mem.read::<4>(0x1c00080c).unwrap(), [0; 4]);
    }
    #[test]
    fn invalid_read_recovery_break_and_dma_bounds() {
        let img = Image::new();
        let mut d = Drive::default();
        let mut mem = Memory::new(vec![], vec![]);
        read(&mut d, 6, 0, 1);
        assert_eq!(d.error, NO_DISC);
        d = img.drive(Media::Cd);
        for (lba, n) in [(u32::MAX, 1), (31, 2), (1, u32::MAX)] {
            dma(&mut d, 0, 512, 1);
            read(&mut d, 6, lba, n);
            assert_eq!(d.error, OUT_OF_RANGE);
            assert_eq!(d.chcr & START, 0);
            assert_eq!(d.sectors_read, 0);
        }
        read(&mut d, 6, 0, 0);
        assert_eq!(d.error, BAD_ARGUMENT);
        dma(&mut d, 0, 512, 2);
        read(&mut d, 6, 30, 2);
        assert!(!d.tick(&mut mem).unwrap());
        d.write(0x1f402007, 1).unwrap();
        assert_eq!(d.sector_wait, 0);
        assert!(!d.tick(&mut mem).unwrap());
        assert_eq!(d.error, 0);
        assert_eq!(d.chcr & START, 0);
        assert_eq!(mem.read::<4>(0x1c000800).unwrap(), [0; 4]);
        dma(&mut d, 0x1ffffc, 512, 1);
        read(&mut d, 6, 25, 1);
        d.advance_idle(CD_TICKS - 1);
        assert!(d.tick(&mut mem).is_err());
        assert_eq!(mem.read::<4>(0x1c1ffffc).unwrap(), [0; 4]);
    }
}
