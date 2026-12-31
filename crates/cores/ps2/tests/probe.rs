use ps2_core::{Machine, WIDTH};

const ENTRY: u32 = 0x0010_0000;
const BREAK: u32 = 0x0000_000d;

fn elf(code: &[u32], data: &[u128]) -> Vec<u8> {
    let mut file = vec![0; 0x140];
    file[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    file[16..20].copy_from_slice(&[2, 0, 8, 0]);
    file[20] = 1;
    file[24..28].copy_from_slice(&ENTRY.to_le_bytes());
    file[28] = 52;
    file[40..46].copy_from_slice(&[52, 0, 32, 0, 1, 0]);
    assert!(code.len() <= 16);
    for (chunk, insn) in file[0x100..].as_chunks_mut::<4>().0.iter_mut().zip(code) {
        chunk.copy_from_slice(&insn.to_le_bytes());
    }
    for word in data {
        file.extend(word.to_le_bytes());
    }
    let bytes = file.len() as u32 - 0x100;
    for (n, field) in [1, 0x100, ENTRY, ENTRY, bytes, bytes + 16, 5, 16]
        .iter()
        .enumerate()
    {
        file[52 + n * 4..56 + n * 4].copy_from_slice(&field.to_le_bytes());
    }
    file
}

// Increment the data pointer in the branch delay slot, including on taken branches.
fn send(packet: &[u128]) -> Machine {
    let program = [
        0x3c080010,
        0x35080040, // $8 = ENTRY + 64
        0x3c091000,
        0x35296000, // $9 = GIF FIFO
        0x240a0000 | packet.len() as u32,
        0x790b0000,
        0x7d2b0000, // LQ, SQ
        0x254affff,
        0x1540fffc,
        0x25080010, // ADDIU, BNE, ADDIU
        BREAK,
    ];
    Machine::from_elf(&elf(&program, packet)).unwrap()
}

fn ad(reg: u8, value: u64) -> u128 {
    (u128::from(reg) << 64) | u128::from(value)
}

const TAG: u128 = 0x0000_0000_0000_000e_1000_0000_0000_8000;

#[test]
fn ee_transfers_quadwords_and_draws_clipped_sprites() {
    let mut m = send(&[
        TAG | 6,
        ad(0, 6),
        ad(0x18, 0x0010_0000_0020),
        ad(0x40, 0x0004_0001_0005_0002), // inclusive x=2..5, y=1..4
        ad(1, 0x80_56_34_12),
        ad(5, 0x0000_0000),
        ad(5, 0x0040_0090),
    ]);
    assert_eq!(m.run_until_break(42).unwrap(), 41);
    for (i, pixel) in m.rgb().as_chunks::<3>().0.iter().enumerate() {
        let (x, y) = (i % WIDTH, i / WIDTH);
        let expected = if (2..=5).contains(&x) && (1..3).contains(&y) {
            [0x12, 0x34, 0x56]
        } else {
            [0; 3]
        };
        assert_eq!(*pixel, expected, "({x},{y})");
    }
}

#[test]
fn tag_pre_sets_primitive_and_zero_loops_skip_payload() {
    let mut m = send(&[
        0,
        TAG | (1 << 46) | (6 << 47) | 3,
        ad(1, 0xff),
        ad(5, 0),
        ad(5, 0x0010_0010),
    ]);
    m.run_until_break(64).unwrap();
    assert_eq!(&m.rgb()[..6], &[255, 0, 0, 0, 0, 0]);
}

#[test]
fn ee_draws_gouraud_aa_line_through_gif_fifo() {
    let mut m = send(&[
        TAG | (1 << 46) | (0xc9 << 47) | 5,
        ad(0x42, 0x44),
        ad(1, 0x80000080),
        ad(5, 0x0010_0008),
        ad(1, 0x80800000),
        ad(5, 0x0010_0048),
    ]);
    m.run_until_break(64).unwrap();
    // A horizontal edge halfway between rows covers each by one half.
    for row in m.rgb().as_chunks::<3>().0.chunks(WIDTH).take(2) {
        assert_eq!(
            &row[..5],
            &[[64, 0, 0], [48, 0, 16], [32, 0, 32], [16, 0, 48], [0; 3]]
        );
    }
}

#[test]
fn rejects_bad_elf_headers_segments_and_entry_points() {
    let valid = elf(&[BREAK], &[]);
    for len in [0, 51, 83, valid.len() - 1] {
        assert!(Machine::from_elf(&valid[..len]).is_err());
    }
    for (offset, value) in [
        (5, 2u32),
        (24, ENTRY + 1),
        (24, ENTRY + 64),
        (28, u32::MAX),
        (56, u32::MAX),
        (60, 0x01ff_fff0),
        (72, 1),
        (76, 4),
    ] {
        let mut file = valid.clone();
        file[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert!(Machine::from_elf(&file).is_err(), "offset {offset}");
    }
}

#[test]
fn incomplete_or_unsupported_packets_are_errors() {
    for (packet, reason) in [
        (&[TAG | 1][..], "incomplete GIF packet"),
        (&[TAG | 1, ad(0, 7)], "unsupported GS PRIM"),
        (&[TAG | 1, ad(0x55, 0)], "unsupported GS write"),
        (&[TAG | 1 | (1 << 58)], "unsupported GIF tag"),
    ] {
        assert!(
            send(packet)
                .run_until_break(50)
                .unwrap_err()
                .contains(reason)
        );
    }
}

#[test]
fn budget_and_faults_stop_guest_execution() {
    for (code, reason) in [
        (&[0x1000ffff, 0][..], "budget"), // BEQ $0,$0,-1
        (&[0x4c00_0000], "unsupported instruction"),
        (&[0xffff_ffff], "unaligned 8-byte store"),
        (&[0x3c08ffff, 0x790b0000], "outside RAM"),
    ] {
        let mut m = Machine::from_elf(&elf(code, &[])).unwrap();
        assert!(m.run_until_break(10).unwrap_err().contains(reason));
    }
}

#[test]
fn upper_half_survives_scalar_write_and_ram_round_trip() {
    let code = [
        0x3c080010, 0x35080040, // packet at ENTRY + 64
        0x3c091000, 0x35296000, // FIFO
        0x790b0000, 0x7d2b0000, // GIF tag
        0x790b0010, // LQ $11,16($8) holds an unrecognized register
        0x240b0006, // ADDIU changes only the lower 64 bits
        0x7d0b0020, 0x790c0020, // SQ/LQ via zero-filled .bss
        0x7d2c0000, BREAK,
    ];
    // A lost upper half would write PRIM=6 instead of register 0x55.
    let mut m = Machine::from_elf(&elf(&code, &[TAG | 1, ad(0x55, 0)])).unwrap();
    let err = m.run_until_break(12).unwrap_err();
    assert!(err.contains("GS write 0x55 (0x0000000000000006)"), "{err}");
}

#[test]
fn zero_register_and_both_branch_paths() {
    let bad = 0xffff_ffff;
    let code = [
        0x24000001, // writes to $zero are discarded
        0x24010001, // $1=1
        0x10010002, // BEQ $0,$1 must fall through
        0x2421ffff, // $1=0
        0x10200002, // BEQ $1,$0 taken
        0x24020001, // delay slot sets $2
        bad, 0x14400002, // BNE $2,$0 taken
        0, bad, BREAK,
    ];
    let mut m = Machine::from_elf(&elf(&code, &[])).unwrap();
    assert_eq!(m.run_until_break(12).unwrap(), 9);
}

#[test]
fn second_segment_cannot_replace_entry_with_bss() {
    let mut file = elf(&[BREAK], &[]);
    file[44] = 2;
    file.copy_within(52..84, 84);
    file[100..104].fill(0); // p_filesz=0, same address and memory size
    assert!(Machine::from_elf(&file).is_err());
}
