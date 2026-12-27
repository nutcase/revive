use revive_core::CoreInstance;
use std::{fs, path::Path};

#[test]
fn same_name_nes_games_keep_separate_states_and_import_once() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(temp.path()).unwrap();
    let mut rom = vec![0; 16 + 0x8000];
    rom[..6].copy_from_slice(b"NES\x1a\x02\x00");
    rom[16..19].copy_from_slice(&[0x4c, 0, 0x80]);
    rom[16 + 0x7ffd] = 0x80;
    let path = Path::new("same.nes");
    let open = || CoreInstance::load_rom(path, None).unwrap();
    let mut legacy = nes_emulator::Nes::new();
    legacy.load_rom_bytes("same.nes", &rom).unwrap();
    legacy.ram_mut()[0] = 42;
    legacy.save_state(3, "").unwrap();
    let old = Path::new("states/nes/same/slot3.sav");
    let original = fs::read(old).unwrap();

    let mut wrong_mapper = rom.clone();
    wrong_mapper[6] = 0x20;
    fs::write(path, wrong_mapper).unwrap();
    let mut wrong = open();
    assert!(wrong.write_memory_byte("cpu_ram", 0, 11));
    assert!(wrong.load_state_from_slot(3).is_err());
    assert_eq!(wrong.read_memory("cpu_ram").unwrap()[0], 11);
    drop(wrong);

    fs::write(path, &rom).unwrap();
    let mut a = open();
    a.load_state_from_slot(3).unwrap();
    assert_eq!(a.read_memory("cpu_ram").unwrap()[0], 42);
    a.step_frame().unwrap();
    a.save_state_to_slot(1).unwrap();
    drop(a);

    rom[100] = 1;
    fs::write(path, &rom).unwrap();
    let mut b = open();
    assert!(b.load_state_from_slot(1).is_err());
    assert!(b.load_state_from_slot(3).is_err());
    assert!(b.write_memory_byte("cpu_ram", 0, 13));
    b.save_state_to_slot(1).unwrap();
    drop(b);

    rom[100] = 0;
    fs::write(path, rom).unwrap();
    let mut reopened = open();
    reopened.load_state_from_slot(1).unwrap();
    assert_eq!(reopened.read_memory("cpu_ram").unwrap()[0], 42);
    assert_eq!(fs::read(old).unwrap(), original);
    std::env::set_current_dir(cwd).unwrap();
}
