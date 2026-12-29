//! Optional local regression. Run in a separate test binary to keep the
//! temporary working directory and virtual card isolated from real saves.
use revive_core::{CoreInstance, VirtualButton};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

#[test]
#[ignore = "requires local RetroRegen 0.1.10 and Revive OpenPS2BIOS"]
fn pcm_resume_and_card_write_check() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../roms/ps2");
    let iso = dir.join("RetroRegen-0.1.10.iso");
    let temp = tempfile::tempdir().unwrap();
    let old = std::env::current_dir().unwrap();
    std::env::set_current_dir(temp.path()).unwrap();
    let open = || CoreInstance::load_rom(&iso, None).unwrap();
    let mut core = open();
    let spec = core.audio_spec();
    assert_eq!((spec.sample_rate_hz, spec.channels), (48_000, 2));
    let mut samples = Vec::new();
    let mut reference = Vec::new();
    for field in 1..=454 {
        // PRESS START, Sound Test, Left Only, back, Memory Card Test,
        // Square to request the temporary 4 KiB write check and Cross to accept.
        use VirtualButton::*;
        let button = match field {
            280 => Some(Start),
            292 | 298 | 304 | 310 | 316 | 381 | 387 | 393 => Some(Down),
            326 | 345 | 400 | 429 => Some(B),
            370 => Some(A),
            417 => Some(Y),
            _ => None,
        };
        if let Some(b) = button {
            core.set_button(1, b, true);
            core.set_button(1, b, false);
        }
        core.step_frame().unwrap();
        core.drain_audio_i16(&mut samples);
        if field == 355 {
            core.save_state_to_slot(1).unwrap();
        }
        if (356..=369).contains(&field) {
            assert!(samples.as_chunks::<2>().0.iter().all(|s| s[1] == 0));
            assert!(samples.iter().any(|&s| s.unsigned_abs() > 1000));
            reference.extend_from_slice(&samples);
        }
    }
    // Guest-rendered slot 1 "WRITE CHECK: PASS (FILE REMOVED)".
    assert_eq!(
        format!("{:x}", Sha256::digest(core.frame().data)),
        "9c54c214c4fa3b11d0c1e688bf62a92ac63c788427a2626eb8a39a805500b449"
    );
    core.flush_persistent_save().unwrap();
    drop(core);
    let digest = Sha256::digest(fs::read(&iso).unwrap());
    let card = format!("states/ps2/RetroRegen-0.1.10/{digest:x}/memory-card.ps2mc");
    let saved = fs::read(&card).unwrap();
    let mut core = open();
    core.load_state_from_slot(1).unwrap();
    let mut replay = Vec::new();
    for _ in 356..=369 {
        core.step_frame().unwrap();
        core.drain_audio_i16(&mut samples);
        replay.extend_from_slice(&samples);
    }
    assert!(reference == replay);
    core.flush_persistent_save().unwrap();
    assert_eq!(fs::read(card).unwrap(), saved);
    std::env::set_current_dir(old).unwrap();
}
