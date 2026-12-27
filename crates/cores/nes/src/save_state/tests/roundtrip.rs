use crate::save_state::SaveState;

#[test]
fn save_state_round_trips_cpu_and_bus_timing_fields() {
    let state = sample_state();

    let encoded = bincode::serialize(&state).expect("serialize save state");
    let decoded: SaveState = bincode::deserialize(&encoded).expect("deserialize save state");

    assert_state_timing(&decoded);
}

#[test]
fn save_state_file_round_trips_current_version_wrapper() {
    let state = sample_state();
    let mut path = std::env::temp_dir();
    path.push(format!(
        "nes_current_state_{}.sav",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos()
    ));

    state
        .save_to_file(path.to_str().expect("utf-8 path"))
        .unwrap();
    let decoded = SaveState::load_from_file(path.to_str().expect("utf-8 path")).unwrap();
    let _ = std::fs::remove_file(path);

    assert_eq!(SaveState::FORMAT_VERSION, 4);
    assert_state_timing(&decoded);
    assert_eq!(decoded.rom_filename(), "roundtrip");
    assert_eq!(decoded.timestamp(), 999);
}

fn sample_state() -> SaveState {
    SaveState {
        cpu_a: 0,
        cpu_x: 0,
        cpu_y: 0,
        cpu_pc: 0x8000,
        cpu_sp: 0xFD,
        cpu_status: 0x24,
        cpu_cycles: 42_123,
        ppu_control: 0,
        ppu_mask: 0,
        ppu_status: 0,
        ppu_oam_addr: 0,
        ppu_scroll_x: 0,
        ppu_scroll_y: 0,
        ppu_addr: 0,
        ppu_data_buffer: 0,
        ppu_w: false,
        ppu_t: 0,
        ppu_v: 0,
        ppu_x: 0,
        ppu_scanline: 10,
        ppu_cycle: 123,
        ppu_frame: 456,
        ppu_palette: [0; 32],
        ppu_nametable: vec![0; 2048],
        ppu_oam: vec![0; 256],
        ram: vec![0; 0x800],
        cartridge_prg_bank: 0,
        cartridge_chr_bank: 0,
        cartridge_state: None,
        apu_frame_counter: 0,
        apu_frame_interrupt: false,
        apu_state: None,
        rom_filename: "roundtrip".to_string(),
        timestamp: 999,
        cpu_halted: true,
        bus_dma_cycles: 7,
        bus_dma_in_progress: true,
        bus_dmc_stall_cycles: 3,
        ppu_frame_complete: true,
    }
}

fn assert_state_timing(decoded: &SaveState) {
    assert_eq!(decoded.cpu_cycles, 42_123);
    assert!(decoded.cpu_halted);
    assert_eq!(decoded.bus_dma_cycles, 7);
    assert!(decoded.bus_dma_in_progress);
    assert_eq!(decoded.bus_dmc_stall_cycles, 3);
    assert!(decoded.ppu_frame_complete);
}

#[test]
fn version_four_before_vrc7_preserves_apu_and_metadata() {
    let mut rom = vec![0; 16 + 0x8000];
    rom[..6].copy_from_slice(b"NES\x1a\x02\x00");
    let mut state = sample_state();
    state.cartridge_state = Some(
        crate::cartridge::Cartridge::from_bytes(&rom)
            .unwrap()
            .snapshot_state(),
    );
    // Earlier v4 snapshots did not preserve the secondary CHR buffer either.
    state.cartridge_state.as_mut().unwrap().chr_ram.clear();
    state.apu_state = Some(crate::bus::Bus::new().get_apu_state());
    state.apu_frame_counter = 0x42;

    // Remove the final None tag of the cartridge to reproduce the old v4 layout.
    let mut bytes = state.encode().unwrap();
    let cartridge = bincode::serialize(&state.cartridge_state).unwrap();
    let mut field = cartridge;
    field.push(state.apu_frame_counter);
    let start = bytes
        .windows(field.len())
        .position(|buf| buf == field)
        .unwrap();
    assert_eq!(bytes.remove(start + field.len() - 2), 0);
    let decoded = SaveState::decode(&bytes).unwrap();
    assert_eq!(decoded.apu_frame_counter, 0x42);
    assert!(decoded.apu_state.is_some());
    assert!(decoded.cartridge_state.as_ref().unwrap().vrc7.is_none());
    assert_eq!(decoded.rom_filename(), "roundtrip");
    assert_state_timing(&decoded);
}
