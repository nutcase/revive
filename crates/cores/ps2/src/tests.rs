use super::*;

fn rom(ops: &[u32]) -> Machine {
    let mut image = vec![0; ROM_BYTES];
    for (word, op) in image.as_chunks_mut::<4>().0.iter_mut().zip(ops) {
        *word = op.to_le_bytes();
    }
    Machine::from_ee_rom(&image).unwrap()
}

#[test]
fn reset_reads_prid_and_runs_code_copied_from_rom() {
    assert!(Machine::from_bios(&[0; 32]).is_err());
    assert!(Machine::from_bios(&vec![0; ROM_BYTES + 1]).is_err());
    let mut m = rom(&[
        0x40087800, // mfc0 t0,PRid
        0x3c099fc0, // t1=cached ROM base
        0x3c0aa000, // t2=uncached RAM base
        0x792b0030, // lq t3,48(t1)
        0x7d4b1000, // sq t3,4096(t2)
        0x3c0c8000, 0x358c1000, 0x01800008, // jr t4
        0x240d002a, // delay slot
        0, 0, 0, 0x3c0eb000, 0x35cef180, 0xa1cd0000, 13,
    ]);
    assert_eq!(m.pc(), RESET_VECTOR);
    for _ in 0..9 {
        assert!(!m.step().unwrap());
    }
    assert_eq!(m.regs[8] >> 8, 0x2e);
    assert_eq!(m.pc(), 0x8000_1000);
    assert_eq!(m.run_until_break(4).unwrap(), 4);
    assert_eq!(m.console(), b"*");
}

#[test]
fn memory_aliases_scratchpad_and_rom_protection() {
    let mut m = rom(&[13]);
    for p in [RESET_VECTOR, 0x9fc0_0000, 0x1fc0_0000] {
        let p = m.cop0.translate(p, false).unwrap();
        assert!(m.mem.write(p, &[255]).is_err());
        assert_eq!(m.mem.read::<4>(p).unwrap(), 13u32.to_le_bytes());
    }
    m.mem
        .write(m.cop0.translate(0xa010_0000, true).unwrap(), &[0x56, 0x34])
        .unwrap();
    m.mem.write(0x7000_0000, &[10]).unwrap();
    for addr in [0x0010_0000, 0x2010_0000, 0x3010_0000, 0x8010_0000] {
        assert_eq!(
            m.mem
                .read::<2>(m.cop0.translate(addr, false).unwrap())
                .unwrap(),
            [0x56, 0x34]
        );
    }
    assert_eq!(m.mem.read::<1>(0x7000_0000).unwrap(), [10]);
    assert!(m.mem.read::<4>(0x7000_3fff).is_err());
    assert!(m.mem.read::<4>(0xffff_ffff).is_err());
}

#[test]
fn scalar_loads_extend_and_store_little_endian() {
    let mut m = rom(&[
        0x2408ffff, // -1
        0xfc080000, // sd
        0x80090000, 0x900a0001, // lb, lbu
        0x840b0002, 0x940c0004, // lh, lhu
        0x8c0d0000, 0x9c0e0004, // lw, lwu
        0xdc0f0000, 13,
    ]);
    m.run_until_break(10).unwrap();
    for r in [8, 9, 11, 13, 15] {
        assert_eq!(m.regs[r], u64::MAX as u128);
    }
    assert_eq!(
        &[m.regs[10], m.regs[12], m.regs[14]],
        &[255, 65535, 0xffff_ffff]
    );
}

#[test]
fn likely_annuls_delay_slot_and_jalr_returns() {
    let mut m = rom(&[
        0x54000001,
        0x4c00_0000, // bnel zero,zero annuls unsupported delay slot
        0x3c08bfc0,
        0x3508001c,
        0x0100f809,
        0x24090007,
        13,
        0x03e00008,
        0x25290001,
    ]);
    m.run_until_break(9).unwrap();
    assert_eq!(m.regs[9], 8);
    assert_eq!(m.regs[31] as u32, RESET_VECTOR + 24);
}

#[test]
fn cop0_timer_interrupt_on_delay_slot_and_eret_replays_branch() {
    let mut m = rom(&[0x10000002, 0x240b002a, 0x4c00_0000, 13]);
    m.cop0.write(12, 0x1041_8001);
    m.cop0.write(11, 2);
    m.step().unwrap();
    m.step().unwrap();
    assert_eq!(m.pc(), 0xbfc0_0400);
    assert_eq!(m.cop0.read(14), RESET_VECTOR);
    assert_eq!(m.cop0.read(13), 0x8000_8000);
    m.cop0.write(11, 0);
    m.mem.rom[0x400..0x404].copy_from_slice(&0x42000018u32.to_le_bytes());
    m.step().unwrap();
    assert_eq!(m.pc(), RESET_VECTOR);
    m.run_until_break(3).unwrap();
    assert_eq!(m.regs[11], 42);
    assert_eq!(m.cop0.read(12) & 2, 0);
}

#[test]
fn rdram_sequence_can_be_restarted() {
    let mut io = io::Io::new();
    for _ in 0..2 {
        io.write(0x1000f430, 0x80210040).unwrap();
        io.write(0x1000f430, 0x80210000).unwrap();
        for id in [31, 31, 0] {
            assert_eq!(io.read(0x1000f440).unwrap(), id);
        }
    }
}

#[test]
fn intc_timer_requires_a_new_flag_edge_and_mask_toggles() {
    let mut m = rom(&[]);
    m.io.write(0x1000f010, 1 << 9).unwrap();
    m.io.write(0x10000020, 1).unwrap();
    m.io.write(0x10000010, 0x1c0).unwrap();
    for expected in [true, false, true] {
        m.tick_devices().unwrap();
        m.tick_devices().unwrap();
        assert_eq!(m.io.pending().0, expected);
        m.io.write(0x1000f000, 1 << 9).unwrap();
        if !expected {
            m.io.write(0x10000010, 0x5c0).unwrap();
        }
    }
    m.io.write(0x1000f010, 1 << 9).unwrap();
    assert_eq!(m.io.read(0x1000f010).unwrap(), 0);
}

#[test]
fn gif_dma_can_pause_and_signals_completion_once() {
    let mut m = rom(&[]);
    let packet = [
        0x0000_0000_0000_000e_1000_0000_0000_8004u128,
        6,
        1 << 64 | 0x332211,
        5 << 64,
        5 << 64 | 0x00100010,
    ];
    for (i, q) in packet.iter().enumerate() {
        m.mem.write(i as u32 * 16, &q.to_le_bytes()).unwrap();
    }
    for (reg, value) in [
        (0xe000, 1),
        (0xe010, 4 << 16),
        (0xa010, 0),
        (0xa020, 5),
        (0xf590, 1 << 16),
        (0xa000, 0x101),
    ] {
        m.io.write(0x10000000 + reg, value).unwrap();
    }
    m.tick_devices().unwrap();
    assert_eq!(m.io.read(0x1000a020).unwrap(), 5);
    m.io.write(0x1000f590, 0).unwrap();
    for _ in 0..5 {
        assert!(!m.io.pending().1);
        m.tick_devices().unwrap();
    }
    assert_eq!(&m.rgb()[..3], &[17, 34, 51]);
    assert_eq!(m.io.read(0x1000a010).unwrap(), 80);
    assert_eq!(m.io.read(0x1000a000).unwrap() & 256, 0);
    assert!(m.io.pending().1);
    m.io.write(0x1000e010, 4).unwrap();
    m.tick_devices().unwrap();
    assert!(!m.io.pending().1);
}

#[test]
fn tlb_indexed_write_probe_read_and_mapped_fetch() {
    let mut m = rom(&[
        0x42000002, 0x42000008, 0x42000001, // tlbwi, tlbp, tlbr
        0x3c084000, 0x2409002a, 0xad091000, 0x8d0a1000, 0x01000008, 0,
    ]);
    m.cop0.write(0, 3);
    m.cop0.write(10, 0x40000007);
    m.cop0.write(2, 0x86);
    m.cop0.write(3, 0xc6);
    m.mem.write(0x2000, &13u32.to_le_bytes()).unwrap();
    m.step().unwrap();
    m.cop0.write(0, 0);
    m.step().unwrap();
    assert_eq!(m.cop0.read(0), 3);
    m.cop0.write(2, 0);
    m.step().unwrap();
    assert_eq!(m.cop0.read(2), 0x86);
    m.run_until_break(7).unwrap();
    assert_eq!(m.regs[10], 42);
    assert_eq!(m.mem.read::<4>(0x3000).unwrap(), 42u32.to_le_bytes());
}

#[test]
fn tlb_asid_global_permissions_and_large_pages() {
    let mut tlb = tlb::Tlb::default();
    tlb.write(1, 0x6000, 0x40000007, [0x102, 0x200]).unwrap();
    assert_eq!(tlb.probe(0x40004007), 1);
    assert_eq!(tlb.probe(0x40004008), 0x80000000);
    assert_eq!(tlb.translate(0x40003123, 7, false).unwrap(), 0x7123);
    assert!(tlb.translate(0x40000000, 7, true).is_err());
    assert!(tlb.translate(0x40004000, 7, false).is_err());
    tlb.write(1, 0x6000, 0x40000007, [0x107, 0x207]).unwrap();
    assert_eq!(tlb.translate(0x40004123, 8, true).unwrap(), 0x8123);
    assert!(tlb.write(48, 0, 0, [0; 2]).is_err());
    assert!(tlb.write(0, 0x2000, 0, [0; 2]).is_err());
}

#[test]
fn unaligned_word_pairs_preserve_neighboring_bytes() {
    for offset in 0..4 {
        let mut m = rom(&[
            0x24080000 | offset,
            0x89090003,
            0x99090000, // lwl, lwr
            0xa909000b,
            0xb9090008, // swl, swr
            13,
        ]);
        let source = [0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe];
        m.mem.write(0, &source).unwrap();
        m.mem.write(8, &[255; 8]).unwrap();
        m.run_until_break(6).unwrap();
        let mut expected = [255; 8];
        let i = offset as usize;
        expected[i..i + 4].copy_from_slice(&source[i..i + 4]);
        assert_eq!(m.mem.read::<8>(8).unwrap(), expected);
    }
}

#[test]
fn both_cpus_run_rom_and_exchange_data_through_iop_ram() {
    let m = rom(&[
        0x40087800, 0, // mfc0 t0,PRid and load delay
        0x3108ff00, 0x11000007, 0, // IOP branches to word 11
        0x3c09bc00, 0x8d2a0010, 0x1140fffe, 0, // EE polls IOP RAM
        0x8d2b0014, 13, 0x2408002a, 0xac080010, 0x1000ffff, 0,
    ]);
    let mut dual = Machine::from_bios(&m.mem.rom).unwrap();
    dual.mem.write(0x14, &[1]).unwrap();
    dual.run_until_break(100).unwrap();
    assert_eq!(dual.regs[10], 42);
    assert_eq!(dual.regs[11], 0);
    assert_eq!(dual.mem.read::<1>(0x10).unwrap(), [0]);
}

#[test]
fn vif_fifos_have_independent_state_and_reset() {
    let mut io = io::Io::new();
    io.vif_fifo(0x10004000, 0x05000002_01000404).unwrap();
    assert_eq!(io.read(0x10003840).unwrap(), 0x404);
    assert_eq!(io.read(0x10003850).unwrap(), 2);
    assert_eq!(io.read(0x10003c40).unwrap(), 0);
    io.write(0x10003810, 1).unwrap();
    assert_eq!(io.read(0x10003840).unwrap(), 0);
    assert!(io.vif_fifo(0x10005000, 0xff000000).is_err());
}

#[test]
fn unaligned_doubleword_pairs_cover_all_offsets() {
    let source: [u8; 16] = std::array::from_fn(|i| i as u8 + 0x80);
    for i in 0..8 {
        let mut m = rom(&[
            0x24080000 | i,
            0x69090007,
            0x6d090000, // LDL/LDR
            0xb1090017,
            0xb5090010,
            13, // SDL/SDR
        ]);
        m.mem.write(0, &source).unwrap();
        m.run_until_break(6).unwrap();
        let mut expected = [0; 16];
        let offset = i as usize;
        expected[offset..offset + 8].copy_from_slice(&source[offset..offset + 8]);
        assert_eq!(m.mem.read::<16>(16).unwrap(), expected);
    }
}

#[test]
fn multiply_add_and_pack_both_accumulators() {
    let mut m = rom(&[
        0x2408ffff, 0x24090003, 0x71095000, 0x71095821, 0x70006030, 13,
    ]);
    m.lo = 1;
    m.run_until_break(6).unwrap();
    assert_eq!(m.regs[10] as u64, (-2i64) as u64);
    assert_eq!(m.regs[12], 0x00000002_fffffffd_ffffffff_fffffffe);
}

#[test]
fn sif_chain_waits_for_receiver_and_delivers_reply() {
    let mut m = rom(&[]);
    let io = &mut m.io;
    io.write(0x1000e000, 1).unwrap();
    io.write(0x1000e010, 0x60 << 16).unwrap();
    let data = [0x67; 16];
    // Two EE REF tags point at an IOP destination tag and its payload.
    for (p, tag) in [
        (0, 0x00000020_30000001u64),
        (16, 0x00000030_00000001),
        (32, 0x00000004_80000040),
    ] {
        m.mem.write(p, &tag.to_le_bytes()).unwrap();
    }
    m.mem.write(48, &data).unwrap();
    io.write(0x1000c400, 0x105).unwrap();
    assert_eq!(io.tick_sif(&mut m.mem, 0x8000).unwrap(), 0);
    assert_eq!(io.read(0x1000c430).unwrap(), 0);
    io.links[1].iop[2] = 0x01000700;
    assert_eq!(io.tick_sif(&mut m.mem, 0x8000).unwrap(), 0);
    assert_eq!(io.tick_sif(&mut m.mem, 0x8000).unwrap(), 8);
    assert_eq!(m.mem.read::<16>(0x1c000040).unwrap(), data);
    assert!(io.pending().1);
    io.write(0x1000e010, 64).unwrap();
    assert!(!io.pending().1);
    let tag = 0x00000080_90000001_00000004_80000040u128;
    m.mem.write(0x1c000000, &tag.to_le_bytes()).unwrap();
    io.links[0].iop[2] = 0x01000701;
    io.write(0x1000c000, 0x184).unwrap();
    assert_eq!(io.tick_sif(&mut m.mem, 0x800).unwrap(), 4);
    assert_eq!(m.mem.read::<16>(128).unwrap(), data);
    assert_eq!(io.read(0x1000c000).unwrap() & 0x100, 0);
    assert_eq!(io.read(0x1000e010).unwrap() & 0xffff, 32);
}

#[test]
fn gif_chain_accepts_tte_without_feeding_tag_words_to_path3() {
    let mut m = rom(&[]);
    // Upper tag data must not become a GIF packet ahead of FINISH.
    let chain = [
        (u128::MAX << 64) | 0x7000_0002,
        (14 << 64) | (1 << 60) | 0x8001,
        0x61 << 64,
    ];
    m.mem
        .write(0, chain.map(u128::to_le_bytes).as_flattened())
        .unwrap();
    m.io.write(0x1000_e000, 1).unwrap();
    m.io.write(0x1000_a000, 0x145).unwrap();
    for count in [2, 1, 0] {
        m.tick_devices().unwrap();
        assert_eq!(m.io.read(0x1000_a020).unwrap(), count);
        assert_eq!(m.io.read(0x1000_e010).unwrap() & 4 != 0, count == 0);
    }
    assert_eq!(m.io.read(0x1000_a000).unwrap(), 0x7000_0045);
    assert_ne!(m.gs.read(0x1200_1000, 4).unwrap() & 2, 0);
    assert!(m.io.write(0x1000_a000, 0x109).is_err());
}

#[test]
fn vif_chains_restore_nested_calls_and_skip_inline_payload_on_return() {
    let mut m = rom(&[]);
    m.io.write(0x1000_e000, 1).unwrap();
    for (at, tag) in [
        (0, (0x80u128 << 32) | 0x5000_0001), // CALL, then inline NOPs
        (0x20, (0x0700_1234 << 64) | 0x7000_0000), // END with MARK
        (0x80, (0x100 << 32) | 0x5000_0000),
        (0x90, 0x6000_0000), // RET
        (0x100, 0x6000_0000),
    ] {
        m.mem.write(at, &tag.to_le_bytes()).unwrap();
    }
    for base in [0x1000_8000, 0x1000_9000] {
        m.io.write(base, 0x145).unwrap();
    }
    for _ in 0..3 {
        m.tick_devices().unwrap();
    }
    let saved = m.save_state().unwrap();
    for base in [0x1000_8000, 0x1000_9000] {
        m.io.write(base + 0x40, 0).unwrap();
        m.io.write(base + 0x50, 0).unwrap();
    }
    m.load_state(&saved).unwrap();
    for base in [0x1000_8000, 0x1000_9000] {
        assert_eq!(m.io.read(base + 0x40).unwrap(), 0x20);
        assert_eq!(m.io.read(base + 0x50).unwrap(), 0x90);
    }
    for (next, depth) in [(0x90, 1), (0x20, 0), (0x30, 0)] {
        m.tick_devices().unwrap();
        for base in [0x1000_8000, 0x1000_9000] {
            assert_eq!(m.io.read(base + 0x30).unwrap(), next);
            assert_eq!(m.io.read(base).unwrap() >> 4 & 3, depth);
        }
    }
    assert_eq!(m.io.read(0x1000_3830).unwrap(), 0x1234);
    assert_eq!(m.io.read(0x1000_3c30).unwrap(), 0x1234);
}

#[test]
fn vif_masked_xyz_preserves_lanes_and_resumes_partial_row() {
    let mut m = rom(&[]);
    let feed = |m: &mut Machine, words: [u32; 4]| {
        let q = u128::from_le_bytes(
            words
                .map(u32::to_le_bytes)
                .as_flattened()
                .try_into()
                .unwrap(),
        );
        m.io.vif_fifo(0x1000_5000, q).unwrap();
    };
    feed(&mut m, [0x0100_0203, 0x3000_0000, 1, 2]);
    let saved = m.save_state().unwrap();
    m.load_state(&saved).unwrap();
    feed(&mut m, [3, 0x3f80_0000, 0x3100_0000, 8]);
    feed(&mut m, [9, 10, 11, 0x2000_0000]);
    assert_eq!(m.io.read(0x1000_3d30).unwrap(), 0x3f80_0000);
    assert_eq!(m.io.read(0x1000_3d50).unwrap(), 9);
    m.io.setup[1].data = vec![0xff; 16384];
    // First W comes from ROW. Second Y uses COL, Z remains protected.
    feed(&mut m, [0x0000_7840, 0x7803_03ff, 10, 20]);
    feed(&mut m, [30, 40, 50, 60]);
    feed(&mut m, [70, 80, 90, 0x0700_4321]);
    let data = &m.io.setup[1].data;
    for (index, expected) in [
        (1023, [10u32, 20, 30, 0x3f80_0000]),
        (0, [40, 9, u32::MAX, 0x3f80_0000]),
        (1, [u32::MAX; 4]),
        (2, [70, 80, 90, 0x3f80_0000]),
    ] {
        assert_eq!(
            &data[index * 16..index * 16 + 16],
            expected.map(u32::to_le_bytes).as_flattened()
        );
    }
    assert_eq!(m.io.read(0x1000_3c30).unwrap(), 0x4321);
}

#[test]
fn gif_chain_ref_and_end_issue_finish_before_dma_completion() {
    let mut m = rom(&[]);
    // REF points at the packet header. END contains FINISH and NOP inline.
    let chain = [
        (0x80u128 << 32) | 0x30000001,
        0x70000002,
        0x61 << 64,
        0x7f << 64,
    ];
    for (i, qword) in chain.iter().enumerate() {
        m.mem.write(i as u32 * 16, &qword.to_le_bytes()).unwrap();
    }
    m.mem
        .write(0x80, &0x000000000000000e1000000000008002u128.to_le_bytes())
        .unwrap();
    for (addr, value) in [(0xe000, 1), (0xe020, 4), (0xa030, 0), (0xa000, 0x105)] {
        m.io.write(0x10000000 + addr, value).unwrap();
    }
    for _ in 0..4 {
        m.tick_devices().unwrap();
    }
    assert_ne!(m.gs.read(0x12001000, 4).unwrap() & 2, 0);
    assert!(!m.io.dma_condition());
    m.tick_devices().unwrap();
    assert!(m.io.dma_condition());
    m.gs.write(0x12001000, 2, 4).unwrap();
    assert_eq!(m.gs.read(0x12001000, 4).unwrap() & 2, 0);
    m.io.write(0x1000a030, 0x2000000).unwrap();
    m.io.write(0x1000a000, 0x105).unwrap();
    assert!(m.tick_devices().is_err());
}

#[test]
fn ee_scalar_float_conversion_sign_count_and_trap() {
    let mut m = rom(&[
        0x46800060, // cvt.s.w f1,f0
        0x46010882, // mul.s f2,f1,f1
        0x460010e4, // cvt.w.s f3,f2
        0x71e01804, // plzcw v1,t7
        0x00000036, // tne zero,zero
        0x00000034, // teq zero,zero
    ]);
    m.regs[15] = 0xffff_ffff_0000_0200;
    m.fpu[0] = (-3i32) as u32;
    for _ in 0..6 {
        m.step().unwrap();
    }
    assert_eq!(m.fpu[3], 9);
    assert_eq!(m.regs[3], (31 << 32) | 21);
    assert_eq!(m.cop0.read(14), RESET_VECTOR + 20);
    assert_eq!(m.cop0.read(13) & 0x7c, 13 << 2);
}

#[test]
fn slices_yield_without_skipping_idle_fields_or_break() {
    let mut m = rom(&[0, 0, 13]);
    m.gs.field_ticks = gs::FIELD_TICKS - 2;
    assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
    assert_eq!(m.run_slice(20).unwrap(), SliceResult::Field);
    assert_eq!(m.drawn_fields(), 0);
    assert_eq!(m.pc(), RESET_VECTOR + 8);
    assert_eq!(m.run_slice(0).unwrap(), SliceResult::Yield);
    assert_eq!(m.run_slice(10).unwrap(), SliceResult::Break);
}

#[test]
fn gs_fog_and_filters_round_trip_and_load_older_states() {
    use std::io::{Read, Write};
    let mut m = rom(&[13]);
    let filters = [0x60, (16 << 32) | 0x41];
    m.gs.state.filter = filters;
    // Save mid-triangle with distinct vertex coefficients and a new FOG latch.
    for word in [
        (14u128 << 64) | (1 << 60) | 5,
        0x23,
        (0x3d << 64) | 0x030201,
        (4 << 64) | (10 << 56),
        (4 << 64) | (20 << 56) | 32,
        (10 << 64) | (77 << 56),
    ] {
        m.gs.push(word).unwrap();
    }
    let saved = m.save_state().unwrap();
    m.gs.state.filter = [0; 2];
    m.load_state(&saved).unwrap();
    assert_eq!(m.gs.state.filter, filters);

    assert_eq!(m.gs.state.fog_color, [1, 2, 3]);
    assert_eq!(m.gs.state.fog, 77);
    assert_eq!([m.gs.strip[0].fog, m.gs.strip[1].fog], [10, 20]);

    // Version 7 appends the two TEX1 registers to the v6 payload.
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(&saved[40..])
        .read_to_end(&mut raw)
        .unwrap();
    let suffix = bincode::Options::serialize(bincode::options(), &filters).unwrap();
    // No IOP in this fixture, so the v9 DSP suffix is None.
    let vif = bincode::Options::serialize(
        bincode::options(),
        &(
            [m.io.vif0.stack, m.io.vif1.stack],
            m.io.setup.each_ref().map(|s| &s.registers),
        ),
    )
    .unwrap();
    let v12 = raw.strip_suffix(vif.as_slice()).unwrap();
    let v11 = v12.strip_suffix(&[0][..]).unwrap();
    let v10 = v11.strip_suffix(&[0][..]).unwrap();
    let v9 = v10.strip_suffix(&[0, 0][..]).unwrap();
    let v8 = v9.strip_suffix(&[0][..]).unwrap();
    let v7 = v8.strip_suffix(&[1, 2, 3, 77, 10, 20][..]).unwrap();
    let v6 = v7.strip_suffix(suffix.as_slice()).unwrap();
    for (version, body, expected) in [
        (b"RVPS2STC", v12, filters),
        (b"RVPS2STB", v11, filters),
        (b"RVPS2STA", v10, filters),
        (b"RVPS2ST9", v9, filters),
        (b"RVPS2ST8", v8, filters),
        (b"RVPS2ST7", v7, filters),
        (b"RVPS2ST6", v6, [0; 2]),
    ] {
        let mut header = saved[..40].to_vec();
        header[..8].copy_from_slice(version);
        let mut stream = flate2::write::ZlibEncoder::new(header, flate2::Compression::fast());
        stream.write_all(body).unwrap();
        m.load_state(&stream.finish().unwrap()).unwrap();
        assert_eq!(m.gs.state.filter, expected);
        if matches!(
            version,
            b"RVPS2ST8" | b"RVPS2ST9" | b"RVPS2STA" | b"RVPS2STB" | b"RVPS2STC"
        ) {
            assert_eq!(m.gs.state.fog_color, [1, 2, 3]);
            assert_eq!(m.gs.state.fog, 77);
            continue;
        }
        assert_eq!(m.gs.state.fog_color, [0; 3]);
        assert_eq!(m.gs.state.fog, 0);
        assert!(m.gs.strip.iter().all(|v| v.fog == 0));
    }
}

#[test]
fn pad_snapshot_preserves_both_sticks_and_clicks() {
    let mut m = Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
    m.set_pad_stick(4000, -5000);
    m.set_pad_right_stick(-21000, 12000);
    m.set_pad_buttons(6);
    let saved = m.save_state().unwrap();
    m.set_pad_stick(0, 0);
    m.set_pad_right_stick(0, 0);
    m.set_pad_buttons(0);
    m.load_state(&saved).unwrap();
    let pad = &m.iop.as_ref().unwrap().sio2;
    assert_eq!(pad.stick, [4000, -5000]);
    assert_eq!(pad.right_stick, [-21000, 12000]);
    assert_eq!(pad.buttons, 6);
}

#[test]
fn pcm_auto_dma_snapshot_keeps_channels_and_timing() {
    let mut m = Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
    let io = m.iop.as_mut().unwrap();
    for p in [0x1f900788, 0x1f90078a, 0x1f900794, 0x1f900796] {
        io.sound.write(p, 0x3fff).unwrap();
    }
    io.sound.write(0x1f9005b0, 2).unwrap();
    io.sound.write(0x1f801504, 0x00100010).unwrap();
    io.sound.write(0x1f801500, 0x1ffff0).unwrap();
    assert!(io.sound.write(0x1f801508, 0x01000201).is_err());
    io.sound.write(0x1f801500, 0x2000).unwrap();
    io.sound.write(0x1f801508, 0x01000201).unwrap();
    m.mem.write(0x1c002000, &8192i16.to_le_bytes()).unwrap();
    m.mem.write(0x1c002200, &(-4096i16).to_le_bytes()).unwrap();
    for _ in 0..767 {
        assert!(!io.sound.tick(&m.mem).unwrap());
    }
    let data = m.save_state().unwrap();
    for _ in 0..2 {
        let io = m.iop.as_mut().unwrap();
        assert!(!io.sound.tick(&m.mem).unwrap());
        for _ in 1..255 * 768 {
            assert!(!io.sound.tick(&m.mem).unwrap());
        }
        assert!(io.sound.tick(&m.mem).unwrap());
        assert_eq!(io.sound.read(0x1f801508) & (1 << 24), 0);
        let mut samples = vec![];
        m.drain_audio(&mut samples);
        assert_eq!(samples.len(), 512);
        assert_eq!(&samples[..2], &[4095, -2048]);
        assert!(samples[2..].iter().all(|&s| s == 0));
        m.load_state(&data).unwrap();
    }
    m.set_audio_output_enabled(false);
    m.load_state(&data).unwrap();
    let io = m.iop.as_mut().unwrap();
    for _ in 0..255 * 768 {
        assert!(!io.sound.tick(&m.mem).unwrap());
    }
    assert!(io.sound.tick(&m.mem).unwrap());
    let mut samples = vec![123];
    m.drain_audio(&mut samples);
    assert!(samples.is_empty());
}

#[test]
fn snapshot_rejects_wrong_bios_and_bad_dimensions_without_mutation() {
    let mut m = rom(&[0, 13]);
    m.step().unwrap();
    let good = m.save_state().unwrap();
    let mut other = rom(&[13]);
    assert!(other.load_state(&good).is_err());
    let pc = m.pc();
    m.gs.width = 0;
    assert!(m.save_recovery_state().is_err());
    let bad = m.save_state().unwrap();
    m.gs.width = WIDTH;
    m.gs.pixels[0] = 123;
    for data in [&good[..good.len() / 2], &bad[..]] {
        assert!(m.load_state(data).is_err());
        assert_eq!(m.pc(), pc);
        assert_eq!(m.rgb()[0], 123);
    }
    m.load_state(&good).unwrap();
    assert_eq!(m.rgb()[0], 0);
    assert!(m.step().unwrap());
}

mod card_tests {
    use super::*;
    fn rpc(m: &mut Machine, cmd: u32, args: &[u32], name: &[u8]) -> i32 {
        let mut data = [0; 1056];
        for (word, arg) in data.as_chunks_mut::<4>().0.iter_mut().zip(args) {
            *word = arg.to_le_bytes();
        }
        data[20..20 + name.len()].copy_from_slice(name);
        m.mem.write(0x1c001000, &data).unwrap();
        let card = &mut m.iop.as_mut().unwrap().card;
        card.addr = 0x1000;
        card.len = data.len() as u32;
        card.command(&mut m.mem, cmd);
        card.result as i32
    }
    #[test]
    fn card_directory_search_rename_and_reopen() {
        let boot = || Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
        let mut m = boot();
        for dir in [b"SAVE-01", b"SAVE-02", b"SAVE-XX", b"OTHER01"] {
            assert_eq!(rpc(&mut m, 2, &[0, 0, 0x40], dir), 0);
        }
        assert_eq!(rpc(&mut m, 13, &[0, 0, 0, 1, 0x8000], b"SAVE-??"), 1);
        assert_eq!(&m.mem.ram[0x8020..0x8027], b"SAVE-01");
        assert_eq!(rpc(&mut m, 13, &[0, 0, 1, 8, 0x8000], b"SAVE-??"), 2);
        assert_eq!(&m.mem.ram[0x8020..0x8027], b"SAVE-02");
        assert_eq!(rpc(&mut m, 13, &[0, 0, 0, 8, 0x8000], b"S*E-0?"), 2);
        assert_eq!(rpc(&mut m, 12, &[0, 0, 0, 0, 0x9000], b"/SAVE-01"), 0);
        assert_eq!(&m.mem.ram[0x9000..0x9009], b"/SAVE-01\0");
        let state = m.save_state().unwrap();
        assert_eq!(rpc(&mut m, 12, &[0, 0, 0, 0, 0x9000], b".."), 0);
        assert_eq!(&m.mem.ram[0x9000..0x9002], b"/\0");
        m.load_state(&state).unwrap();
        assert_eq!(rpc(&mut m, 2, &[0, 0, 0x203], b"temp"), 0);
        assert_eq!(
            rpc(&mut m, 6, &[0, 0, 0, 0, 0, 4, 0, 0, 0x12345678], b""),
            4
        );
        assert_eq!(rpc(&mut m, 3, &[0], b""), 0);
        assert_eq!(rpc(&mut m, 0x12, &[0, 0], b"."), 1);
        m.mem.write(0x9020, b"../bad\0").unwrap();
        assert_eq!(rpc(&mut m, 14, &[0, 0, 0x10, 0, 0x9000], b"temp"), -5);
        m.mem.write(0x9020, b"data\0").unwrap();
        assert_eq!(rpc(&mut m, 14, &[0, 0, 0x10, 0, 0x9000], b"temp"), 0);
        let mut fresh = boot();
        fresh.import_card(&m.export_card().unwrap()).unwrap();
        for invalid in [
            "/SAVE-01/data/.",
            "/SAVE-01/data/",
            "/SAVE-01/missing/../data",
            "/SAVE-01/data/../data",
        ] {
            assert!(rpc(&mut fresh, 15, &[0, 0], invalid.as_bytes()) < 0);
        }
        assert!(!fresh.card_dirty());
        assert_eq!(rpc(&mut fresh, 2, &[0, 0, 1], b"/SAVE-01/data"), 0);
        assert_eq!(
            rpc(&mut fresh, 5, &[0, 0, 0, 4, 0, 0, 0x4000, 0x5000], b""),
            4
        );
        assert_eq!(&fresh.mem.ram[0x4000..0x4004], &0x12345678u32.to_le_bytes());
    }

    #[test]
    fn memory_card_rpc_round_trip_survives_reboot_and_rewind() {
        let boot = || Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
        let mut m = boot();
        let before = m.save_state().unwrap();
        let mut info = [0, 0, 0, 1, 1, 1, 0, 0x2000];
        assert_eq!(rpc(&mut m, 1, &info, b""), 0);
        assert_eq!(m.mem.ram[0x2000], 2);
        assert_eq!(m.mem.ram[0x2090], 1);
        info[1] = 1;
        assert_eq!(rpc(&mut m, 1, &info, b""), -12);
        assert_eq!(m.mem.ram[0x2000], 0);
        assert_eq!(rpc(&mut m, 2, &[0, 0, 0x203], b"../bad"), -5);
        assert_eq!(rpc(&mut m, 2, &[0, 0, 0x40], b"/SAVE"), 0);
        let path = b"/SAVE/data";
        assert_eq!(rpc(&mut m, 2, &[0, 0, 0x203], path), 0);
        let payload: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        m.mem.write(0x4000, &payload).unwrap();
        assert_eq!(rpc(&mut m, 6, &[0, 0, 0, 4096, 0, 0, 0x1fffff0], b""), -5);
        assert_eq!(rpc(&mut m, 6, &[0, 0, 0, 4096, 0, 0, 0x4000], b""), 4096);
        assert_eq!(rpc(&mut m, 3, &[0], b""), 0);
        assert!(m.card_dirty());
        let mut card = m.export_card().unwrap();
        // Resume an unchanged open writer, then replace the file and rewind.
        assert_eq!(rpc(&mut m, 2, &[0, 0, 3], path), 0);
        assert_eq!(rpc(&mut m, 4, &[0, 0, 0, 0, 16, 0], b""), 16);
        let writer = m.save_state().unwrap();
        m.load_state(&writer).unwrap();
        let write = [0, 0, 0, 8, 0, 0, 0x4000];
        assert_eq!(rpc(&mut m, 6, &write, b""), 8);
        assert_eq!(rpc(&mut m, 3, &[0], b""), 0);
        assert_eq!(rpc(&mut m, 15, &[0, 0], path), 0);
        assert_eq!(rpc(&mut m, 2, &[0, 0, 0x203], path), 0);
        assert_eq!(rpc(&mut m, 6, &write, b""), 8);
        assert_eq!(rpc(&mut m, 3, &[0], b""), 0);
        let replaced = m.export_card().unwrap();
        m.load_state(&writer).unwrap();
        assert_eq!(rpc(&mut m, 6, &write, b""), -5);
        assert_eq!(rpc(&mut m, 3, &[0], b""), 0);
        assert_eq!(m.export_card().unwrap(), replaced);
        m.import_card(&card).unwrap();
        assert_eq!(rpc(&mut m, 2, &[0, 0, 3], path), 0);
        assert_eq!(rpc(&mut m, 6, &write, b""), 8);
        assert_eq!(rpc(&mut m, 3, &[0], b""), 0);
        m.load_state(&before).unwrap();
        assert!(m.card_dirty());
        assert_eq!(m.export_card().unwrap(), card);
        let mut m = boot();
        m.import_card(&card).unwrap();
        assert!(!m.card_dirty());
        card[41] ^= 1;
        assert!(m.import_card(&card).is_err());
        assert_eq!(rpc(&mut m, 13, &[0, 0, 0, 4, 0x6000], b"/SAVE/*"), 1);
        assert_eq!(&m.mem.ram[0x6020..0x6024], b"data");
        assert_eq!(rpc(&mut m, 0x71, &[0, 0, 1], path), 0);
        assert_eq!(
            rpc(&mut m, 0x73, &[0, 0, 0, 4096, 0, 0, 0x4000, 0x2000], b""),
            4096
        );
        assert_eq!(&m.mem.ram[0x4000..0x5000], payload.as_slice());
        let opened = m.save_state().unwrap();
        assert_eq!(rpc(&mut m, 0x72, &[0], b""), 0);
        assert_eq!(rpc(&mut m, 15, &[0, 0], b"/SAVE"), -6);
        assert_eq!(rpc(&mut m, 15, &[0, 0], path), 0);
        assert_eq!(rpc(&mut m, 15, &[0, 0], b"/SAVE"), 0);
        m.load_state(&opened).unwrap();
        assert_eq!(rpc(&mut m, 4, &[0, 0, 0, 0, 0, 0], b""), -4);
        assert_eq!(rpc(&mut m, 3, &[0], b""), 0);
        assert_eq!(rpc(&mut m, 3, &[0], b""), -5);
    }
}

#[test]
fn cop2_branches_observe_idle_vu1_and_annul_only_untaken_likely_slots() {
    for (op, taken, annul) in [
        (0x4900_0009u32, true, false), // BC2F
        (0x4901_0009, false, false),   // BC2T
        (0x4902_0009, true, false),    // BC2FL
        (0x4903_0009, false, true),    // BC2TL
    ] {
        let pc = 0x0016_3898;
        let mut m = Machine::new(pc, vec![0; RAM_BYTES], vec![]);
        m.mem.write(pc, &op.to_le_bytes()).unwrap();
        m.mem.write(pc + 4, &0x2508_0001u32.to_le_bytes()).unwrap(); // addiu t0,t0,1
        m.mem.write(pc + 8, &13u32.to_le_bytes()).unwrap();
        m.mem.write(pc + 40, &13u32.to_le_bytes()).unwrap();
        assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
        assert_eq!(m.delay, !annul);
        assert_eq!(m.pc(), pc + if annul { 8 } else { 4 });
        if !annul {
            assert!(!m.step().unwrap());
        }
        assert_eq!(m.regs[8], u128::from(!annul));
        assert_eq!(m.pc(), pc + if taken { 40 } else { 8 });
        assert!(m.step().unwrap());
    }
    // No other rt values encode a COP2 branch.
    assert!(rom(&[0x4904_0009]).step().is_err());
}

#[test]
fn vu0_macro_transfers_share_vi_and_preserve_unmasked_lanes() {
    let mut m = rom(&[
        0x48c8_0800, // CTC2 t0,vi1
        0x4a22_0bfd, // VMFIR.w vf2,vi1
        0x4a43_13fc, // VMTIR vi3,vf2z
        0x4849_1800, // CFC2 t1,vi3
        0x4b5f_1bfd, // VMFIR.xz vf31,vi3
        0x4a60_13fc, // VMTIR vi0,vf2w
        0x4be0_0bfd, // VMFIR.xyzw vf0,vi1
        13,
    ]);
    m.regs[8] = 0x8000;
    m.vu0.write(2, 0x12345678_abcd4321_87654321_11111111);
    m.vu0.write(31, u128::MAX);
    m.vu0.mac = 0xa5;
    m.vu0.status = 0xc3;
    assert_eq!(m.run_until_break(8).unwrap(), 8);
    assert_eq!(m.vu0.read(2), 0xffff8000_abcd4321_87654321_11111111);
    assert_eq!(m.regs[9], 0x4321);
    assert_eq!(m.vu0.read(31), 0xffffffff_00004321_ffffffff_00004321);
    assert_eq!(m.io.setup[0].vu.vi[0], 0);
    assert_eq!(m.vu0.read(0), u128::from(1f32.to_bits()) << 96);
    assert_eq!((m.vu0.mac, m.vu0.status), (0xa5, 0xc3));
}

#[test]
fn vu0_quadwords_vector_math_and_masked_aliases_survive_restore() {
    let mut m = rom(&[
        0xd8810000, // lqc2 vf1,0(a0)
        0xd8820010, // lqc2 vf2,16(a0)
        0x4be208e8, // vadd.xyzw vf3,vf1,vf2
        0x4be2092a, // vmul.xyzw vf4,vf1,vf2
        0x4be2096c, // vsub.xyzw vf5,vf1,vf2
        0xf8a30000, 0xf8a40010, 0xf8a50020, 0x4b420868, // vadd.xz vf1,vf1,vf2
        0xd8800000, // write to constant register
        0xf8a00030, 13,
    ]);
    let vector = |values: [f32; 4]| values.map(f32::to_le_bytes).as_flattened().to_vec();
    m.regs[4] = 0x8000_1000;
    m.regs[5] = 0x7000_0000;
    m.mem.write(0x1000, &vector([1., -2., 3., 4.])).unwrap();
    m.mem.write(0x1010, &vector([5., 6., -7., 8.])).unwrap();
    for _ in 0..5 {
        m.step().unwrap();
    }
    let saved = m.save_state().unwrap();
    m.vu0 = Default::default();
    m.load_state(&saved).unwrap();
    m.run_until_break(8).unwrap();
    assert_eq!(&m.mem.scratch[..16], vector([6., 4., -4., 12.]));
    assert_eq!(&m.mem.scratch[16..32], vector([5., -12., -21., 32.]));
    assert_eq!(&m.mem.scratch[32..48], vector([-4., -8., 10., -4.]));
    assert_eq!(&m.mem.scratch[48..64], vector([0., 0., 0., 1.]));
    assert_eq!(
        m.vu0.read(1).to_le_bytes().as_slice(),
        vector([6., -2., -4., 4.])
    );
}

#[test]
fn scratch_dma_wraps_and_resumes_at_the_next_quadword() {
    let mut m = rom(&[13]);
    m.mem.ram[0..16].fill(5);
    m.mem.ram[16..32].fill(7);
    m.io.write(0x1000e000, 1).unwrap();
    for (base, addr) in [(0x1000d400, 0), (0x1000d000, 32)] {
        m.io.write(base + 0x10, addr).unwrap();
        m.io.write(base + 0x80, 0x3ff0).unwrap();
        m.io.write(base + 0x20, 2).unwrap();
        m.io.write(base, 0x100).unwrap();
        m.tick_devices().unwrap();
        assert_eq!(m.io.read(base + 0x80).unwrap(), 0);
        assert_eq!(m.io.read(base + 0x20).unwrap(), 1);
        let saved = m.save_state().unwrap();
        m.tick_devices().unwrap();
        m.load_state(&saved).unwrap();
        m.tick_devices().unwrap();
        assert_eq!(m.io.read(base).unwrap() & 0x100, 0);
        assert_eq!(m.io.read(base + 0x10).unwrap(), addr + 32);
    }
    assert_eq!(m.io.read(0x1000e010).unwrap() & 0x300, 0x300);
    assert_eq!(m.mem.ram[0..32], m.mem.ram[32..64]);
}

#[test]
fn vif1_fifo_tracks_reverse_readback_and_pads_the_last_word() {
    let mut m = rom(&[
        0x3c08_1000, // lui t0,0x1000
        0x8d09_3c00, // lw t1,VIF1_STAT
        0x790a_5000, // lq t2,VIF1_FIFO
        0x8d0b_3c00,
        0x790c_5000,
        0x8d0d_3c00,
        13,
    ]);
    m.io.write(0x1000_3c00, 1 << 23).unwrap();
    m.gs.write(0x1200_1040, 1, 8).unwrap();
    // Six PSMCT24 pixels occupy 24 bytes in VRAM but only 18 on the bus.
    let ad = |reg: u128, value: u64| (reg << 64) | u128::from(value);
    let tag = (14 << 64) | (1u128 << 60) | 3;
    m.gs.begin_slice();
    for word in [
        tag,
        ad(0x50, 1 << 48),
        ad(0x52, (1 << 32) | 6),
        ad(0x53, 0),
        (2 << 58) | 2,
        u128::from_le_bytes(std::array::from_fn(|i| i as u8)),
        u128::from_le_bytes(std::array::from_fn(|i| i as u8 + 16)),
        tag,
        ad(0x50, (1 << 24) | (1 << 16)),
        ad(0x52, (1 << 32) | 6),
        ad(0x53, 1),
    ] {
        m.gs.push(word).unwrap();
    }
    assert_eq!(m.run_slice(32).unwrap(), SliceResult::Break);
    assert_eq!(m.regs[9], 0x0280_0000);
    assert_eq!(
        m.regs[10].to_le_bytes(),
        [0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 16, 17, 18, 20]
    );
    assert_eq!(m.regs[11], 0x0180_0000);
    assert_eq!(m.regs[12], 0x1615);
    assert_eq!(m.regs[13], 0x0080_0000);
}

#[test]
fn reverse_vif1_dma_wraps_at_the_end_of_scratchpad() {
    let mut m = rom(&[13]);
    let ad = |reg: u128, value: u64| (reg << 64) | u128::from(value);
    let tag = (14 << 64) | (1u128 << 60) | 3;
    let buffer = (0x31 << 24) | (1 << 16);
    for word in [
        tag,
        ad(0x50, buffer << 32),
        ad(0x52, (1 << 32) | 8),
        ad(0x53, 0),
        (2 << 58) | 2,
        u128::from_le_bytes([1; 16]),
        u128::from_le_bytes([2; 16]),
        tag,
        ad(0x50, buffer),
        ad(0x52, (1 << 32) | 8),
        ad(0x53, 1),
    ] {
        m.gs.push(word).unwrap();
    }
    m.gs.write(0x1200_1040, 1, 8).unwrap();
    m.io.write(0x1000_3c00, 1 << 23).unwrap();
    m.io.write(0x1000_e000, 1).unwrap();
    m.io.write(0x1000_9010, 0x8000_3ff0).unwrap();
    m.io.write(0x1000_9020, 2).unwrap();
    m.io.write(0x1000_9000, 0x100).unwrap();
    m.tick_devices().unwrap();
    m.tick_devices().unwrap();
    assert_eq!(&m.mem.scratch[0x3ff0..], &[1; 16]);
    assert_eq!(&m.mem.scratch[..8], &[2; 8]);
    assert_eq!(&m.mem.scratch[8..16], &[0; 8]);
    assert_eq!(m.io.read(0x1000_9020).unwrap(), 0);
}

#[test]
fn vif1_direct_and_reverse_dma_read_back_drawn_pixels() {
    let mut m = rom(&[13]);
    let ad = |reg: u128, value: u64| (reg << 64) | u128::from(value);
    let packet = [
        0x50000009u128 << 96,
        (14 << 64) | (1 << 60) | 8,
        ad(0x4c, 1 << 16),
        ad(0, 6),
        ad(1, 0x80402010),
        ad(5, 0),
        ad(5, (16 << 16) | 64),
        ad(0x50, 1 << 16),
        ad(0x52, (1 << 32) | 4),
        ad(0x53, 1),
    ];
    for (i, q) in packet.iter().enumerate() {
        m.mem.write(i as u32 * 16, &q.to_le_bytes()).unwrap();
    }
    m.io.write(0x1000e000, 1).unwrap();
    m.io.write(0x10009020, packet.len() as u32).unwrap();
    m.io.write(0x10009000, 0x101).unwrap();
    for _ in packet {
        m.tick_devices().unwrap();
    }
    assert_eq!(m.io.read(0x10009000).unwrap(), 1);
    m.io.write(0x10009010, 0x2000).unwrap();
    m.io.write(0x10009020, 1).unwrap();
    m.io.write(0x10009000, 0x100).unwrap();
    m.tick_devices().unwrap();
    assert_eq!(m.io.read(0x10009020).unwrap(), 1);
    m.io.write(0x10003c00, 1 << 23).unwrap();
    m.gs.write(0x12001040, 1, 8).unwrap();
    m.tick_devices().unwrap();
    assert_eq!(
        &m.mem.ram[0x2000..0x2010],
        &[0x10, 0x20, 0x40, 0x80].repeat(4)
    );
    assert_eq!(m.io.read(0x10009020).unwrap(), 0);
}

#[test]
fn ee_fast_dispatch_preserves_register_widths_and_packed_aliases() {
    let mut m = idle_pair();
    let ops = [
        0x7022_1b89u32, // PCPYLD r3,r1,r2
        0x7022_2489,    // PAND r4,r1,r2
        0x7022_2808,    // PADDW r5,r1,r2
        0x7022_3588,    // PEXTLH r6,r1,r2
        0x7022_0e88,    // PEXTLB r1,r1,r2 (in place)
        0x7022_0008,    // PADDW r0,r1,r2
        0x2007_ffff,    // ADDI r7,r0,-1
        0x00e7_4020,    // ADD r8,r7,r7
        0x0007_487c,    // DSLL32 r9,r7,1
        0x0007_5078,    // DSLL r10,r7,1
        0xa107_0102,    // SB r7,258(r8) at 0x100
        0xa508_0104,    // SH r8,260(r8) at 0x102
        0x810b_0102,    // LB
        0x850c_0104,    // LH
        0x910d_0102,    // LBU
        0x9d0e_0102,    // LWU
        13,
    ];
    m.mem
        .write(0, ops.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    let a = 0xffff_ffff_1234_5678_0011_2233_4455_6677u128;
    let b = 0x0000_0001_0000_0001_8899_aabb_ccdd_eeffu128;
    m.regs[1] = a;
    m.regs[2] = b;
    m.regs[8] = 1 << 127;
    assert_eq!(m.run_slice(128).unwrap(), SliceResult::Break);
    assert_eq!(m.regs[0], 0);
    assert_eq!(m.regs[1], 0x0088_1199_22aa_33bb_44cc_55dd_66ee_77ff);
    assert_eq!(m.regs[3], 0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
    assert_eq!(m.regs[4], a & b);
    assert_eq!(m.regs[5], 0x0000_0000_1234_5679_88aa_ccee_1133_5576);
    assert_eq!(m.regs[6], 0x0011_8899_2233_aabb_4455_ccdd_6677_eeff);
    assert_eq!(m.regs[8], (1 << 127) | u128::from(u64::MAX - 1));
    assert_eq!(m.regs[9], 0xffff_fffe_0000_0000);
    assert_eq!(m.regs[10], u128::from(u64::MAX - 1));
    assert_eq!(m.regs[11], u128::from(u64::MAX));
    assert_eq!(m.regs[12], u128::from(u64::MAX - 1));
    assert_eq!(m.regs[13], 255);
    assert_eq!(m.regs[14], 0xfffe_00ff);
}

#[test]
fn packed_lanes_saturate_wrap_and_shift_across_quadwords() {
    let mut m = rom(&[
        0x70221c28, // padduw r3,r1,r2
        0x70222248, // psubb r4,r1,r2
        0x04b80002, // mtsab r5,2
        0x702236e8, // qfsrv r6,r1,r2
        0x70223e88, // pextlb r7,r1,r2
        0x70000c28, // padduw r1,r0,r0
        13,
    ]);
    let a = 0xffff_ffff_0000_0000_ff00_ff00_0000_0000u128;
    let b = 0x0000_0001_0000_0002_0101_0101_0000_0001u128;
    m.regs[1] = a;
    m.regs[2] = b;
    m.regs[5] = 3;
    m.run_until_break(7).unwrap();
    assert_eq!(m.regs[1], 0);
    assert_eq!(m.regs[3], 0xffff_ffff_0000_0002_ffff_ffff_0000_0001);
    assert_eq!(m.regs[4] as u64, 0xfeff_feff_0000_00ff);
    assert_eq!(m.regs[6], (a << 120) | (b >> 8));
    assert_eq!(m.regs[7], 0xff01_0001_ff01_0001_0000_0000_0000_0001);
}

#[test]
fn parallel_pack_rotate_and_signed_shifts_stay_inside_lanes() {
    let mut m = rom(&[
        0x70221cc8, // PPACW r3,r1,r2
        0x700227c9, // PROT3W r4,r2
        0x70022877, // PSRAH r5,r2,1
        0x7002307c, // PSLLW r6,r2,1
        13,
    ]);
    m.regs[1] = 0x00000004_00000003_00000002_00000001;
    m.regs[2] = 0x80000008_00000007_00000006_00008005;
    m.run_until_break(5).unwrap();
    assert_eq!(m.regs[3], 0x00000003_00000001_00000007_00008005);
    assert_eq!(m.regs[4], 0x80000008_00008005_00000007_00000006);
    assert_eq!(m.regs[5], 0xc0000004_00000003_00000003_0000c002);
    assert_eq!(m.regs[6], 0x00000010_0000000e_0000000c_0001000a);
}

#[test]
fn exchange_even_words_and_divide_both_integer_pipelines() {
    let mut m = rom(&[
        0x70021789, // PEXEW r2,r2
        0x70430349, // PDIVW r2,r3
        0x70001249, // PMFLO r2
        0x70002209, // PMFHI r4
        0x70000249, // PMFLO r0
        13,
    ]);
    m.regs[2] = 0xaabbccdd_00000011_55667788_fffffff3;
    m.regs[3] = 0x12345678_00000005_abcdef01_fffffffd;
    m.step().unwrap();
    assert_eq!(m.regs[2], 0xaabbccdd_fffffff3_55667788_00000011);
    m.run_until_break(5).unwrap();
    assert_eq!(m.regs[2], 0xffffffff_fffffffe_ffffffff_fffffffb);
    assert_eq!(m.regs[4], 0xffffffff_fffffffd_00000000_00000002);
    assert_eq!(m.regs[0], 0);
}

#[test]
fn parallel_division_handles_overflow_and_zero_divisors_per_lane() {
    let mut m = rom(&[
        0x70430349, // PDIVW r2,r3
        0x70002249, // PMFLO r4
        0x70002a09, // PMFHI r5
        0x70430369, // PDIVUW r2,r3
        0x70003249, // PMFLO r6
        0x70003a09, // PMFHI r7
        13,
    ]);
    m.regs[2] = 0x00000000_fffffff9_00000000_80000000;
    m.regs[3] = 0xffffffff;
    m.run_until_break(7).unwrap();
    assert_eq!(m.regs[4], 0x00000000_00000001_ffffffff_80000000);
    assert_eq!(m.regs[5], 0xffffffff_fffffff9_00000000_00000000);
    assert_eq!(m.regs[6], 0xffffffff_ffffffff_00000000_00000000);
    assert_eq!(m.regs[7], 0xffffffff_fffffff9_ffffffff_80000000);
}

#[test]
fn coprocessor_accumulators_and_pending_mask_survive_restore() {
    let mut m = rom(&[0x4602081a, 0x460208dc, 13]); // MULA.S, MADD.S
    m.fpu[1] = 2f32.to_bits();
    m.fpu[2] = 3f32.to_bits();
    m.step().unwrap();
    m.io.vif_fifo(0x10005000, 0x20000000_04000009_02000001_03000002)
        .unwrap();
    m.vu0.write(6, u128::from(2f32.to_bits()));
    m.vu0.write(5, u128::from(3f32.to_bits()));
    m.vu0.execute(0x4bc531bc).unwrap(); // VMULAx.xyz
    let saved = m.save_state().unwrap();
    m.io.write(0x10003c10, 1).unwrap();
    m.fpu_acc = 0;
    m.vu0 = Default::default();
    m.load_state(&saved).unwrap();
    m.run_until_break(2).unwrap();
    assert_eq!(m.fpu[3], 12f32.to_bits());
    assert_eq!(m.vu0.acc as u32, 6f32.to_bits());
    m.io.vif_fifo(0x10005000, 0xfedcba98).unwrap();
    assert_eq!(m.io.read(0x10003c70).unwrap(), 0xfedcba98);
    assert_eq!(m.io.read(0x10003c90).unwrap(), 9);
    assert_eq!(m.io.read(0x10003ca0).unwrap(), 2);
    assert_eq!(m.io.read(0x10003cb0).unwrap(), 1);
    m.io.write(0x10003c10, 1).unwrap();
    assert_eq!(m.io.read(0x10003c70).unwrap(), 0);
    assert!(m.io.write(0x10008000, 0x109).is_err());
}

#[test]
fn sound_ram_wraps_and_is_shared_across_dma_channels_and_restore() {
    let mut m = Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
    m.mem.iop_ram[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let sound = &mut m.iop.as_mut().unwrap().sound;
    sound.write(0x1f9001a8, 15).unwrap();
    sound.write(0x1f9001aa, 65534).unwrap();
    sound.write(0x1f8010c4, 0x10002).unwrap();
    sound.write(0x1f8010c8, 0x1000201).unwrap();
    assert_eq!(sound.transfer_dma(&mut m.mem).unwrap(), 1);
    assert_eq!(sound.read(0x1f9001aa), 2);
    let saved = m.save_state().unwrap();
    m.iop.as_mut().unwrap().sound = Default::default();
    m.load_state(&saved).unwrap();
    let sound = &mut m.iop.as_mut().unwrap().sound;
    sound.write(0x1f801500, 16).unwrap();
    sound.write(0x1f801504, 0x10001).unwrap();
    sound.write(0x1f801508, 0x1000200).unwrap();
    assert_eq!(sound.transfer_dma(&mut m.mem).unwrap(), 2);
    assert_eq!(sound.transfer_dma(&mut m.mem).unwrap(), 0);
    assert_eq!(&m.mem.iop_ram[16..20], &[5, 6, 7, 8]);
}

#[test]
fn page_zero_asid_zero_does_not_hit_an_empty_translation_cache() {
    let mut cp = cop0::Cop0::reset();
    cp.write(2, 0x82);
    cp.tlb_op(2).unwrap();
    assert_eq!(cp.translate(4, false).unwrap(), 0x2004);
    assert!(cp.translate(4, true).is_err());
    cp.write(2, 0xc6);
    cp.tlb_op(2).unwrap();
    assert_eq!(cp.translate(4, true).unwrap(), 0x3004);
    assert_eq!(cp.translate(4, false).unwrap(), 0x3004);
}

#[test]
fn page_cache_tracks_asid_store_permission_and_tlb_rewrites() {
    let mut cp = cop0::Cop0::reset();
    let addr = 0x4000_0123;
    cp.write(10, 0x4000_0007);
    assert_eq!(cp.translate(addr, false).unwrap(), addr);
    assert_eq!(cp.fetch_address(addr).unwrap(), addr);
    cp.write(2, 0x82);
    cp.tlb_op(2).unwrap();
    assert_eq!(cp.translate(addr, false).unwrap(), 0x2123);
    assert_eq!(cp.fetch_address(addr).unwrap(), 0x2123);
    assert_eq!(cp.translate(addr + 8, false).unwrap(), 0x212b);
    assert!(cp.translate(addr, true).is_err());
    cp.write(10, 0x4000_0008);
    assert_eq!(cp.translate(addr, false).unwrap(), addr);
    assert_eq!(cp.fetch_address(addr).unwrap(), addr);
    cp.write(10, 0x4000_0007);
    assert_eq!(cp.translate(addr, false).unwrap(), 0x2123);
    assert_eq!(cp.fetch_address(addr).unwrap(), 0x2123);
    cp.write(2, 0xc6);
    cp.tlb_op(2).unwrap();
    assert_eq!(cp.translate(addr, false).unwrap(), 0x3123);
    assert_eq!(cp.fetch_address(addr).unwrap(), 0x3123);
    assert_eq!(cp.translate(addr, true).unwrap(), 0x3123);
}

fn idle_pair() -> Machine {
    // The IOP jumps from the reset vector to a three-word idle loop in RAM.
    let mut m = Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
    m.mem.rom[..4].copy_from_slice(&0x00000008u32.to_le_bytes());
    m.mem.iop_ram[4..8].copy_from_slice(&0x08000000u32.to_le_bytes());
    m.pc = 0x8000_0000;
    m.next_pc = m.pc + 4;
    m.mem.ram[..4].copy_from_slice(&0x1000_ffffu32.to_le_bytes());
    m
}

#[test]
fn active_ee_preserves_iop_device_deadlines_and_mmio_order() {
    let setup = || {
        let mut m = idle_pair();
        m.mem.ram[..4].fill(0);
        let words = [
            0x3c08_1f80u32, // lui t0,0x1f80
            0x2409_0006,    // addiu t1,zero,6
            0xad09_14a8,    // sw t1,Timer5 target(t0)
            0x2409_0058,    // enable target IRQ with repeat and reset
            0xad09_14a4,    // sw t1,Timer5 mode(t0)
            0xad00_14a0,    // sw zero,Timer5 count(t0)
            0x254a_0001,    // addiu t2,t2,1
            0x8d0b_14a0,    // lw t3,Timer5 count(t0)
            0x256c_0001,    // addiu t4,t3,1 (load delay)
            0xac0b_0100,    // sw t3,256(zero)
            0x0800_0006,    // j 24
            0xac0c_0104,    // sw t4,260(zero)
        ];
        m.mem.iop_ram[..words.len() * 4]
            .copy_from_slice(words.map(u32::to_le_bytes).as_flattened());
        m.iop.as_mut().unwrap().timer4 = [0, 0x2058, 51, 0];
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    for ticks in [17, 54, 22, 6145, 13_011] {
        assert_eq!(fast.run_quiet(ticks).unwrap(), (ticks, false));
        for _ in 0..ticks {
            assert!(!reference.step().unwrap());
        }
        assert_eq!(fast.phase, reference.phase);
        assert_eq!(
            fast.iop.as_ref().unwrap().timer4,
            reference.iop.as_ref().unwrap().timer4
        );
        assert_eq!(fast.mem.iop_ram[256..264], reference.mem.iop_ram[256..264]);
    }
    assert_ne!(fast.mem.iop_ram[256..264], [0; 8]);
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
}

#[test]
fn failing_iop_instruction_retires_deferred_device_ticks() {
    let mut m = idle_pair();
    m.mem.ram[..4].fill(0);
    m.mem.iop_ram[..12].fill(0);
    m.mem.iop_ram[12..16].copy_from_slice(&0x8c08_0001u32.to_le_bytes()); // unaligned LW
    let error = m.run_quiet(80).unwrap_err();
    assert!(error.contains("unaligned"), "{error}");
    // Reset jump and delay slot, three NOPs, then the faulting load.
    assert_eq!(m.iop.as_ref().unwrap().timer4[0], 6);
}

#[test]
fn card_reply_replaces_cached_ee_code_and_idle_branches_before_fetch() {
    for idle in [false, true] {
        let setup = || {
            let mut m = idle_pair();
            // The third IOP tick (EE instruction 18) reads card information
            // directly into EE RAM. The reply clears bytes 8..64.
            let code = [0x3c08_1f81u32, 0x2409_0078, 0xad09_8408];
            m.mem.rom[..12].copy_from_slice(code.map(u32::to_le_bytes).as_flattened());
            let card = &mut m.iop.as_mut().unwrap().card;
            card.addr = 0x200;
            card.len = 32;
            m.mem.iop_ram[0x21c..0x220].copy_from_slice(&0x13cu32.to_le_bytes());
            m.phase = 6;
            m.pc = if idle { 0x8000_0148 } else { 0x8000_0104 };
            m.next_pc = m.pc + 4;
            let op = if idle { 0x1000_ffffu32 } else { 13 }; // self-branch or BREAK
            m.mem.write(0x148, &op.to_le_bytes()).unwrap();
            m
        };
        let (mut fast, mut reference) = (setup(), setup());
        let budget = if idle {
            // A card reply must also stop a worker before the original
            // idle limit, even when GS commands are being submitted.
            fast.set_double_resolution(false).unwrap();
            fast.gs.begin_slice();
            for m in [&mut fast, &mut reference] {
                m.gs.push((14u128 << 64) | (1 << 60) | 1).unwrap();
                m.gs.push(0x61 << 64).unwrap();
            }
            assert!(fast.gs.has_pending_gif());
            POLL_TICKS
        } else {
            64
        };
        for _ in 0..budget {
            assert!(!reference.step().unwrap());
        }
        assert_eq!(fast.run_slice(budget).unwrap(), SliceResult::Yield);
        assert_eq!(fast.pc, reference.pc);
        assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
    }
}

#[test]
fn active_ee_batches_preserve_partial_iop_loops_and_device_ticks() {
    let setup = || {
        let mut m = idle_pair();
        m.mem.ram[..4].fill(0);
        m.iop.as_mut().unwrap().timer4 = [0, 0x2058, 51, 0];
        // Enter the RAM loop from the reset vector, just before its first tick.
        for _ in 0..23 {
            assert!(!m.step().unwrap());
        }
        assert_eq!(
            m.iop
                .as_mut()
                .unwrap()
                .idle_ticks(&m.mem, 40, &mut Default::default()),
            40
        );
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    // Split the loop after NOP, J and the branch delay slot. Include a
    // nonzero phase, timer compare and audio sample boundaries.
    for budget in [1, 8, 8, 32, 51, 309, 6145, 17013] {
        assert_eq!(fast.run_quiet(budget).unwrap(), (budget, false));
        for _ in 0..budget {
            assert!(!reference.step().unwrap());
        }
        assert_eq!(fast.iop_pc(), reference.iop_pc());
        assert_eq!(fast.phase, reference.phase);
        assert_eq!(
            fast.iop.as_ref().unwrap().timer4,
            reference.iop.as_ref().unwrap().timer4
        );
        assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
    }
}

#[test]
fn active_ee_write_replaces_iop_delay_slot_before_next_tick() {
    let setup = || {
        let mut m = idle_pair();
        m.mem.ram[..4].fill(0);
        m.regs[8] = 0xbc00_0000;
        m.regs[9] = 0xac00_0004; // sw zero,4(zero) removes the IOP jump
        // On tick 32 the IOP has just executed J. Its delay slot is next.
        m.mem.write(31 * 4, &0xad09_0008u32.to_le_bytes()).unwrap();
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    assert_eq!(fast.run_slice(160).unwrap(), SliceResult::Yield);
    for _ in 0..160 {
        assert!(!reference.step().unwrap());
    }
    assert_eq!(&fast.mem.iop_ram[4..8], &[0; 4]);
    assert!(fast.iop_pc().unwrap() > 8);
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
}

#[test]
fn ee_instruction_cache_observes_aliased_stores_and_unaligned_targets() {
    for op in [0xad09_0004u32, 0xa109_0004, 0xa509_0004, 0xb909_0004] {
        let mut m = rom(&[]);
        m.pc = 0x8000_0000;
        m.next_pc = m.pc + 4;
        m.regs[8] = 0xa000_0000;
        m.regs[9] = 13; // BREAK replaces the next NOP in the same line
        m.mem.write(0, &op.to_le_bytes()).unwrap();
        assert_eq!(m.run_slice(64).unwrap(), SliceResult::Break);
        assert_eq!(m.cop0.read(9), 2);
    }
    let mut m = rom(&[]);
    m.pc = 0;
    m.next_pc = 4;
    m.regs[8] = 9;
    m.mem.write(0, &0x0100_0008u32.to_le_bytes()).unwrap(); // jr t0
    assert!(
        m.run_slice(64)
            .unwrap_err()
            .contains("unaligned instruction fetch")
    );
    assert_eq!(m.pc(), 9);
}

#[test]
fn ee_user_branch_fetches_target_after_delay_slot_alias_store() {
    let mut m = rom(&[]);
    m.pc = 0x0010_0000;
    m.next_pc = m.pc + 4;
    m.regs[8] = 0xa010_0000;
    m.regs[9] = 13; // BREAK
    let code = [
        0x1000_0003u32, // branch to +16
        0xad09_0010,    // replace the target through an uncached alias
        0x240a_dead,
        0,
        0x240b_0001,
        13,
    ];
    m.mem
        .write(m.pc, code.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    assert_eq!(m.run_quiet(8).unwrap(), (3, true));
    assert_eq!(m.pc, 0x0010_0014);
    assert_eq!(m.regs[10], 0);
    assert_eq!(m.regs[11], 0);
}

#[test]
fn ee_blocks_match_step_across_page_delay_and_budget_boundaries() {
    let setup = || {
        let mut m = rom(&[]);
        m.pc = 0x8000_0ff0;
        m.next_pc = m.pc + 4;
        let code = [
            0x2408_0003u32, // t0 = 3
            0x2508_ffff,    // --t0
            0x1500_fffe,    // bnez t0, -2
            0x2529_0001,    // delay slot at the end of the page
            0x5500_0001,    // bnel t0, zero: annul the next instruction
            0x2529_0100,
            0x2529_0010,
            13,
        ];
        m.mem
            .write(0xff0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m
    };
    for budget in [1, 3, 4, 6, 10, 11, 13] {
        let (mut fast, mut reference) = (setup(), setup());
        let mut stopped = false;
        for _ in 0..budget {
            stopped = reference.step().unwrap();
        }
        assert_eq!(fast.run_quiet(budget).unwrap(), (budget, stopped));
        assert_eq!(fast.pc, reference.pc);
        assert_eq!(fast.next_pc, reference.next_pc);
        assert_eq!(fast.delay, reference.delay);
        assert_eq!(fast.regs, reference.regs);
        assert_eq!(fast.cop0.read(9), reference.cop0.read(9));
    }
}

#[test]
fn ee_block_preserves_coprocessor_transfers_and_likely_delay_slots() {
    let mut m = rom(&[]);
    m.pc = 0x8000_0000;
    m.next_pc = m.pc + 4;
    m.regs[8] = (91 << 64) | u128::from(1.5f32.to_bits());
    let code = [
        0x4488_0800u32, // MTC1 t0,f1
        0x4601_0880,    // ADD.S f2,f1,f1
        0x4602_0834,    // C.LT.S f1,f2
        0x4501_0002,    // BC1T +2
        0x4409_1000,    // MFC1 t1,f2 in delay slot
        0x2409_ffff,    // skipped
        0x48a8_1800,    // QMTC2 t0,vf3
        0x482a_1800,    // QMFC2 t2,vf3
        0x4502_0001,    // BC1FL +1, annul the delay slot
        0x240a_0000,
        0x240b_fffc, // t3 = -4
        0x0570_0002, // BLTZAL t3,+2
        0x000b_6043, // SRA t4,t3,1 in delay slot
        0x240c_0000, // skipped
        13,
    ];
    m.mem
        .write(0, code.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    assert_eq!(m.run_quiet(4).unwrap(), (4, false));
    assert!(m.delay);
    assert_eq!(m.run_quiet(12).unwrap(), (8, true));
    assert_eq!(m.regs[9], u128::from(3.0f32.to_bits()));
    assert_eq!(m.regs[10], m.regs[8]);
    assert_eq!(m.regs[12], u128::from((-2i64) as u64));
    assert_eq!(m.regs[31], u128::from(0x8000_0034u32 as i32 as u64));
}

#[test]
fn ee_block_crosses_from_ram_to_scratchpad_with_nop_delay() {
    let mut m = rom(&[]);
    m.pc = 0x8000_0000;
    m.next_pc = m.pc + 4;
    m.regs[4] = 0x7000_0000;
    m.regs[5] = 31;
    m.regs[6] = 1;
    m.regs[7] = 7 << 64;
    let ram = [
        0x00a6_3804u32, // SLLV a3,a2,a1
        0x00e0_402a,    // SLT t0,a3,zero
        0x9489_0020,    // LHU t1,32(a0)
        0x0000_000f,    // SYNC
        0x0080_0008,    // JR a0
        0,
    ];
    m.mem
        .write(0, ram.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    m.mem
        .write(0x7000_0000, &0x2529_0001u32.to_le_bytes())
        .unwrap();
    m.mem.write(0x7000_0020, &0xffffu16.to_le_bytes()).unwrap();
    assert_eq!(m.run_quiet(5).unwrap(), (5, false));
    assert!(m.delay);
    assert_eq!(m.regs[7], (7 << 64) | 0xffff_ffff_8000_0000);
    assert_eq!(m.regs[8], 1);
    assert_eq!(m.regs[9], 65535);
    assert_eq!(m.run_quiet(2).unwrap(), (2, false));
    assert_eq!(m.pc, 0x7000_0004);
    assert_eq!(m.regs[9], 65536);
    assert!(!m.delay);
}

#[test]
fn ee_block_fault_reports_the_failing_instruction() {
    let mut m = rom(&[]);
    m.pc = 0x8000_0000;
    m.next_pc = m.pc + 4;
    m.mem.write(12, &0x8c08_0001u32.to_le_bytes()).unwrap(); // unaligned LW
    let error = m.run_quiet(32).unwrap_err();
    assert!(error.contains("EE at 0x8000000c"), "{error}");
    assert_eq!(m.pc, 0x8000_0010);
}

#[test]
fn ee_batch_syscall_in_delay_slot_preserves_branch_pc() {
    let mut m = rom(&[]);
    m.pc = 0x8000_0000;
    m.next_pc = m.pc + 4;
    m.cop0.write(12, 0x1040_0001);
    // ADDIU, unconditional BEQ, SYSCALL in its delay slot.
    let program = [0x2408_0001u32, 0x1000_0004, 0x0000_000c];
    m.mem
        .write(0, program.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    assert_eq!(m.run_quiet(3).unwrap(), (3, false));
    assert_eq!(m.pc(), 0xbfc0_0380);
    assert_eq!(m.cop0.read(14), 0x8000_0004);
    assert_ne!(m.cop0.read(13) & (1 << 31), 0);
}

#[test]
fn ee_instruction_cache_refills_on_page_boundary_and_tlb_write() {
    let mut m = rom(&[]);
    m.pc = 0x4000_0ffc;
    m.next_pc = m.pc + 4;
    m.cop0.write(10, 0x4000_0007);
    m.cop0.write(2, 0x82); // even page -> 0x2000
    m.cop0.write(3, 0x142); // odd page -> 0x5000
    m.cop0.tlb_op(2).unwrap();
    m.cop0.write(3, 0x182); // remap odd page to 0x6000 on TLBWI
    m.mem.write(0x2ffc, &0x2408_002au32.to_le_bytes()).unwrap();
    m.mem.write(0x5000, &0x4200_0002u32.to_le_bytes()).unwrap();
    m.mem.write(0x5004, &0x2408_0000u32.to_le_bytes()).unwrap();
    m.mem.write(0x6004, &13u32.to_le_bytes()).unwrap();
    assert_eq!(m.run_slice(64).unwrap(), SliceResult::Break);
    assert_eq!(m.cop0.read(9), 3);
    assert_eq!(m.regs[8], 42);
}

#[test]
fn running_batch_matches_single_steps_on_clock_reads_writes_and_break() {
    let setup = || {
        let mut m = idle_pair();
        m.pc = 0;
        m.next_pc = 4;
        m.phase = 5;
        m.gs.field_ticks = gs::BLANK_END - 96;
        m.io.write(0x1000_0010, 0x80).unwrap();
        m.cop0.write(25, 0x8000_0022);
        let mut code = [0u32; 129];
        code[0] = 0x3c08_1000; // lui t0,0x1000
        code[9] = 0x8d09_0000; // lw t1,Timer0(t0)
        code[17] = 0x400a_4800; // mfc0 t2,Count
        code[18] = 0xad0a_0000; // sw t2,Timer0(t0)
        code[26] = 0x8d0b_0000; // lw t3,Timer0(t0)
        code[28] = 0x4089_4800; // mtc0 t1,Count
        code[43] = 0x400c_4800; // mfc0 t4,Count
        code[128] = 13;
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    assert_eq!(fast.run_slice(500).unwrap(), SliceResult::Break);
    assert_eq!(reference.run_until_break(500).unwrap(), 129);
    assert_eq!(&fast.regs[9..13], &[5, 18, 22, 20]);
    assert_eq!(fast.cop0.counters, reference.cop0.counters);
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
}

#[test]
fn kernel_batch_observes_ram_aliases_and_stops_at_idle_loop() {
    let setup = || {
        let mut m = idle_pair();
        // Access the last aligned doubleword through both kernel aliases.
        m.regs[8] = 0x8200_0000;
        m.regs[9] = 0xa200_0000;
        m.regs[10] = 0x8877_6655_4433_2211;
        let code = [
            0xfd0a_fff8u32, // sd t2,-8(t0)
            0x912b_ffff,    // lbu t3,-1(t1)
            0xa12a_ffff,    // sb t2,-1(t1)
            0x950c_fffe,    // lhu t4,-2(t0)
            0xa50a_fffe,    // sh t2,-2(t0)
            0x9d2d_fffc,    // lwu t5,-4(t1)
            0xad2a_fffc,    // sw t2,-4(t1)
            0xdd0e_fff8,    // ld t6,-8(t0)
            0x1000_ffff,    // branch to self
            0,
        ];
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    assert_eq!(fast.run_quiet(64).unwrap(), (10, false));
    assert_eq!(
        &fast.regs[11..15],
        &[0x88, 0x1177, 0x2211_6655, 0x4433_2211_4433_2211]
    );
    assert_eq!(fast.run_slice(200).unwrap(), SliceResult::Yield);
    for _ in 0..210 {
        assert!(!reference.step().unwrap());
    }
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
}

#[test]
fn running_batch_stops_before_dma_replaces_the_next_instruction() {
    let mut m = rom(&[]);
    // Keep the DMA trigger and the instruction it replaces in one cache line.
    m.pc = 4;
    m.next_pc = 8;
    m.io.write(0x1000_e000, 1).unwrap();
    m.io.write(0x1000_d010, 16).unwrap();
    m.io.write(0x1000_d020, 1).unwrap();
    m.mem.scratch[4..8].copy_from_slice(&13u32.to_le_bytes());
    let code = [
        0x3c08_1000u32, // lui t0,0x1000
        0x3508_d000,    // ori t0,t0,0xd000
        0x2409_0100,    // addiu t1,zero,0x100
        0xad09_0000,    // sw t1,CHCR(t0)
        0x240a_0001,    // replaced by BREAK
    ];
    m.mem
        .write(4, code.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    assert_eq!(m.run_slice(128).unwrap(), SliceResult::Break);
    assert_eq!(m.cop0.read(9), 5);
    assert_eq!(m.regs[10], 0);
}

#[test]
fn running_batch_delivers_compare_interrupt_in_branch_delay_slot() {
    let mut m = rom(&[]);
    m.pc = 0;
    m.next_pc = 4;
    m.cop0.write(12, 0x1041_8001);
    m.cop0.write(11, 100);
    m.mem.write(392, &0x1000_0004u32.to_le_bytes()).unwrap();
    assert_eq!(m.run_slice(100).unwrap(), SliceResult::Yield);
    assert_eq!(m.pc(), 0xbfc0_0400);
    assert_eq!(m.cop0.read(14), 392);
    assert_ne!(m.cop0.read(13) & (1 << 31), 0);
}

#[test]
fn running_batch_stops_when_iop_arms_sif_dma() {
    let mut m = idle_pair();
    m.pc = 0;
    m.next_pc = 4;
    m.mem.ram[..4].fill(0);
    m.io.write(0x1000_e000, 1).unwrap();
    m.io.write(0x1000_e010, 32 << 16).unwrap();
    m.io.write(0x1000_c000, 0x104).unwrap();
    m.cop0.write(12, 0x1041_0801);
    // The IOP arms SIF0 on its eighth instruction. DMA completes on
    // its next tick, just before the EE would execute instruction 72.
    let code = [
        0x3c08_1f80u32, // lui t0,0x1f80
        0x2409_0001,
        0xad09_1578, // enable DMA
        0x2409_0800,
        0xad09_1570, // enable SIF0
        0x3c09_0100,
        0x3529_0701,
        0xad09_1528, // start SIF0
    ];
    m.mem.rom[..32].copy_from_slice(code.map(u32::to_le_bytes).as_flattened());
    let tag = 0x00000400_70000001_00000004_80000040u128;
    m.mem.write(0x1c000000, &tag.to_le_bytes()).unwrap();
    m.mem.write(0x1c000040, &[42; 16]).unwrap();
    assert_eq!(m.run_slice(72).unwrap(), SliceResult::Yield);
    assert_eq!(m.mem.read::<16>(0x400).unwrap(), [42; 16]);
    assert_eq!(m.pc(), 0xbfc0_0400);
    assert_eq!(m.cop0.read(14), 71 * 4);
}

#[test]
fn vector_mac_masks_negative_zero_and_wait_preserves_flags() {
    let mut vu = vu0::Vu0::default();
    vu.write(1, 0xbf800000_00000000_3f800000_80000000);
    for mask in 0..16 {
        // VMULw vf2,vf1,vf0 multiplies each selected lane by 1.
        vu.execute((mask << 21) | (1 << 11) | (2 << 6) | 0x1b)
            .unwrap();
        let expected = 0x9a & (mask as u16 * 0x11);
        assert_eq!(vu.mac, expected);
        let state = (vu.control(), vu.status, vu.read(2));
        for op in [0x2ff, 0x3bf] {
            vu.execute(op).unwrap();
            assert_eq!((vu.control(), vu.status, vu.read(2)), state);
        }
    }
}

#[test]
fn active_iop_batches_match_steps_across_timer_reads_and_delayed_loads() {
    let setup = || {
        let mut m = idle_pair();
        let words = [
            0x3c08_1f80u32, // lui t0,0x1f80
            0x8d09_14a0,    // lw t1,Timer5(t0)
            0x254a_0001,    // addiu t2,t2,1
            0xac09_0100,    // sw t1,256(zero)
            0x8c0b_0100,    // lw t3,256(zero)
            0x256c_0001,    // addiu t4,t3,1 (previous t3)
            0x0800_0001,    // j 4
            0x256d_0001,    // addiu t5,t3,1 (new t3)
        ];
        m.mem.iop_ram[..32].copy_from_slice(words.map(u32::to_le_bytes).as_flattened());
        m.iop.as_mut().unwrap().timer4 = [0, 0x2058, 51, 0];
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    for budget in [101, 6123, 35009] {
        assert_eq!(fast.run_slice(budget).unwrap(), SliceResult::Yield);
        for _ in 0..budget {
            assert!(!reference.step().unwrap());
        }
    }
    assert_ne!(fast.mem.iop_ram[256..260], [0; 4]);
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
}

#[test]
fn idle_batch_matches_single_steps_across_timers_audio_and_blanking() {
    let setup = || {
        let mut m = idle_pair();
        m.phase = 3;
        m.cop0.write(6, 37);
        m.cop0.write(9, u32::MAX - 101);
        m.cop0.write(11, 2047);
        m.cop0.write(25, 0x8000_0022);
        m.gs.field_ticks = gs::BLANK_END - 97;
        m.io.write(0x1000_0000, 65510).unwrap();
        m.io.write(0x1000_0020, 1000).unwrap();
        m.io.write(0x1000_0010, 0x3c0).unwrap();
        m.io.write(0x1000_0810, 0x81).unwrap();
        m.iop.as_mut().unwrap().timer4 = [0, 0x2058, 51, 0];
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    assert_eq!(fast.skip_idle(400).unwrap(), (51, false));
    for _ in 0..51 {
        reference.step().unwrap();
    }
    for n in [1, 32, 59, 7001, 16000, 350000] {
        assert_eq!(fast.run_slice(n).unwrap(), SliceResult::Yield);
        for _ in 0..n {
            assert!(!reference.step().unwrap());
        }
    }
    for m in [&mut fast, &mut reference] {
        m.gs.field_ticks = gs::FIELD_TICKS - 501;
    }
    assert_eq!(fast.run_slice(1000).unwrap(), SliceResult::Field);
    for _ in 0..501 {
        reference.step().unwrap();
    }
    let (mut a, mut b) = (vec![], vec![]);
    fast.drain_audio(&mut a);
    reference.drain_audio(&mut b);
    assert!(!a.is_empty());
    assert_eq!(a, b);
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
}

#[test]
fn idle_iop_with_pending_gif_matches_serial_execution_through_field_end() {
    let (mut fast, mut reference) = (idle_pair(), idle_pair());
    fast.set_double_resolution(false).unwrap();
    for m in [&mut fast, &mut reference] {
        m.phase = 5;
        m.gs.field_ticks = gs::FIELD_TICKS - 100001;
        m.gs.begin_slice();
        m.gs.push((14u128 << 64) | (1 << 60) | 1).unwrap();
        m.gs.push(0x61 << 64).unwrap();
    }
    assert!(fast.gs.has_pending_gif());
    assert_eq!(fast.skip_idle(100001).unwrap(), (100000, false));
    assert!(!fast.gs.has_pending_gif());
    fast.step().unwrap();
    for _ in 0..100001 {
        reference.step().unwrap();
    }
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
}

#[test]
fn idle_batch_preserves_delay_slot_interrupt_and_dma_replacing_code() {
    let mut m = idle_pair();
    m.cop0.write(12, 0x1041_8001);
    m.cop0.write(11, 200);
    m.run_slice(200).unwrap();
    assert_eq!(m.pc(), 0xbfc0_0400);
    assert_eq!(m.cop0.read(14), 0x8000_0000);
    assert_ne!(m.cop0.read(13) & (1 << 31), 0);

    let mut m = idle_pair();
    m.mem.scratch[..4].copy_from_slice(&13u32.to_le_bytes());
    m.io.write(0x1000_e000, 1).unwrap();
    m.io.write(0x1000_d020, 1).unwrap();
    m.io.write(0x1000_d000, 0x100).unwrap();
    assert_eq!(m.run_slice(1024).unwrap(), SliceResult::Break);
    assert_eq!(m.cop0.read(9), 1);
}

#[test]
fn ipu_idec_chained_input_split_output_and_restore() {
    // One intra macroblock, six neutral DC deltas, table-zero EOB and a start code.
    let bits = "1".to_owned() + &"10010".repeat(4) + &"0010".repeat(2);
    let mut block = [0u8; 16];
    for (i, b) in bits.bytes().enumerate() {
        block[i / 8] |= (b - b'0') << (7 - i % 8);
    }
    block[4..8].copy_from_slice(&[0, 0, 1, 0xb0]);
    let mut m = rom(&[]);
    m.mem.write(0x200, &block).unwrap();
    m.mem
        .write(0x100, &((0x200u128 << 32) | 1).to_le_bytes())
        .unwrap();
    for (reg, value) in [
        (0x1000b430, 0x100),
        (0x1000b400, 0x105),
        (0x10002000, 0x10010000),
        (0x1000b010, 0x400),
        (0x1000b020, 2),
        (0x1000b000, 256),
    ] {
        m.io.write(reg, value).unwrap();
    }
    for expected in [0, 16, 0, 8] {
        assert_eq!(m.io.ipu.tick(&mut m.mem).unwrap(), expected);
    }
    assert_eq!(m.mem.read::<4>(0x410).unwrap(), [130, 130, 130, 128]);
    assert_ne!(m.io.read(0x10002010).unwrap() >> 31, 0);
    let snapshot = m.save_state().unwrap();
    m.io.write(0x10002010, 1 << 30).unwrap();
    m.load_state(&snapshot).unwrap();
    m.io.write(0x1000b020, 62).unwrap();
    m.io.write(0x1000b000, 256).unwrap();
    for _ in 0..62 {
        m.io.ipu.tick(&mut m.mem).unwrap();
    }
    assert_eq!(m.io.read(0x10002030).unwrap(), 0x1b0);
    assert_eq!(m.io.read(0x10002010).unwrap() & 0x80008000, 0x8000);
    assert_eq!(m.mem.read::<4>(0x7fc).unwrap(), [130, 130, 130, 128]);
}

#[test]
fn vif1_unpack_cycle_and_micro_kick_preserve_state() {
    let mut m = rom(&[]);
    let base = 0x10005000;
    // CL=3, WL=1. Expand signed bytes, then skip two quadwords.
    m.io.vif_fifo(base, 0x807f01ff_04030201_6e020001_01000103)
        .unwrap();
    let s = &mut m.io.setup[1];
    assert_eq!(s.data[16..20], 1u32.to_le_bytes());
    assert_eq!(s.data[64..68], u32::MAX.to_le_bytes());
    // LOI, IADDIU vi1,0,8 with E bit, XGKICK vi1 in the end delay slot.
    s.micro = vec![0; 16384];
    for (i, word) in [
        0x800002ff_3fc00000u64,
        0x400002ff_10010008,
        0x000002ff_80000efc,
    ]
    .into_iter()
    .enumerate()
    {
        s.micro[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    let tag = 0x000000000000000e_1000000000008001u128;
    s.data[128..144].copy_from_slice(&tag.to_le_bytes());
    let finish = 0x61u128 << 64;
    s.data[144..160].copy_from_slice(&finish.to_le_bytes());
    m.io.vif_fifo(base, 0x14000000_02000005_03000002u128)
        .unwrap();
    let state = m.save_state().unwrap();
    m.load_state(&state).unwrap();
    let vu = &m.io.setup[1].vu;
    assert_eq!((vu.top, vu.vi[1], vu.vf.i), (2, 8, 1.5f32.to_bits()));
    assert_eq!(vu.gif, [tag, finish]);
    m.tick_devices().unwrap();
    assert_eq!(m.gs.read(0x12001000, 4).unwrap() & 2, 2);
}

#[test]
fn spu2_dma4_waits_for_pcm_clock_and_restores_mid_block() {
    let mut m = Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
    let sound = &mut m.iop.as_mut().unwrap().sound;
    for p in [0x1f900760, 0x1f900762, 0x1f90076c, 0x1f90076e] {
        sound.write(p, 0x3fff).unwrap();
    }
    sound.write(0x1f9001b0, 1).unwrap();
    sound.write(0x1f8010c0, 0x4000).unwrap();
    sound.write(0x1f8010c4, 0x100010).unwrap();
    sound.write(0x1f8010c8, 0x01000201).unwrap();
    m.mem.write(0x1c004002, &8192i16.to_le_bytes()).unwrap();
    assert_eq!(sound.transfer_dma(&mut m.mem).unwrap(), 0);
    for _ in 0..768 {
        sound.tick(&m.mem).unwrap();
    }
    assert!(!sound.finish_stream0());
    let mid = m.save_state().unwrap();
    m.load_state(&mid).unwrap();
    let sound = &mut m.iop.as_mut().unwrap().sound;
    for _ in 0..255 * 768 {
        sound.tick(&m.mem).unwrap();
    }
    assert!(sound.finish_stream0());
    assert!(!sound.finish_stream0());
    assert_eq!(sound.read(0x1f8010c0), 0x4400);
    assert_eq!(sound.read(0x1f8010c8) & (1 << 24), 0);
    let mut out = Vec::new();
    m.drain_audio(&mut out);
    assert_eq!(out.len(), 510);
    assert_eq!(&out[..2], &[4095, 0]);
}

#[test]
fn vu_branch_delay_executes_once_and_mscnt_resumes_after_end_delay() {
    let mut m = rom(&[]);
    let setup = &mut m.io.setup[1];
    setup.micro = vec![0; 16384];
    for (i, word) in [
        0x000002ff_40000002u64, // B +2
        0x000002ff_10010001,    // IADDIU vi1,vi0,1
        0x000002ff_10010007,    // skipped
        0x400002ff_10020802,    // E, IADDIU vi2,vi1,2
        0x000002ff_10031004,    // delay, vi3 = vi2 + 4
        0x400002ff_10041808,    // resume, vi4 = vi3 + 8
        0x000002ff_8000033c,    // NOP
    ]
    .into_iter()
    .enumerate()
    {
        setup.micro[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    m.io.vif_fifo(0x10005000, 0x14000000_02000005_03000002)
        .unwrap();
    let vu = &m.io.setup[1].vu;
    assert_eq!(vu.pc, 5);
    assert_eq!(vu.vi[..5], [0, 1, 3, 7, 0]);
    m.io.vif_fifo(0x10005000, 0x17000000).unwrap();
    let vu = &m.io.setup[1].vu;
    assert_eq!((vu.pc, vu.vi[4], vu.top), (7, 15, 7));
}

#[test]
fn vector_division_saturates_without_propagating_nan() {
    assert_eq!(vu0::divide(0., 0.), f32::MAX.to_bits());
    assert_eq!(vu0::divide(1., -0.), (-f32::MAX).to_bits());
    assert_eq!(vu0::finite(1), 0);
}

#[test]
fn spu2_wet_only_voice_has_a_tail_and_restores_the_delay_line() {
    let mut m = Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
    let s = &mut m.iop.as_mut().unwrap().sound;
    // Core 1, voice 0, left effect send only. A 64-word ring wraps at EEA.
    for (reg, value) in [
        (0x5aa, 0x3000),
        (0x5ac, 0x0100),
        (0x5c2, 0x3000),
        (0x400, 0x3fff),
        (0x402, 0x3fff),
        (0x404, 0x1000),
        (0x406, 0xff),
        (0x58c, 1),
        (0x598, 0x300),
        (0x59a, 0x80),
        (0x788, 0x3fff),
        (0x78a, 0x3fff),
        (0x78c, 0x7fff),
        (0x78e, 0x7fff),
        (0x6e2, 0xffc0),
        (0x6e6, 4),
        (0x6ea, 4),
        // Keep each comb read four words behind its own reflection.
        // The two all-pass stages need separate four-word delays per side.
        (0x6ee, 8),
        (0x6f2, 16),
        (0x6f6, 4),
        (0x6fa, 12),
        (0x70e, 20),
        (0x712, 24),
        (0x72e, 32),
        (0x732, 40),
        (0x736, 48),
        (0x73a, 56),
        (0x79c, 0x7fff),
        (0x79e, 0x7fff),
        (0x7ac, 0x7fff),
        (0x7ae, 0x7fff),
    ] {
        s.write(0x1f900000 + reg, value).unwrap();
    }
    for _ in 0..7 {
        s.write(0x1f9005ac, 0x2222).unwrap();
    }
    s.write(0x1f9005a0, 1).unwrap();
    let render = |m: &mut Machine, count| {
        let s = &mut m.iop.as_mut().unwrap().sound;
        for _ in 0..count * 768 {
            s.tick(&m.mem).unwrap();
        }
        let mut audio = Vec::new();
        m.drain_audio(&mut audio);
        audio
    };
    assert_eq!(render(&mut m, 21), vec![0; 42]);
    let state = m.save_state().unwrap();
    let audio = render(&mut m, 140);
    assert!(audio[16..].iter().any(|&v| v > 5000));
    assert!(audio.as_chunks::<2>().0.iter().all(|pair| pair[1] == 0));
    assert_eq!(m.iop.as_mut().unwrap().sound.read(0x1f900740) & 1, 1);
    // Exercise two full worker blocks and a partial tail, including a
    // save while the mixer owns the reverb RAM and voice state.
    m.set_double_resolution(false).unwrap();
    m.load_state(&state).unwrap();
    let s = &mut m.iop.as_mut().unwrap().sound;
    for _ in 0..70 * 768 {
        s.tick(&m.mem).unwrap();
    }
    let mid = m.save_state().unwrap();
    assert_eq!(render(&mut m, 70), audio);
    m.load_state(&mid).unwrap();
    assert_eq!(render(&mut m, 70), audio[140..]);
    m.load_state(&state).unwrap();
    m.iop.as_mut().unwrap().sound.write(0x1f90078c, 0).unwrap();
    assert_eq!(render(&mut m, 140), vec![0; 280]);
}

#[test]
fn spu2_core_zero_adpcm_routes_to_right_channel_and_resumes_mid_block() {
    let mut m = Machine::from_bios(&vec![0; ROM_BYTES]).unwrap();
    let s = &mut m.iop.as_mut().unwrap().sound;
    // A single synthetic ADPCM block, right-channel only, no loop.
    for (off, value) in [
        (0x1aa, 0x3000),
        (0x1ac, 0x0100),
        (0x002, 0x3fff),
        (0x004, 0x1000),
        (0x006, 0x00ff),
        (0x190, 1),
        (0x198, 0xc00),
        (0x598, 0x0c),
        (0x762, 0x3fff),
        (0x78a, 0x3fff),
        (0x792, 0x7fff),
        (0x1c2, 0x3000),
    ] {
        s.write(0x1f900000 + off, value).unwrap();
    }
    for _ in 0..7 {
        s.write(0x1f9001ac, 0x3aba).unwrap();
    }
    s.write(0x1f9001a0, 1).unwrap();
    let run = |m: &mut Machine, count: usize| {
        let s = &mut m.iop.as_mut().unwrap().sound;
        for _ in 0..count * 768 {
            s.tick(&m.mem).unwrap();
        }
        let mut out = Vec::new();
        m.drain_audio(&mut out);
        out
    };
    run(&mut m, 11);
    let saved = m.save_state().unwrap();
    let expected = run(&mut m, 25);
    assert!(expected.as_chunks::<2>().0.iter().all(|p| p[0] == 0));
    assert!(expected.iter().any(|&v| v > 1000));
    assert!(expected.iter().any(|&v| v < -1000));
    assert_eq!(&expected[34..], &[0; 16]);
    assert_eq!(m.iop.as_mut().unwrap().sound.read(0x1f900340), 1);
    m.load_state(&saved).unwrap();
    assert_eq!(run(&mut m, 25), expected);
    m.load_state(&saved).unwrap();
    m.set_audio_output_enabled(false);
    assert!(run(&mut m, 4).is_empty());
    m.set_audio_output_enabled(true);
    assert_eq!(run(&mut m, 21), expected[8..]);
}

fn draw_small_field(m: &mut Machine) {
    m.gs.write(0x12001000, 512, 4).unwrap(); // GS reset
    m.gs.write(0x12000000, 1, 8).unwrap();
    m.gs.write(0x12000080, 1 << 32 | 1 << 44, 8).unwrap();
    m.gs.push((0x51 << 64) | (2 << 60) | (3 << 47) | (1 << 46) | 3)
        .unwrap();
    for (x, y) in [(0, 0), (20, 0), (0, 20)] {
        m.gs.push((128 << 96) | 255).unwrap();
        m.gs.push(x | (y << 32)).unwrap();
    }
    m.gs.field_ticks = gs::FIELD_TICKS - 1;
    m.tick_devices().unwrap();
}

#[test]
fn double_resolution_uses_independent_samples_and_keeps_native_state() {
    let mut m = rom(&[13]);
    draw_small_field(&mut m);
    let native = m.save_state().unwrap();
    let mut enhanced = rom(&[13]);
    enhanced.set_double_resolution(true).unwrap();
    draw_small_field(&mut enhanced);
    assert_eq!(enhanced.enhanced_frame_id(), None);
    enhanced.sync_graphics().unwrap();
    assert_eq!(enhanced.dimensions(), (4, 4));
    let pixels = enhanced.rgb().as_chunks::<3>().0;
    assert_eq!(pixels[0], [255, 0, 0]);
    assert_eq!(pixels[1], [255, 0, 0]);
    assert_eq!(pixels[4], [255, 0, 0]);
    assert_eq!(pixels[5], [0; 3]); // sample (12,12) outside the triangle
    assert!(enhanced.save_state().unwrap() == native);
    let frame = enhanced.enhanced_frame_id().unwrap();
    enhanced.gs.field_ticks = gs::FIELD_TICKS - 1;
    enhanced.tick_devices().unwrap();
    assert_eq!(enhanced.enhanced_frame_id(), Some(frame));
    draw_small_field(&mut enhanced);
    assert_eq!(enhanced.enhanced_frame_id(), None); // Reset invalidated the old image.
    enhanced.sync_graphics().unwrap();
    assert_eq!(enhanced.enhanced_frame_id(), Some(frame + 1));
    enhanced.load_state(&native).unwrap();
    assert_eq!(enhanced.enhanced_frame_id(), None);
    assert_eq!(enhanced.dimensions(), (2, 2));
    assert_eq!(enhanced.rgb(), m.rgb());
    draw_small_field(&mut enhanced);
    assert_eq!(enhanced.enhanced_frame_id(), None);
    enhanced.sync_graphics().unwrap();
    assert_eq!(enhanced.dimensions(), (4, 4));
    enhanced.set_double_resolution(false).unwrap();
    assert_eq!(enhanced.dimensions(), (2, 2));
    assert_eq!(enhanced.rgb(), m.rgb());
}

#[test]
fn horizontal_samples_preserve_native_rows_and_survive_state_load() {
    let mut m = rom(&[13]);
    m.set_render_scale(RenderScale::Horizontal2x).unwrap();
    draw_small_field(&mut m);
    let saved = m.save_state().unwrap();
    assert_eq!(m.dimensions(), (4, 2));
    // Sample centers are (4,8) and (12,8). The latter lies on the
    // excluded diagonal x + y = 20. Duplicating native pixels fails here.
    let pixels = m.rgb().as_chunks::<3>().0;
    assert_eq!(pixels[0], [255, 0, 0]);
    assert_eq!(pixels[1..], [[0; 3]; 7]);
    m.set_render_scale(RenderScale::Double).unwrap();
    draw_small_field(&mut m);
    m.sync_graphics().unwrap();
    assert_eq!(m.dimensions(), (4, 4));
    m.set_render_scale(RenderScale::Horizontal2x).unwrap();
    m.load_state(&saved).unwrap();
    assert_eq!(m.render_scale(), RenderScale::Horizontal2x);
    assert_eq!(m.dimensions(), (2, 2));
    draw_small_field(&mut m);
    m.sync_graphics().unwrap();
    assert_eq!(m.dimensions(), (4, 2));
    m.set_render_scale(RenderScale::Native).unwrap();
    assert_eq!(m.dimensions(), (2, 2));
}

#[test]
fn offscreen_only_fields_keep_the_selected_display_buffer() {
    for scale in [
        RenderScale::Native,
        RenderScale::Horizontal2x,
        RenderScale::Double,
    ] {
        let mut m = rom(&[]);
        m.set_render_scale(scale).unwrap();
        m.gs.write(0x12000000, 2, 8).unwrap(); // Enable circuit 2.
        m.gs.write(0x120000a0, 1 << 32 | 1 << 44, 8).unwrap();
        // Draw red to the front buffer, then prepare green offscreen.
        // Only a DISPFB2 switch should reveal green, even as blue is drawn.
        for (display, target, color, expected) in [
            (0, 0, 0xff, [255, 0, 0]),
            (0, 1, 0xff00, [255, 0, 0]),
            (1, 0, 0xff0000, [0, 255, 0]),
        ] {
            m.gs.write(0x12000090, (1 << 9) | display, 8).unwrap();
            m.gs.begin_slice();
            for word in [
                (14u128 << 64) | (1 << 60) | 5,
                (0x4c << 64) | (1 << 16) | target,
                6,
                (1 << 64) | color,
                5 << 64,
                (5 << 64) | (32 << 16) | 32,
            ] {
                m.gs.push(word).unwrap();
            }
            m.gs.field_ticks = gs::FIELD_TICKS - 1;
            m.tick_devices().unwrap();
            m.sync_graphics().unwrap();
            assert_eq!(m.render_scale(), scale);
            assert!(
                m.rgb()
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .all(|&rgb| rgb == expected),
                "{scale:?} display {display} target {target}"
            );
        }
        // Flip to the prepared blue buffer without submitting any more draws.
        let frames = m.drawn_fields();
        for _ in 0..2 {
            m.gs.write(0x12000090, 1 << 9, 8).unwrap();
            m.gs.field_ticks = gs::FIELD_TICKS - 1;
            m.tick_devices().unwrap();
            m.sync_graphics().unwrap();
            assert_eq!(m.drawn_fields(), frames + 1, "{scale:?}");
            assert_eq!(&m.rgb()[..3], &[0, 0, 255], "{scale:?}");
        }
    }
}

fn native_field(m: &mut Machine, color: Option<u128>) {
    // Start the slice before queuing GIF words so the display snapshot
    // is taken while the EE still owns the GS.
    m.gs.field_ticks = gs::FIELD_TICKS - 2;
    assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
    if let Some(color) = color {
        for word in [
            (14u128 << 64) | (1 << 60) | 4,
            6,
            (1 << 64) | color,
            5 << 64,
            (5 << 64) | (32 << 16) | 32,
        ] {
            m.gs.push(word).unwrap();
        }
    }
    assert_eq!(m.run_slice(1).unwrap(), SliceResult::Field);
}

fn native_display() -> Machine {
    let mut m = rom(&[]);
    m.set_render_scale(RenderScale::Native).unwrap();
    m.gs.write(0x12000000, 1, 8).unwrap();
    m.gs.write(0x12000080, 1 << 32 | 1 << 44, 8).unwrap();
    for _ in 0..2 {
        native_field(&mut m, Some(0xff));
        assert_eq!(&m.rgb()[..3], &[255, 0, 0]);
    }
    assert_eq!(m.drawn_fields(), 2);
    m
}

#[test]
fn native_scanout_retires_in_order_across_register_reads_and_idle_fields() {
    let mut m = native_display();
    native_field(&mut m, Some(0xff00));
    assert!(m.gs.native_busy());
    assert_eq!(&m.rgb()[..3], &[255, 0, 0]);
    // A guest read observes the current FIELD bit without consuming the
    // queued image or replacing the immutable image exposed to the host.
    assert_ne!(m.gs.read(0x12001000, 4).unwrap() & (1 << 13), 0);
    assert_eq!(&m.rgb()[..3], &[255, 0, 0]);
    native_field(&mut m, Some(0xff0000));
    assert_eq!(&m.rgb()[..3], &[0, 255, 0]);
    native_field(&mut m, None);
    assert_eq!(&m.rgb()[..3], &[0, 0, 255]);
    m.sync_graphics().unwrap();
    assert_eq!(m.drawn_fields(), 4);
    assert_eq!(&m.rgb()[..3], &[0, 0, 255]);
}

#[test]
fn native_scanout_fences_snapshots_resize_and_scale_changes() {
    let mut m = native_display();
    native_field(&mut m, Some(0xff00));
    let saved = m.save_state().unwrap();
    assert_eq!(&m.rgb()[..3], &[0, 255, 0]);
    native_field(&mut m, Some(0xff0000));
    m.load_state(&saved).unwrap();
    native_field(&mut m, None);
    assert_eq!(&m.rgb()[..3], &[0, 255, 0]);
    m.gs.write(0x12000080, 3 << 32 | 1 << 44, 8).unwrap();
    assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
    assert_eq!(m.dimensions(), (4, 2));
    assert_eq!(m.rgb().len(), 24);
    native_field(&mut m, Some(0xff0000));
    m.set_render_scale(RenderScale::Horizontal2x).unwrap();
    assert_eq!(&m.rgb()[..3], &[0, 0, 255]);
    assert_eq!(m.dimensions(), (4, 2));
}

#[test]
fn recovery_after_gs_fault_at_vblank_can_finish_the_field() {
    let mut m = rom(&[]);
    m.set_render_scale(RenderScale::Native).unwrap();
    m.gs.field_ticks = gs::FIELD_TICKS - 1;
    m.gs.begin_slice();
    m.gs.push((14u128 << 64) | (1 << 60) | 1).unwrap();
    m.gs.push(0x70 << 64).unwrap();
    assert!(m.run_slice(1).unwrap_err().contains("unsupported GS write"));
    let saved = m.save_recovery_state().unwrap();
    let mut reopened = rom(&[]);
    reopened.load_state(&saved).unwrap();
    assert_eq!(reopened.run_slice(1).unwrap(), SliceResult::Field);
    assert_eq!(reopened.run_slice(1).unwrap(), SliceResult::Yield);
}

#[test]
fn native_scanout_reports_worker_errors_at_the_next_field_or_save() {
    for save in [false, true] {
        let mut m = native_display();
        m.gs.field_ticks = gs::FIELD_TICKS - 2;
        assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
        m.gs.push((14u128 << 64) | (1 << 60) | 1).unwrap();
        m.gs.push(0x70 << 64).unwrap();
        assert_eq!(m.run_slice(1).unwrap(), SliceResult::Field);
        let error = if save {
            m.save_state().unwrap_err()
        } else {
            m.gs.field_ticks = gs::FIELD_TICKS - 1;
            m.run_slice(1).unwrap_err()
        };
        assert!(error.contains("unsupported GS write 0x70"), "{error}");
        assert!(!m.gs.native_busy());
    }
}

#[test]
fn double_resolution_retires_one_image_per_field_in_order() {
    let mut m = rom(&[]);
    m.set_double_resolution(true).unwrap();
    draw_small_field(&mut m);
    assert_eq!(m.enhanced_frame_id(), None);
    let field = |m: &mut Machine| {
        m.gs.field_ticks = gs::FIELD_TICKS - 1;
        assert_eq!(m.run_slice(1).unwrap(), SliceResult::Field);
    };
    for (id, previous, color) in [(1, [255, 0, 0], 0xff00), (2, [0, 255, 0], 0xff0000)] {
        m.gs.begin_slice();
        for word in [
            (14u128 << 64) | (1 << 60) | 4,
            6,
            (1 << 64) | color,
            5 << 64,
            (5 << 64) | (32 << 16) | 32,
        ] {
            m.gs.push(word).unwrap();
        }
        field(&mut m);
        assert_eq!(m.enhanced_frame_id(), Some(id));
        assert_eq!(&m.rgb()[..3], &previous);
    }
    field(&mut m); // No new drawing, but the last image must still arrive.
    assert_eq!(m.enhanced_frame_id(), Some(3));
    assert_eq!(&m.rgb()[..3], &[0, 0, 255]);
    field(&mut m);
    m.sync_graphics().unwrap();
    assert_eq!(m.enhanced_frame_id(), Some(3));
}

#[test]
fn break_collects_the_last_pending_scanout() {
    let mut m = rom(&[13]);
    m.set_double_resolution(true).unwrap();
    draw_small_field(&mut m);
    assert_eq!(m.enhanced_frame_id(), None);
    assert_eq!(m.run_slice(32).unwrap(), SliceResult::Break);
    assert_eq!(m.enhanced_frame_id(), Some(1));
    assert_eq!(m.dimensions(), (4, 4));
}

#[test]
fn threaded_gs_fences_finish_readback_and_partial_snapshots() {
    let setup = |enhanced| {
        let mut m = rom(&[]);
        if enhanced {
            m.set_double_resolution(true).unwrap();
        }
        m.io.write(0x1000_e000, 1).unwrap();
        m
    };
    let submit = |m: &mut Machine, words: &[u128]| {
        m.mem
            .write(
                0,
                &words
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        m.io.write(0x1000_a010, 0).unwrap();
        m.io.write(0x1000_a020, words.len() as u32).unwrap();
        m.io.write(0x1000_a000, 0x101).unwrap();
    };
    let (mut fast, mut reference) = (setup(true), setup(false));
    let ad = (14u128 << 64) | (1 << 60);
    let value = 0x12345678_89abcdef_abcdef01_23456789;
    for m in [&mut fast, &mut reference] {
        // Leave an incomplete A+D packet at a public slice boundary.
        submit(m, &[ad | 3, (0x50 << 64), (0x52 << 64) | (1 << 32) | 4]);
        assert_eq!(m.run_slice(3).unwrap(), SliceResult::Yield);
    }
    let saved = fast.save_state().unwrap();
    assert!(saved == reference.save_state().unwrap());
    fast.load_state(&saved).unwrap();
    for m in [&mut fast, &mut reference] {
        m.gs.begin_slice();
        for word in [0x53 << 64, (2 << 58) | 1, value, ad | 1, 0x61 << 64] {
            m.gs.push(word).unwrap();
        }
        assert_eq!(m.gs.read(0x12001000, 4).unwrap() & 2, 2);
        m.gs.write(0x12001000, 2, 4).unwrap();
        m.gs.push(ad | 1).unwrap();
        m.gs.push((0x53 << 64) | 1).unwrap();
        assert_eq!(m.gs.read_image().unwrap(), value.to_le_bytes());
        m.gs.end_batch().unwrap();
        assert_eq!(m.gs.read(0x12001000, 4).unwrap() & 2, 0);
    }
    assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
    submit(&mut fast, &[ad | 1, 0x70 << 64]);
    let error = fast.run_slice(2).unwrap_err();
    assert!(error.contains("unsupported GS write 0x70"), "{error}");
    fast.load_state(&saved).unwrap();
    assert!(fast.save_state().unwrap() == saved);
}

#[test]
fn yielded_draws_keep_completed_image_and_fence_native_access() {
    let mut m = rom(&[]);
    m.set_double_resolution(true).unwrap();
    draw_small_field(&mut m);
    let original = m.save_state().unwrap();
    let rgb = m.rgb().to_vec();
    let frame = m.enhanced_frame_id().unwrap();

    // Rewriting DISPLAY every field must not invalidate the previous scanout.
    m.gs.write(0x12000080, 1 << 32 | 1 << 44, 8).unwrap();
    let ad = (14u128 << 64) | (1 << 60) | 1;
    let queue = |m: &mut Machine, words: &[u128]| {
        m.gs.begin_slice();
        for &word in words {
            m.gs.push(word).unwrap();
        }
        assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
        assert!(m.gs.pixels.is_empty()); // Worker still owns the native image.
        assert_eq!(m.dimensions(), (4, 4));
        assert_eq!(m.rgb(), rgb);
        assert_eq!(m.enhanced_frame_id(), Some(frame));
    };
    queue(&mut m, &[ad]);
    let partial = m.save_state().unwrap();
    assert!(m.gs.finish().is_err());
    queue(&mut m, &[0x61 << 64]);
    m.step().unwrap();
    assert_eq!(m.gs.read(0x12001000, 4).unwrap() & 2, 2);
    queue(&mut m, &[ad, 0x61 << 64]);
    m.load_state(&partial).unwrap();
    assert!(m.save_state().unwrap() == partial);
    assert!(m.gs.finish().is_err());
    m.load_state(&original).unwrap();
    draw_small_field(&mut m);
    m.sync_graphics().unwrap();
    queue(&mut m, &[ad, 0x61 << 64]);
    m.set_double_resolution(false).unwrap();
    assert_eq!(m.dimensions(), (2, 2));
    assert_eq!(m.gs.read(0x12001000, 4).unwrap() & 2, 2);
    assert!(m.gs.feed.is_some());
    m.gs.begin_slice();
    m.gs.push(ad).unwrap();
    assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
    assert_eq!(m.rgb().len(), 12);
    assert!(m.gs.finish().is_err());
}

#[test]
fn deferred_gs_error_stops_snapshot_and_resize_invalidates_scanout() {
    let mut m = rom(&[]);
    m.set_double_resolution(true).unwrap();
    draw_small_field(&mut m);
    let saved = m.save_state().unwrap();
    m.gs.begin_slice();
    m.gs.push((14u128 << 64) | (1 << 60) | 1).unwrap();
    m.gs.push(0x70 << 64).unwrap();
    assert_eq!(m.run_slice(1).unwrap(), SliceResult::Yield);
    assert!(
        m.save_state()
            .unwrap_err()
            .contains("unsupported GS write 0x70")
    );
    m.load_state(&saved).unwrap();
    draw_small_field(&mut m);
    m.gs.write(0x12000080, 3 << 32 | 1 << 44, 8).unwrap();
    assert_eq!(m.enhanced_frame_id(), None);
    assert_eq!(m.dimensions(), (4, 2));
    m.sync_graphics().unwrap();
    assert_eq!(m.enhanced_frame_id(), None);
    assert_eq!(m.rgb().len(), 24);
}

#[test]
fn graphics_dma_polls_stay_in_a_block_until_a_clock_read() {
    for channel in [0x1000_9000, 0x1000_a000] {
        let setup = || {
            let mut m = idle_pair();
            // Cross an instruction page, then loop over live channel
            // registers. The timer read must observe all preceding ticks.
            m.pc = 0x8000_0ff8;
            m.next_pc = m.pc + 4;
            m.regs[8] = channel as u128;
            m.regs[9] = 0x1000_0000;
            let code = [
                0x8d0a_0000u32, // lw t2,CHCR(t0)
                0x240b_0005,    // li t3,5
                0x8d0c_0010,    // lw t4,MADR(t0)
                0x256b_ffff,    // addiu t3,t3,-1
                0x1560_fffd,    // bnez t3,loop
                0x8d0d_0020,    // lw t5,QWC(t0) in the delay slot
                0x8d2e_0000,    // lw t6,T0_COUNT(t1)
            ];
            m.mem
                .write(0xff8, code.map(u32::to_le_bytes).as_flattened())
                .unwrap();
            m.io.write(0x1000_e000, 1).unwrap();
            m.io.write(channel + 0x10, 0x2000).unwrap();
            m.io.write(channel + 0x20, 32).unwrap();
            m.io.write(channel, 0x101).unwrap();
            m
        };
        let (mut fast, mut reference) = (setup(), setup());
        assert_eq!(fast.run_batch::<true>(32).unwrap(), (23, false));
        for _ in 0..23 {
            assert!(!reference.step().unwrap());
        }
        assert_eq!(fast.regs[12], 0x2000 + 19 * 16);
        assert_eq!(fast.regs[13], 10);
        assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
    }
}

#[test]
fn gif_batch_preserves_dma_order_and_delay_slot_interrupt() {
    let setup = || {
        let mut m = idle_pair();
        m.phase = 5;
        m.regs[8] = 0x8000_1000;
        m.regs[9] = 0x61; // FINISH
        m.regs[10] = 0x1000_a000;
        m.regs[13] = 0x70; // Invalid if read after the paired store.
        let mut code = [0u32; 64];
        code[1] = 0xad0d_0018; // Replace the register consumed this tick.
        code[2] = 0xad09_0038; // Change the next NOP to FINISH.
        code[8] = 0x8d4b_0020; // Read QWC after the ninth transfer.
        code[62] = 0x1000_0002;
        code[63] = 0x240c_0001;
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        let mut packet = [0x7fu128 << 64; 64];
        packet[0] = (0xe << 64) | (1 << 60) | 0x803f;
        m.mem
            .write(0x1000, packet.map(u128::to_le_bytes).as_flattened())
            .unwrap();
        m.io.write(0x1000_e000, 1).unwrap();
        m.io.write(0x1000_e010, 4 << 16).unwrap();
        m.io.write(0x1000_a010, 0x1000).unwrap();
        m.io.write(0x1000_a020, 64).unwrap();
        m.io.write(0x1000_a000, 0x101).unwrap();
        m.cop0.write(12, 0x1041_0801);
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    for _ in 0..2 {
        assert!(fast.io.graphics_dma_only());
        assert_eq!(fast.run_slice(32).unwrap(), SliceResult::Yield);
        for _ in 0..32 {
            assert!(!reference.step().unwrap());
        }
        assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
    }
    assert_ne!(fast.gs.read(0x12001000, 4).unwrap() & 2, 0);
    assert_eq!(fast.regs[11], 55);
    assert_eq!(fast.regs[12], 0);
    assert_eq!(fast.pc(), 0xbfc0_0400);
    assert_eq!(fast.cop0.read(14), 0x8000_00f8);
    assert_ne!(fast.cop0.read(13) & (1 << 31), 0);
}

#[test]
fn gif_batch_waits_for_unmasked_path3_and_no_competing_dma() {
    let mut m = idle_pair();
    m.io.write(0x1000_e000, 1).unwrap();
    m.io.write(0x1000_a030, 0x1000).unwrap();
    m.io.write(0x1000_a000, 0x105).unwrap();
    m.mem.write(0x1000, &0x7000_0000u128.to_le_bytes()).unwrap();
    m.io.vif_fifo(0x1000_5000, 0x0600_8000).unwrap();
    assert!(!m.io.graphics_dma_only());
    m.run_slice(32).unwrap();
    assert_ne!(m.io.read(0x1000_a000).unwrap() & 0x100, 0);
    m.io.vif_fifo(0x1000_5000, 0x0600_0000).unwrap();
    m.io.write(0x1000_9000, 0x101).unwrap();
    assert!(!m.io.graphics_dma_only());
    m.io.write(0x1000_9000, 0).unwrap();
    assert!(m.io.graphics_dma_only());
    m.run_slice(32).unwrap();
    assert_eq!(m.io.read(0x1000_a000).unwrap() & 0x100, 0);
    assert_ne!(m.io.read(0x1000_e010).unwrap() & 4, 0);
}

#[test]
fn vif1_batch_reads_before_stores_and_interrupts_in_delay_slot() {
    let setup = || {
        let mut m = idle_pair();
        m.phase = 5;
        m.regs[8] = 0x8000_1000;
        m.regs[9] = 42;
        m.regs[10] = 0x1000_9000;
        // The store on tick 2 changes an already consumed word. The
        // store on tick 3 changes a word the DMA will fetch on tick 4.
        let mut code = [0u32; 64];
        code[1] = 0xad09_0010;
        code[2] = 0xad09_0030;
        code[8] = 0x8d4b_0020; // lw t3,QWC(t2)
        code[62] = 0x1000_0002;
        code[63] = 0x240c_0001;
        m.mem
            .write(0, code.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        m.mem.write(0x100c, &0x6c3f_0000u32.to_le_bytes()).unwrap();
        m.io.write(0x1000_e000, 1).unwrap();
        m.io.write(0x1000_e010, 2 << 16).unwrap();
        m.io.write(0x1000_9010, 0x1000).unwrap();
        m.io.write(0x1000_9020, 64).unwrap();
        m.io.write(0x1000_9000, 0x101).unwrap();
        m.cop0.write(12, 0x1041_0801);
        m
    };
    let (mut fast, mut reference) = (setup(), setup());
    assert!(fast.io.graphics_dma_only());
    for budget in [32, 32] {
        assert_eq!(fast.run_slice(budget).unwrap(), SliceResult::Yield);
        for _ in 0..budget {
            assert!(!reference.step().unwrap());
        }
        assert!(fast.save_state().unwrap() == reference.save_state().unwrap());
    }
    assert_eq!(fast.io.setup[1].data[0], 0);
    assert_eq!(fast.io.setup[1].data[32], 42);
    assert_eq!(fast.regs[11], 55);
    assert_eq!(fast.regs[12], 0);
    assert_eq!(fast.pc(), 0xbfc0_0400);
    assert_eq!(fast.cop0.read(14), 0x8000_00f8);
    assert_ne!(fast.cop0.read(13) & (1 << 31), 0);
}

#[test]
fn vif1_batch_stops_when_ee_arms_scratch_dma() {
    let mut m = rom(&[]);
    m.pc = 0;
    m.next_pc = 4;
    m.io.write(0x1000_e000, 1).unwrap();
    m.io.write(0x1000_9010, 0x1000).unwrap();
    m.io.write(0x1000_9020, 128).unwrap();
    m.io.write(0x1000_9000, 0x101).unwrap();
    m.io.write(0x1000_d010, 16).unwrap();
    m.io.write(0x1000_d020, 1).unwrap();
    m.mem.scratch[..4].copy_from_slice(&13u32.to_le_bytes());
    m.regs[8] = 0x1000_d000;
    m.regs[9] = 0x100;
    m.mem.write(12, &0xad09_0000u32.to_le_bytes()).unwrap();
    assert_eq!(m.run_slice(100).unwrap(), SliceResult::Break);
    assert_eq!(m.cop0.read(9), 5);
    assert_eq!(m.io.read(0x1000_9020).unwrap(), 123);
}
