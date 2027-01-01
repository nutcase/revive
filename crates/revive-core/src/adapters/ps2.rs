//! PS2 ISO boot and one pad. The interpreter runs on the SDL thread
//! in short slices so even a guest waiting for hardware cannot block input.
use crate::{
    paths::rom_stem,
    slots::{atomic_write, Slots},
    FrameView, MemoryRegion, PixelFormat, Result, SystemKind, VirtualButton,
};
use ps2_core::{Machine, SliceResult, ROM_BYTES};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const MEDIA_BIOS: &str = "OpenPS2BIOS-0.8-revive-v2.bin";

struct Fault {
    error: String,
    recovery: Result<PathBuf>,
}

pub struct Ps2Adapter {
    machine: Machine,
    slots: Slots,
    audio_reset: bool,
    fields_since_save: u8,
    title: String,
    bios: PathBuf,
    stick: (i16, i16),
    right_stick: (i16, i16),
    buttons: u16,
    taps: u16,
    field_start: bool,
    halted: bool,
    fault: Option<Fault>,
}

fn resolve_bios(iso: &Path, shared: &Path, explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    let adjacent = iso.with_file_name(MEDIA_BIOS);
    if adjacent.is_file() {
        adjacent
    } else {
        shared.join(MEDIA_BIOS)
    }
}

impl Ps2Adapter {
    pub fn load(path: &Path) -> Result<Self> {
        let bios = resolve_bios(
            path,
            Path::new("roms/ps2"),
            std::env::var_os("REVIVE_PS2_BIOS").map(PathBuf::from),
        );
        Self::load_with_bios(path, bios)
    }

    fn load_with_bios(path: &Path, bios: PathBuf) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(&bios)
            .and_then(|file| file.take(ROM_BYTES as u64 + 1).read_to_end(&mut bytes))
            .map_err(|err| {
                format!(
                    "Cannot read PS2 BIOS {}: {err}. Build {MEDIA_BIOS} (see crates/cores/ps2/README.md) or set REVIVE_PS2_BIOS.",
                    bios.display()
                )
            })?;
        if bytes.len() != ROM_BYTES {
            return Err(format!(
                "PS2 BIOS {} must be a raw 4 MiB ROM0",
                bios.display()
            ));
        }
        let mut machine = Machine::from_iso(&bytes, path, None)?;
        let slots = Slots::with_digest(SystemKind::PlayStation2, path, machine.disc_digest()?);
        let card = slots.dir.join("memory-card.ps2mc");
        match File::open(&card) {
            Ok(file) => {
                let mut data = Vec::new();
                file.take(ps2_core::CARD_LIMIT + 1)
                    .read_to_end(&mut data)
                    .map_err(|e| e.to_string())?;
                machine
                    .import_card(&data)
                    .map_err(|e| format!("{}: {e}", card.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("{}: {e}", card.display())),
        }
        Ok(Self {
            machine,
            slots,
            audio_reset: false,
            fields_since_save: 0,
            title: rom_stem(path),
            bios,
            stick: (0, 0),
            right_stick: (0, 0),
            buttons: 0,
            taps: 0,
            field_start: true,
            halted: false,
            fault: None,
        })
    }

    pub fn title(&self) -> &str {
        &self.title
    }
    pub fn bios_path(&self) -> &Path {
        &self.bios
    }
    pub fn memory_regions(&self) -> Vec<MemoryRegion> {
        vec![MemoryRegion {
            id: "ram",
            label: "PS2 EE Main RAM",
            len: self.machine.ram().len(),
            writable: true,
        }]
    }
    pub fn read_memory(&self, region_id: &str) -> Option<&[u8]> {
        (region_id == "ram").then(|| self.machine.ram())
    }
    pub fn write_memory_byte(&mut self, region_id: &str, offset: usize, value: u8) -> bool {
        region_id == "ram" && self.machine.write_ram(offset, value)
    }
    pub fn at_field_start(&self) -> bool {
        self.field_start
    }
    pub fn sectors_read(&self) -> u64 {
        self.machine.sectors_read()
    }
    pub fn set_double_resolution(&mut self, enabled: bool) -> Result<()> {
        self.set_render_scale(if enabled {
            ps2_core::RenderScale::Double
        } else {
            ps2_core::RenderScale::Native
        })
    }
    pub fn set_render_scale(&mut self, scale: ps2_core::RenderScale) -> Result<()> {
        self.machine
            .set_render_scale(scale)
            .inspect_err(|e| self.stop(e))
    }
    pub fn enhanced_frame_id(&self) -> Option<u64> {
        self.machine.enhanced_frame_id()
    }
    pub fn waiting_for_video(&self) -> bool {
        self.machine.drawn_fields() < 2
    }
    pub fn halted(&self) -> bool {
        self.halted
    }

    /// A guest execution error can leave a partially executed instruction.
    /// Only a successful snapshot load can restart this machine.
    pub fn fault(&self) -> Option<&str> {
        self.fault.as_ref().map(|f| f.error.as_str())
    }

    /// The outcome for this specific stop, even if an older file still exists.
    pub fn recovery_result(&self) -> Option<&Result<PathBuf>> {
        self.fault.as_ref().map(|f| &f.recovery)
    }

    #[cold]
    fn stop(&mut self, error: &str) {
        if self.fault.is_some() {
            return;
        }
        // Do not flush the card or write a manual slot from a faulted machine.
        let recovery = self.machine.save_recovery_state().and_then(|raw| {
            let data = self.snapshot_data(raw);
            self.slots.save_recovery(&data)
        });
        self.fault = Some(Fault {
            error: error.to_owned(),
            recovery,
        });
    }

    fn sample_pad(&mut self) -> (u16, (i16, i16)) {
        (self.buttons | std::mem::take(&mut self.taps), self.stick)
    }

    /// Sample at field boundaries. Keep taps shorter than one emulated field
    /// until the guest gets a chance to poll them, even on a slow host.
    pub fn step_slice(&mut self) -> Result<bool> {
        if let Some(error) = self.fault() {
            return Err(error.to_owned());
        }
        if self.halted {
            return Ok(true);
        }
        if self.field_start {
            let (keys, (x, y)) = self.sample_pad();
            self.machine.set_pad_buttons(keys);
            self.machine.set_pad_stick(x, y);
            self.machine
                .set_pad_right_stick(self.right_stick.0, self.right_stick.1);
        }
        // The pad has already been sampled even if this first slice fails.
        self.field_start = false;
        let result = self
            .machine
            .run_slice(350_000)
            .inspect_err(|e| self.stop(e))?;
        self.halted = result == SliceResult::Break;
        self.field_start = result != SliceResult::Yield;
        if self.field_start {
            self.fields_since_save += 1;
            if self.fields_since_save >= 60 || self.halted {
                self.flush_persistent_save()?;
            }
        }
        Ok(self.field_start)
    }

    pub fn step_frame(&mut self) -> Result<()> {
        // A guest can reset GS repeatedly and prevent a field from finishing.
        for _ in 0..32 {
            if self.step_slice()? {
                return Ok(());
            }
        }
        let error = "PS2 did not reach a field boundary";
        self.stop(error);
        Err(error.into())
    }

    pub(super) fn set_audio_output_enabled(&mut self, enabled: bool) {
        self.machine.set_audio_output_enabled(enabled);
    }

    pub fn drain_audio_i16(&mut self, out: &mut Vec<i16>) {
        self.machine.drain_audio(out);
    }

    pub fn take_audio_reset(&mut self) -> bool {
        std::mem::take(&mut self.audio_reset)
    }

    pub fn flush_persistent_save(&mut self) -> Result<()> {
        self.fields_since_save = 0;
        if self.machine.card_dirty() {
            let bytes = self.machine.export_card()?;
            atomic_write(&self.slots.dir.join("memory-card.ps2mc"), &bytes)?;
            self.machine.card_flushed();
        }
        Ok(())
    }

    fn sync_graphics(&mut self) -> Result<()> {
        self.machine.sync_graphics().inspect_err(|e| self.stop(e))
    }

    fn snapshot_data(&self, raw: Vec<u8>) -> Vec<u8> {
        let mut data = Vec::with_capacity(raw.len() + 2);
        data.extend([self.halted as u8, self.field_start as u8]);
        data.extend(raw);
        data
    }

    pub fn save_state_to_slot(&mut self, slot: u8) -> Result<()> {
        if self.fault.is_some() {
            return Err("Cannot save a stopped PS2 instruction. Load an earlier state.".into());
        }
        self.sync_graphics()?;
        self.flush_persistent_save()?;
        let raw = self.machine.save_state()?;
        self.slots.save(slot, &self.snapshot_data(raw), None)
    }

    pub fn load_state_from_slot(&mut self, slot: u8) -> Result<()> {
        self.load_snapshot(Some(slot))
    }

    pub fn load_recovery_state(&mut self) -> Result<()> {
        self.load_snapshot(None)
    }

    fn load_snapshot(&mut self, slot: Option<u8>) -> Result<()> {
        // A bad slot is recoverable. A pending GS error must stop execution.
        self.sync_graphics()?;
        let apply = |data: &[u8]| {
            let [halted @ 0..=1, start @ 0..=1, raw @ ..] = data else {
                return Err("Invalid PS2 state header".into());
            };
            self.machine.load_state(raw)?;
            self.fault = None;
            self.halted = *halted != 0;
            self.field_start = *start != 0;
            self.taps = 0;
            self.audio_reset = true;
            Ok(())
        };
        match slot {
            Some(n) => self.slots.load(n, apply),
            None => self.slots.load_recovery(apply),
        }
    }

    pub fn frame(&self) -> FrameView<'_> {
        let (width, height) = self.machine.dimensions();
        FrameView {
            width,
            height,
            format: PixelFormat::Rgb24,
            data: self.machine.rgb(),
        }
    }

    pub fn set_stick(&mut self, player: u8, x: i16, y: i16) {
        if player == 1 {
            self.stick = (x, y);
        }
    }

    pub fn set_right_stick(&mut self, x: i16, y: i16) {
        self.right_stick = (x, y);
    }

    pub fn set_button(&mut self, player: u8, button: VirtualButton, pressed: bool) {
        if player != 1 {
            return;
        }
        use VirtualButton::*;
        let mask = 1
            << match button {
                Select => 0,
                L3 => 1,
                R3 => 2,
                Start => 3,
                Up => 4,
                Right => 5,
                Down => 6,
                Left => 7,
                L2 => 8,
                R2 => 9,
                L => 10,
                R => 11,
                X => 12,
                A => 13,
                B => 14,
                Y => 15,
                _ => return,
            };
        if pressed {
            self.taps |= mask & !self.buttons;
            self.buttons |= mask;
        } else {
            self.buttons &= !mask;
        }
    }

    pub fn release_input(&mut self) {
        self.buttons = 0;
        self.taps = 0;
        self.stick = (0, 0);
        self.right_stick = (0, 0);
        self.machine.set_pad_right_stick(0, 0);
        self.machine.set_pad_stick(0, 0);
        self.machine.set_pad_buttons(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{detect_system, SystemKind, ROM_EXTENSIONS};
    use std::fs;

    #[test]
    fn iso_detection_keeps_ps1_separate_and_supports_slots() {
        for alias in ["PS2", "playstation2", "playstation-2"] {
            assert_eq!(SystemKind::parse(alias), Some(SystemKind::PlayStation2));
        }
        assert_eq!(
            detect_system(Path::new("disc.ISO")).unwrap(),
            SystemKind::PlayStation2
        );
        assert_eq!(
            detect_system(Path::new("disc.cue")).unwrap(),
            SystemKind::PlayStation
        );
        assert!(ROM_EXTENSIONS.contains(&"iso"));
        assert_eq!(SystemKind::PlayStation2.dialog_extensions(), &["iso"]);
        assert!(SystemKind::PlayStation2.supports_save_state());
    }

    #[test]
    fn auto_detects_only_v2_and_respects_explicit_bios_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        let iso = tmp.path().join("disc.iso");
        let selected = || resolve_bios(&iso, &shared, None);
        let legacy = iso.with_file_name("OpenPS2BIOS-0.8-revive.bin");
        fs::write(&legacy, []).unwrap();
        fs::write(iso.with_file_name("OpenPS2BIOS-0.8-pad.bin"), []).unwrap();
        assert_eq!(selected(), shared.join(MEDIA_BIOS));
        fs::write(shared.join(MEDIA_BIOS), []).unwrap();
        assert_eq!(selected(), shared.join(MEDIA_BIOS));
        let adjacent = iso.with_file_name(MEDIA_BIOS);
        fs::write(&adjacent, []).unwrap();
        assert_eq!(selected(), adjacent);
        for path in [legacy, tmp.path().join("missing.bin")] {
            assert_eq!(resolve_bios(&iso, &shared, Some(path.clone())), path);
        }
    }

    fn test_disc() -> Vec<u8> {
        let mut disc = vec![0; 17 * 2048];
        let pvd = &mut disc[16 * 2048..];
        pvd[..7].copy_from_slice(b"\x01CD001\x01");
        pvd[80] = 17;
        pvd[87] = 17;
        pvd[128..132].copy_from_slice(&[0, 8, 8, 0]);
        disc
    }

    #[test]
    fn disc_digest_follows_the_mounted_file_across_path_replacement() {
        use sha2::{Digest, Sha256};
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("test.iso");
        let mut disc = test_disc();
        fs::write(&iso, &disc).unwrap();
        let mut machine = Machine::from_iso(&vec![0; ROM_BYTES], &iso, None).unwrap();
        let expected: [u8; 32] = Sha256::digest(&disc).into();
        fs::rename(&iso, tmp.path().join("old.iso")).unwrap();
        disc[0] ^= 1;
        fs::write(&iso, disc).unwrap();
        assert_eq!(machine.disc_digest().unwrap(), expected);
        assert_eq!(machine.sectors_read(), 0);
    }

    #[test]
    fn bounded_bios_load_and_break_keeps_last_display() {
        let tmp = tempfile::tempdir().unwrap();
        let bios = tmp.path().join(MEDIA_BIOS);
        let iso = tmp.path().join("test.iso");
        let load = || Ps2Adapter::load_with_bios(&iso, bios.clone());
        assert!(load().err().unwrap().contains("REVIVE_PS2_BIOS"));
        fs::write(&bios, [0; 16]).unwrap();
        assert!(load().err().unwrap().contains("4 MiB"));
        let mut rom = vec![0; ROM_BYTES];
        rom[0] = 13;
        fs::write(&bios, rom).unwrap();
        fs::write(&iso, [0; 16]).unwrap();
        assert!(load().is_err());
        let mut disc = test_disc();
        fs::write(&iso, &disc).unwrap();
        let mut adapter = load().unwrap();
        adapter.slots.dir = tmp.path().join("slots");
        adapter.save_state_to_slot(1).unwrap();
        assert_eq!(adapter.title(), "test");
        assert_eq!(adapter.bios_path(), bios);
        adapter.step_frame().unwrap();
        assert!(adapter.halted());
        assert!(adapter.recovery_result().is_none());
        assert!(!adapter.slots.dir.join("recovery.ps2st").exists());
        adapter.step_frame().unwrap();
        let frame = adapter.frame();
        assert_eq!(frame.format, PixelFormat::Rgb24);
        assert_eq!(frame.data.len(), frame.width * frame.height * 3);
        adapter.save_state_to_slot(2).unwrap();
        adapter.load_state_from_slot(1).unwrap();
        assert!(!adapter.halted());
        assert!(adapter.take_audio_reset());
        assert!(!adapter.take_audio_reset());
        let mut fresh = load().unwrap();
        fresh.slots.dir = adapter.slots.dir.clone();
        fresh.load_state_from_slot(2).unwrap();
        assert!(fresh.halted());
        disc[0] ^= 1;
        fs::write(&iso, disc).unwrap();
        let mut other = load().unwrap();
        assert_ne!(other.slots.dir, adapter.slots.dir);
        other.slots.dir = adapter.slots.dir.clone();
        assert!(other.load_state_from_slot(2).is_err());
        assert!(!other.halted());

        let path = fresh.slots.dir.join("slot1.ps2st");
        let mut bytes = fs::read(&path).unwrap();
        bytes[90] ^= 1;
        fs::write(path, bytes).unwrap();
        assert!(fresh.load_state_from_slot(1).is_err());
        assert!(fresh.halted());
    }

    #[test]
    fn guest_fault_blocks_execution_and_saving_until_a_valid_load() {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("test.iso");
        let bios = tmp.path().join(MEDIA_BIOS);
        let mut rom = vec![0; ROM_BYTES];
        rom[..4].copy_from_slice(&0x4c00_0000u32.to_le_bytes());
        fs::write(&bios, rom).unwrap();
        let disc = test_disc();
        fs::write(&iso, disc).unwrap();
        let mut adapter = Ps2Adapter::load_with_bios(&iso, bios).unwrap();
        adapter.slots.dir = tmp.path().join("slots");
        adapter.save_state_to_slot(1).unwrap();
        let error = adapter.step_frame().unwrap_err();
        assert!(error.contains("unsupported instruction"));
        assert!(adapter.save_state_to_slot(1).is_err());
        assert!(adapter.load_state_from_slot(2).is_err());
        assert_eq!(adapter.fault(), Some(error.as_str()));
        assert_eq!(adapter.step_slice().unwrap_err(), error);
        adapter.load_state_from_slot(1).unwrap();
        assert_eq!(adapter.fault(), None);
        assert_eq!(adapter.machine.pc(), ps2_core::RESET_VECTOR);
    }

    #[test]
    fn fault_snapshot_survives_reopening_and_keeps_manual_slots_and_card_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("fault.iso");
        let bios = tmp.path().join(MEDIA_BIOS);
        let mut rom = vec![0; ROM_BYTES];
        rom[..4].copy_from_slice(&0x4c00_0000u32.to_le_bytes());
        rom[4..8].copy_from_slice(&13u32.to_le_bytes()); // BREAK
        fs::write(&bios, &rom).unwrap();
        fs::write(&iso, test_disc()).unwrap();
        let dir = tmp.path().join("slots");
        let open = || {
            let mut adapter = Ps2Adapter::load_with_bios(&iso, bios.clone()).unwrap();
            adapter.slots.dir = dir.clone();
            adapter
        };
        let mut adapter = open();
        assert!(adapter.load_recovery_state().is_err());
        assert!(adapter.fault().is_none());
        adapter.save_state_to_slot(3).unwrap();
        let manual = fs::read(dir.join("slot3.ps2st")).unwrap();
        fs::write(dir.join("memory-card.ps2mc"), b"unchanged").unwrap();
        let recovery = dir.join("recovery.ps2st");
        assert!(adapter.write_memory_byte("ram", 42, 123));
        let error = adapter.step_slice().unwrap_err();
        assert!(error.contains("unsupported instruction"));
        assert_eq!(adapter.recovery_result(), Some(&Ok(recovery.clone())));
        let saved = fs::read(&recovery).unwrap();
        assert!(adapter.write_memory_byte("ram", 42, 0));
        assert_eq!(adapter.step_slice().unwrap_err(), error);
        assert_eq!(fs::read(&recovery).unwrap(), saved);
        assert_eq!(fs::read(dir.join("slot3.ps2st")).unwrap(), manual);
        assert_eq!(
            fs::read(dir.join("memory-card.ps2mc")).unwrap(),
            b"unchanged"
        );

        fs::write(&recovery, &saved[..saved.len() - 1]).unwrap();
        assert!(adapter.load_recovery_state().is_err());
        assert_eq!(adapter.fault(), Some(error.as_str()));
        fs::write(&recovery, saved).unwrap();
        for mut instance in [adapter, open()] {
            instance.load_recovery_state().unwrap();
            assert!(instance.fault().is_none());
            assert!(instance.recovery_result().is_none());
            assert!(instance.take_audio_reset());
            assert!(!instance.at_field_start());
            assert_eq!(instance.machine.ram()[42], 123);
            instance.step_frame().unwrap();
            assert!(instance.halted());
        }
        rom[1234] = 1;
        fs::write(&bios, rom).unwrap();
        assert!(open().load_recovery_state().unwrap_err().contains("BIOS"));
        let mut disc = test_disc();
        disc[0] = 1;
        fs::write(&iso, disc).unwrap();
        assert!(open()
            .load_recovery_state()
            .unwrap_err()
            .contains("Wrong ROM"));
    }

    #[test]
    fn recovery_write_failure_does_not_mask_the_guest_fault() {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("fault.iso");
        let bios = tmp.path().join(MEDIA_BIOS);
        let mut rom = vec![0; ROM_BYTES];
        rom[..4].copy_from_slice(&0x4c00_0000u32.to_le_bytes());
        fs::write(&bios, rom).unwrap();
        fs::write(&iso, test_disc()).unwrap();
        let mut adapter = Ps2Adapter::load_with_bios(&iso, bios).unwrap();
        adapter.slots.dir = tmp.path().join("not-a-directory");
        fs::write(&adapter.slots.dir, b"keep").unwrap();
        let error = adapter.step_slice().unwrap_err();
        assert!(error.contains("unsupported instruction"));
        assert_eq!(adapter.fault(), Some(error.as_str()));
        assert!(matches!(adapter.recovery_result(), Some(Err(_))));
        assert_eq!(fs::read(&adapter.slots.dir).unwrap(), b"keep");
    }

    #[test]
    fn port_one_buttons_tap_release_and_focus_loss() {
        use VirtualButton::*;
        let mut adapter = Ps2Adapter {
            slots: Slots::new(SystemKind::PlayStation2, Path::new("test.iso"), b"test"),
            audio_reset: false,
            fields_since_save: 0,
            machine: Machine::from_bios(&vec![0; ROM_BYTES]).unwrap(),
            bios: PathBuf::new(),
            title: String::new(),
            stick: (0, 0),
            right_stick: (0, 0),
            buttons: 0,
            taps: 0,
            field_start: true,
            halted: false,
            fault: None,
        };
        adapter.set_button(1, Right, true);
        assert_eq!(adapter.sample_pad(), (1 << 5, (0, 0)));
        adapter.set_stick(1, -16384, 21300);
        assert_eq!(adapter.sample_pad(), (1 << 5, (-16384, 21300)));
        adapter.release_input();

        adapter.set_button(2, Start, true);
        adapter.set_button(1, C, true);
        assert_eq!(adapter.buttons, 0);
        for (button, bit) in [
            (Select, 0),
            (L3, 1),
            (R3, 2),
            (Start, 3),
            (Up, 4),
            (Right, 5),
            (Down, 6),
            (Left, 7),
            (L2, 8),
            (R2, 9),
            (L, 10),
            (R, 11),
            (X, 12),
            (A, 13),
            (B, 14),
            (Y, 15),
        ] {
            adapter.set_button(1, button, true);
            assert_eq!(adapter.buttons, 1 << bit);
            adapter.set_button(1, button, false);
        }
        assert_eq!(adapter.taps, 0xffff);
        adapter.set_right_stick(30000, -20000);
        adapter.release_input();
        assert_eq!(adapter.right_stick, (0, 0));
        assert_eq!(adapter.taps, 0);
        adapter.set_button(1, Start, true);
        adapter.set_button(1, Down, true);
        adapter.set_button(1, Down, false);
        assert_eq!(adapter.buttons, 8);
        assert_eq!(adapter.taps, 0x48);
        assert!(!adapter.step_slice().unwrap());
        assert_eq!(adapter.taps, 0);
        adapter.release_input();
        assert_eq!(adapter.buttons, 0);
    }
}
