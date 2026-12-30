//! Isolated cross-system checks. Local data is copied, never written in place.
use revive_core::{CoreInstance, SystemKind, ALL_SYSTEMS};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn ram(core: &CoreInstance) -> Vec<Vec<u8>> {
    core.memory_regions()
        .into_iter()
        .map(|r| core.read_memory(r.id).unwrap().to_vec())
        .collect()
}

fn image(core: &mut CoreInstance) -> (usize, usize, revive_core::PixelFormat, Vec<u8>) {
    let f = core.frame();
    (f.width, f.height, f.format, f.data.to_vec())
}

fn check(path: &Path, system: SystemKind, frames: usize) {
    let open = || CoreInstance::load_rom(path, Some(system)).unwrap();
    let mut core = open();
    let mut audio = vec![];
    for i in 0..frames {
        core.step_frame().unwrap();
        if i + 1 == frames {
            let before = ram(&core);
            core.drain_audio_i16(&mut audio);
            assert!(ram(&core) == before, "{system:?} audio changed RAM");
        } else {
            core.drain_audio_i16(&mut audio);
        }
    }
    if system == SystemKind::Pce {
        assert!(core.write_memory_byte("bram", 55, 123));
    }
    let pixels = image(&mut core);
    let memory = ram(&core);
    core.save_state_to_slot(1).unwrap();
    assert!(
        ram(&core) == memory && image(&mut core) == pixels,
        "{system:?} save mutated RAM or video"
    );
    core.step_frame().unwrap();
    let next = image(&mut core);
    let next_ram = ram(&core);
    for _ in 0..32 {
        core.step_frame().unwrap();
        core.drain_audio_i16(&mut audio);
    }
    core.load_state_from_slot(1).unwrap();
    assert!(image(&mut core) == pixels, "{system:?} restored frame");
    assert!(ram(&core) == memory, "{system:?} restored memory");
    // Chained save/load must preserve the displayed image while paused.
    core.save_state_to_slot(2).unwrap();
    core.step_frame().unwrap();
    assert!(next == image(&mut core), "{system:?} resumed frame");
    assert!(next_ram == ram(&core), "{system:?} resumed memory");
    core.flush_persistent_save().unwrap();
    drop(core);
    let mut fresh = open();
    fresh.load_state_from_slot(2).unwrap();
    assert!(image(&mut fresh) == pixels, "{system:?} reopened frame");
    assert!(ram(&fresh) == memory, "{system:?} reopened memory");
    fresh.step_frame().unwrap();
    assert!(image(&mut fresh) == next, "{system:?} reopened next frame");
    assert!(ram(&fresh) == next_ram, "{system:?} reopened next RAM");
    eprintln!("PASS {system:?} audio/RAM, save, load, next frame and reopen");
}

#[test]
#[ignore = "requires a local roms directory via REVIVE_TEST_ROMS"]
fn all_system_states() {
    let root = PathBuf::from(std::env::var_os("REVIVE_TEST_ROMS").unwrap())
        .canonicalize()
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(temp.path()).unwrap();
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            let mut failures = Vec::new();
            for s in ALL_SYSTEMS {
                let (dir, ext) = match s {
                    SystemKind::Nes => ("nes", "nes"),
                    SystemKind::Snes => ("snes", "sfc"),
                    SystemKind::Sg1000 => ("sg1000", "sg"),
                    SystemKind::MasterSystem => ("mastersystem", "sms"),
                    SystemKind::MegaDrive => ("megadrive", "md"),
                    SystemKind::Pce => ("pce", "pce"),
                    SystemKind::GameBoy => ("gameboy", "gb"),
                    SystemKind::GameBoyColor => ("gameboy", "gbc"),
                    SystemKind::GameBoyAdvance => ("gameboy", "gba"),
                    SystemKind::PlayStation => ("ps1", "zip"),
                    SystemKind::PlayStation2 => {
                        let bios = root.join("ps2/OpenPS2BIOS-0.8-revive-v2.bin");
                        if !bios.is_file() {
                            eprintln!("SKIP PS2 without the optional Revive BIOS");
                            continue;
                        }
                        fs::copy(bios, "OpenPS2BIOS-0.8-revive-v2.bin").unwrap();
                        ("ps2", "iso")
                    }
                    SystemKind::Nintendo64 => ("nintendo64", "z64"),
                };
                let mut sources: Vec<_> = fs::read_dir(root.join(dir))
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)))
                    .collect();
                sources.sort();
                if sources.is_empty() && matches!(s, SystemKind::GameBoy | SystemKind::GameBoyColor)
                {
                    let path = PathBuf::from(format!("loop.{ext}"));
                    let mut gb = vec![0; 0x8000];
                    // Enable the LCD, select a non-default background palette, loop.
                    gb[0x100..0x10a].copy_from_slice(&[
                        0x3e, 0x91, 0xe0, 0x40, 0x3e, 0xff, 0xe0, 0x47, 0x18, 0xfe,
                    ]);
                    gb[0x143] = 0x80;
                    fs::write(&path, gb).unwrap();
                    sources.push(path);
                }
                assert!(!sources.is_empty(), "missing {s:?} ROM");
                for (i, src) in sources.iter().enumerate() {
                    let path = PathBuf::from(format!("{}-{i}.{ext}", s.storage_dir()));
                    eprintln!("TEST {src:?}");
                    fs::copy(src, &path).unwrap();
                    let frames = if s == SystemKind::PlayStation {
                        1200
                    } else {
                        240
                    };
                    if std::panic::catch_unwind(|| check(&path, s, frames)).is_err() {
                        failures.push(src.clone());
                    }
                }
            }
            assert!(failures.is_empty(), "failed ROMs {failures:?}");
        })
        .unwrap()
        .join()
        .unwrap();
    std::env::set_current_dir(cwd).unwrap();
}
