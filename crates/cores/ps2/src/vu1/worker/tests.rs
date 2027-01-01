use crate::{Machine, SliceResult, gs};

const FIFO: u32 = 0x1000_5000;
const NOP: u64 = 0x0000_02ff_8000_033c;
const AD: u128 = (14 << 64) | (1 << 60) | 0x8000;
const MSCAL: u32 = 0x1400_0000;
const MSCNT: u32 = 0x1700_0000;

fn machine(threaded: bool, code: &[u32]) -> Machine {
    let mut rom = vec![0; crate::ROM_BYTES];
    for (dst, op) in rom.as_chunks_mut::<4>().0.iter_mut().zip(code) {
        *dst = op.to_le_bytes();
    }
    let mut m = Machine::from_ee_rom(&rom).unwrap();
    if threaded {
        m.set_double_resolution(false).unwrap();
        assert!(m.io.setup[1].worker.is_some());
    }
    m.io.write(0x1000_e000, 1).unwrap();
    m
}

// Spin so later VIF and GIF traffic arrives before the kick. Then submit
// the packet at vector 8, count programs in vi3 and stop.
fn load_program(m: &mut Machine) {
    let setup = &mut m.io.setup[1];
    setup.micro = NOP.to_le_bytes().repeat(2048);
    for (i, word) in [
        0x0000_02ff_1122_0620_u64, // IADDIU vi2, vi0, 20000
        0x0000_02ff_1202_1001,     // ISUBIU vi2, vi2, 1
        0x0000_02ff_5200_17fe,     // IBNE vi0, vi2, -2
        NOP,
        0x0000_02ff_1001_0008, // IADDIU vi1, vi0, 8
        0x0000_02ff_1003_1801, // IADDIU vi3, vi3, 1
        0x4000_02ff_8000_0efc, // E, XGKICK vi1
        NOP,
        0x4000_02ff_1004_2001, // MSCNT: E, IADDIU vi4, vi4, 1
        NOP,
    ]
    .into_iter()
    .enumerate()
    {
        setup.micro[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    // One A+D write of TRXREG, replaced by unpacks between programs.
    setup.data = vec![0; 16384];
    setup.data[128..144].copy_from_slice(&(AD | 1).to_le_bytes());
    setup.data[144..160].copy_from_slice(&((0x52u128 << 64) | (1 << 32) | 1).to_le_bytes());
}

fn quad(words: [u32; 4]) -> u128 {
    u128::from_le_bytes(words.map(u32::to_le_bytes).concat().try_into().unwrap())
}

fn write_quads(m: &mut Machine, at: u32, words: &[u128]) {
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.mem.write(at, &bytes).unwrap();
}

// DIRECT follows a program within one quadword. Unpacks replace the packet
// payload between programs, and must not reach an earlier one.
fn submit_vif(m: &mut Machine) {
    let mut vif = Vec::new();
    for n in 1..=6 {
        vif.push(quad([0, 0, 0, 0x6c01_0009]));
        vif.push(quad([n, n + 1, 0x52, 0]));
        vif.push(quad([MSCAL, 0, MSCNT, 0x5000_0002]));
        vif.push(AD | 1);
        vif.push((0x51 << 64) | u128::from(n));
        vif.push(quad([MSCAL, MSCAL, 0, 0]));
    }
    write_quads(m, 0x1000, &vif);
    start_dma(m, 0x1000_9000, 0x1000, vif.len());
}

// The VIF has finished, but its programs still spin. PATH3 would overtake
// their output unless it is held back.
fn submit_gif(m: &mut Machine) {
    let gif: Vec<_> = (1..=20u128)
        .flat_map(|n| [AD | 1, (0x52 << 64) | (n << 32) | (n + 64)])
        .collect();
    write_quads(m, 0x4000, &gif);
    start_dma(m, 0x1000_a000, 0x4000, gif.len());
}

fn start_dma(m: &mut Machine, channel: u32, address: u32, count: usize) {
    m.io.write(channel + 0x10, address).unwrap();
    m.io.write(channel + 0x20, count as u32).unwrap();
    m.io.write(channel, 0x101).unwrap();
}

fn run(m: &mut Machine, ticks: u32) {
    assert_eq!(m.run_slice(ticks).unwrap(), SliceResult::Yield);
}

fn same_state(fast: &mut Machine, reference: &mut Machine) -> Vec<u8> {
    let state = fast.save_state().unwrap();
    assert!(state == reference.save_state().unwrap());
    state
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_gif_dma_respects_queued_programs_and_completion() {
    use super::{Path, mpsc};

    for queued in [false, true] {
        let mut m = machine(true, &[]);
        m.gs.begin_slice();
        m.gs.push(0).unwrap();
        let (send, output) = mpsc::sync_channel(1);
        if queued {
            let worker = m.io.setup[1].worker.as_mut().unwrap();
            worker.queue.push_back(Path::Program {
                output,
                initial_words: Some(0),
            });
        }
        let packet = [AD | 1, 0x61 << 64, 0];
        write_quads(&mut m, 0x4000, &packet);
        start_dma(&mut m, 0x1000_a000, 0x4000, packet.len());
        m.advance_native_dma(2).unwrap();
        assert_eq!(m.io.read(0x1000_a010).unwrap(), 0x4020);
        assert_eq!(m.io.read(0x1000_a020).unwrap(), 1);
        assert_eq!(m.io.read(0x1000_e010).unwrap() & 4, 0);
        if queued {
            assert_eq!(m.io.setup[1].worker.as_ref().unwrap().queue.len(), 3);
            send.send(Ok(Vec::new())).unwrap();
            m.io.setup[1].drain(&mut m.gs, true).unwrap();
        }
        assert!(m.tick_graphics_dma(0).unwrap());
        assert_eq!(m.io.read(0x1000_e010).unwrap() & 4, 4);
        m.gs.end_batch().unwrap();
        assert_ne!(m.gs.read(0x1200_1000, 4).unwrap() & 2, 0);
    }
}

#[test]
fn full_gif_queue_resumes_before_later_programs_finish() {
    use super::{Path, QUEUED_OUTPUT, mpsc};

    let mut m = machine(true, &[]);
    let setup = &mut m.io.setup[1];
    let worker = setup.worker.as_mut().unwrap();
    let (first, ready) = mpsc::sync_channel(1);
    let (second, pending) = mpsc::sync_channel(1);
    first.send(Ok(vec![AD | 1, 0x61 << 64])).unwrap(); // FINISH
    for output in [ready, pending] {
        worker.queue.push_back(Path::Program {
            output,
            initial_words: Some(0),
        });
    }
    worker
        .queue
        .resize_with(QUEUED_OUTPUT - 1, || Path::Word(0));

    // Keep the second program pending until push_gif returns. On a full
    // drain the timeout disconnects it instead of hanging the test.
    let (resume, gate) = mpsc::channel();
    let producer = std::thread::spawn(move || {
        gate.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        second.send(Ok(Vec::new())).unwrap();
    });
    setup.push_gif(&mut m.gs, AD | 1).unwrap();
    assert_eq!(
        setup.worker.as_ref().unwrap().queue.len(),
        QUEUED_OUTPUT - 1
    );
    assert_ne!(m.gs.read(0x1200_1000, 4).unwrap() & 2, 0);
    m.gs.write(0x1200_1000, 2, 4).unwrap();
    resume.send(()).unwrap();
    producer.join().unwrap();
    setup.drain(&mut m.gs, true).unwrap();
    assert!(!setup.has_queued());
    // The final word queued behind the pending program was a GIF tag.
    setup.push_gif(&mut m.gs, 0x61 << 64).unwrap();
    assert_ne!(m.gs.read(0x1200_1000, 4).unwrap() & 2, 0);
}

#[test]
fn gif_paths_keep_their_order_and_snapshots_match_at_every_boundary() {
    for slice in [1, 7, 40] {
        let (mut fast, mut reference) = (machine(true, &[]), machine(false, &[]));
        for m in [&mut fast, &mut reference] {
            load_program(m);
            submit_vif(m);
        }
        for step in 0..88u32.div_ceil(slice) {
            if step == 40u32.div_ceil(slice) {
                submit_gif(&mut fast);
                submit_gif(&mut reference);
            }
            run(&mut fast, slice);
            run(&mut reference, slice);
            let state = same_state(&mut fast, &mut reference);
            // Also keep going without replacing the machine and its worker.
            if slice != 7 {
                fast.load_state(&state).unwrap();
            }
        }
        let vu = &fast.io.setup[1].vu;
        assert_eq!((vu.vi[3], vu.vi[4]), (18, 6));
    }
}

#[test]
fn programs_stay_on_the_worker_across_yields_with_an_enhanced_image() {
    let (mut fast, mut reference) = (machine(true, &[]), machine(false, &[]));
    fast.set_double_resolution(true).unwrap();
    for m in [&mut fast, &mut reference] {
        load_program(m);
        // Complete one frame, so that yields no longer wait for the GS.
        m.gs.write(0x1200_0000, 1, 8).unwrap();
        m.gs.write(0x1200_0080, (1 << 32) | (1 << 44), 8).unwrap();
        m.gs.push((0x51 << 64) | (2 << 60) | (3 << 47) | (1 << 46) | 3)
            .unwrap();
        for (x, y) in [(0, 0), (20, 0), (0, 20)] {
            m.gs.push((128 << 96) | 255).unwrap();
            m.gs.push(x | (y << 32)).unwrap();
        }
        m.gs.field_ticks = gs::FIELD_TICKS - 1;
        assert_eq!(m.run_slice(1).unwrap(), SliceResult::Field);
        m.sync_graphics().unwrap();
        submit_vif(m);
    }
    assert!(fast.enhanced_frame_id().is_some());
    let mut away = false;
    for step in 0..50 {
        if step == 20 {
            submit_gif(&mut fast);
            submit_gif(&mut reference);
        }
        run(&mut fast, 2);
        run(&mut reference, 2);
        away |= fast.io.setup[1].micro.is_empty();
    }
    assert!(away);
    same_state(&mut fast, &mut reference);
    // Vertical blank must scan out a sprite which is still in flight.
    for m in [&mut fast, &mut reference] {
        let packet = [
            AD | 4,
            6,
            (1 << 64) | 0xff00,
            5 << 64,
            (5 << 64) | (320 << 16) | 320,
        ];
        let data = &mut m.io.setup[1].data[128..208];
        for (dst, word) in data.as_chunks_mut::<16>().0.iter_mut().zip(packet) {
            *dst = word.to_le_bytes();
        }
        let frames = m.drawn_fields();
        start_kick(m);
        m.tick_devices().unwrap();
        m.gs.field_ticks = gs::FIELD_TICKS - 1;
        assert_eq!(m.run_slice(1).unwrap(), SliceResult::Field);
        assert_eq!(m.drawn_fields(), frames + 1);
        m.sync_graphics().unwrap();
        assert_eq!(m.rgb()[..3], [0, 255, 0]);
    }
    same_state(&mut fast, &mut reference);
}

#[test]
fn ee_reads_of_gs_status_wait_for_path1_at_the_same_instruction() {
    // lui t0,0xb200; loop: lw t1,0x1000(t0); addu t2,t2,t1; b loop; nop
    let code = [0x3c08_b200, 0x8d09_1000, 0x0149_5021, 0x1000_fffd, 0];
    let (mut fast, mut reference) = (machine(true, &code), machine(false, &code));
    for m in [&mut fast, &mut reference] {
        load_program(m);
        m.io.setup[1].data[144..160].copy_from_slice(&(0x61u128 << 64).to_le_bytes());
        write_quads(m, 0x1000, &[0, 0, quad([0, 0, 0, MSCAL]), 0, 0]);
        start_dma(m, 0x1000_9000, 0x1000, 5);
        run(m, 60);
    }
    assert_ne!(fast.regs[9] & 2, 0);
    assert_eq!(fast.regs[10], reference.regs[10]);
    same_state(&mut fast, &mut reference);
}

// Leave a kick in flight before the operation under test.
fn start_kick(m: &mut Machine) {
    m.gs.begin_slice();
    m.io.setup[1].begin_batch();
    m.io.vif_fifo(FIFO, MSCAL.into()).unwrap();
}

#[test]
fn cop2_branch_observes_completed_program_without_losing_path1_output() {
    let code = [
        0x4900_0002, // BC2F +2
        0x2508_0001, // increment t0 once in the delay slot
        0x2508_0002, // skipped
        0x4849_e800, // CFC2 t1,VPU-STAT
        13,
    ];
    let mut fast = machine(true, &code);
    let mut reference = machine(false, &code);
    for m in [&mut fast, &mut reference] {
        load_program(m);
        m.io.setup[1].data[144..160].copy_from_slice(&(0x61u128 << 64).to_le_bytes());
        start_kick(m);
        m.regs[9] = 1;
        assert_eq!(m.run_slice(32).unwrap(), SliceResult::Break);
        assert_eq!((m.regs[8], m.regs[9]), (1, 0));
        assert_eq!(m.io.setup[1].vu.vi[3], 1);
        assert_ne!(m.gs.read(0x1200_1000, 4).unwrap() & 2, 0);
    }
    same_state(&mut fast, &mut reference);
}

#[test]
fn status_reads_leave_programs_queued_until_snapshot() {
    let code = [0x4900_0001, 0, 0x4849_e800]; // BC2F, delay slot, CFC2 t1,VPU-STAT
    let mut fast = machine(true, &code);
    let mut reference = machine(false, &code);
    for m in [&mut fast, &mut reference] {
        load_program(m);
        m.gs.frames = 2;
        m.regs[9] = 1;
        start_kick(m);
        run(m, 3);
        assert_eq!(m.regs[9], 0);
        m.io.vif_fifo(FIFO, MSCNT.into()).unwrap();
    }
    assert!(fast.io.setup[1].micro.is_empty());
    same_state(&mut fast, &mut reference);
    assert_eq!(fast.io.setup[1].vu.vi[3..5], [1, 1]);
}

#[test]
fn reverse_dma_waits_for_a_path1_transfer_setup() {
    let value = 0x1234_5678_89ab_cdef_abcd_ef01_2345_6789u128;
    for threaded in [true, false] {
        let mut m = machine(threaded, &[]);
        load_program(&mut m);
        m.gs.write(0x1200_1040, 1, 4).unwrap(); // BUSDIR
        // Upload one quadword and leave TRXDIR for the microprogram.
        let ad = AD | 4;
        for word in [
            ad,
            (0x50 << 64) | (1 << 48),
            0x51 << 64,
            (0x52 << 64) | (1 << 32) | 4,
            0x53 << 64,
            (2 << 58) | 0x8001,
            value,
        ] {
            m.gs.push(word).unwrap();
        }
        m.io.setup[1].data[144..160].copy_from_slice(&((0x53u128 << 64) | 1).to_le_bytes());
        start_kick(&mut m);
        m.tick_devices().unwrap();
        m.io.write(0x1000_3c00, 1 << 23).unwrap();
        start_dma(&mut m, 0x1000_9000, 0x2000, 1);
        m.io.write(0x1000_9000, 0x100).unwrap();
        run(&mut m, 4);
        assert_eq!(m.mem.read::<16>(0x2000).unwrap(), value.to_le_bytes());
    }
}

#[test]
fn resets_reclaim_memories_and_drop_only_unforwarded_output() {
    // CTC2 writes FBRST from t1 = 0x200, resetting VU1 only.
    let (mut fast, mut reference) = (
        machine(true, &[0x48c9_e000]),
        machine(false, &[0x48c9_e000]),
    );
    for forwarded in [false, true] {
        for m in [&mut fast, &mut reference] {
            load_program(m);
            start_kick(m);
            if forwarded {
                m.tick_devices().unwrap();
                assert!(!m.io.setup[1].has_path1());
            }
            m.io.write(0x1000_3c10, 1).unwrap();
            assert!(!m.io.setup[1].has_path1());
            assert_eq!(m.io.setup[1].micro.len(), 16384);
            assert_eq!(m.io.setup[1].vu.vi[1], 8);
        }
        assert_eq!(fast.io.setup[1].has_queued(), forwarded);
        same_state(&mut fast, &mut reference);
    }
    for m in [&mut fast, &mut reference] {
        m.regs[9] = 0x200;
        start_kick(m);
        run(m, 1);
        let vu = &m.io.setup[1].vu;
        assert_eq!((vu.pc, vu.vi), (0, [0; 16]));
    }
    same_state(&mut fast, &mut reference);
    // The worker remains usable after both resets.
    for m in [&mut fast, &mut reference] {
        submit_vif(m);
        run(m, 100);
        assert_eq!(m.io.setup[1].vu.vi[3], 18);
    }
    same_state(&mut fast, &mut reference);
}

#[test]
fn faults_surface_at_synchronization_and_a_loaded_state_recovers() {
    let mut m = machine(true, &[]);
    load_program(&mut m);
    let saved = m.save_state().unwrap();
    // Replace the kick by an undefined lower instruction.
    m.io.setup[1].micro[48..52].copy_from_slice(&0x8000_07ffu32.to_le_bytes());
    let broken = m.save_state().unwrap();
    let expect = |error: String| assert!(error.contains("VU lower at 0x006"), "{error}");

    start_kick(&mut m);
    m.io.vif_fifo(FIFO, MSCNT.into()).unwrap();
    expect(m.save_state().unwrap_err());
    m.load_state(&saved).unwrap();
    assert!(m.save_state().unwrap() == saved);

    // The same fault through run_slice, behind a queued PATH3 word.
    m.load_state(&broken).unwrap();
    start_kick(&mut m);
    m.tick_devices().unwrap();
    m.io.setup[1].push_gif(&mut m.gs, AD | 1).unwrap();
    expect(m.run_slice(1).unwrap_err());
    assert!(!m.io.setup[1].has_queued());
    m.sync_graphics().unwrap();

    // VIF1 reset discards the output, but not the fault.
    m.load_state(&broken).unwrap();
    start_kick(&mut m);
    expect(m.io.write(0x1000_3c10, 1).unwrap_err());

    // Loading reports a fault instead of silently replacing the machine.
    m.load_state(&broken).unwrap();
    start_kick(&mut m);
    expect(m.load_state(&saved).unwrap_err());
    m.load_state(&saved).unwrap();
    start_kick(&mut m);
    m.sync_graphics().unwrap();
    assert_eq!(m.io.setup[1].vu.vi[3], 1);
}

#[test]
fn missing_micro_memory_still_fails_immediately() {
    let mut m = machine(true, &[]);
    m.io.setup[1].begin_batch();
    let error = m.io.vif_fifo(FIFO, MSCAL.into()).unwrap_err();
    assert!(error.contains("micro memory empty"));
}

#[test]
fn multiple_programs_share_the_gif_limit_until_the_next_tick() {
    for threaded in [false, true] {
        for forward in [false, true] {
            for (kicks, direct, overflow) in [(8, false, false), (8, true, true), (9, false, true)]
            {
                let mut m = machine(threaded, &[]);
                let setup = &mut m.io.setup[1];
                setup.micro = NOP.to_le_bytes().repeat(2048);
                // Each XGKICK sends a tag and 1,023 NOP words from vector zero.
                for i in 0..kicks {
                    let mut pair = 0x0000_02ff_8000_06fcu64;
                    if i + 1 == kicks {
                        pair |= 1 << 62;
                    }
                    setup.micro[i * 8..i * 8 + 8].copy_from_slice(&pair.to_le_bytes());
                }
                setup.data = vec![0; 16384];
                let packet = (15u128 << 64) | (1 << 60) | 0x8000 | 1023;
                setup.data[..16].copy_from_slice(&packet.to_le_bytes());
                setup.begin_batch();
                if direct {
                    m.io.vif_fifo(FIFO, quad([0, 0, 0, 0x5000_0001])).unwrap();
                    m.io.vif_fifo(FIFO, 0).unwrap();
                }
                let result =
                    m.io.vif_fifo(FIFO, quad([MSCAL, MSCAL, 0, 0]))
                        .and_then(|_| {
                            if forward {
                                m.tick_devices()?;
                                m.sync_graphics()
                            } else {
                                let state = m.save_state()?;
                                m.load_state(&state)
                            }
                        });
                if overflow {
                    assert_eq!(result.unwrap_err(), "VU1 GIF queue overflow");
                } else {
                    result.unwrap();
                    assert_eq!(m.io.setup[1].vu.gif.len(), if forward { 0 } else { 16384 });
                }
            }
        }
    }
}

#[test]
fn native_polls_keep_last_scanout_until_fence_or_resize() {
    let (mut fast, mut reference) = (machine(true, &[]), machine(false, &[]));
    for m in [&mut fast, &mut reference] {
        load_program(m);
        m.gs.frames = 2;
        m.gs.write(0x1200_0080, (1 << 32) | (1 << 44), 8).unwrap();
        m.gs.pixels[0] = 42;
        submit_vif(m);
    }
    for _ in 0..20 {
        run(&mut fast, 2);
        run(&mut reference, 2);
        assert_eq!(fast.dimensions(), (2, 2));
        assert_eq!(fast.rgb().len(), 12);
        assert_eq!(fast.rgb()[0], 42);
    }
    assert!(fast.io.setup[1].micro.is_empty());
    let saved = same_state(&mut fast, &mut reference);
    assert!(!fast.io.setup[1].micro.is_empty());
    run(&mut fast, 1);
    fast.gs
        .write(0x1200_0080, (3 << 32) | (1 << 44), 8)
        .unwrap();
    run(&mut fast, 1);
    assert_eq!(fast.dimensions(), (4, 2));
    fast.load_state(&saved).unwrap();
    assert_eq!(fast.dimensions(), (2, 2));
    assert_eq!(fast.rgb()[0], 42);
}

#[test]
fn mpg_updates_between_runs_invalidate_the_worker_block() {
    let mut m = machine(true, &[]);
    let setup = &mut m.io.setup[1];
    setup.micro = NOP.to_le_bytes().repeat(2048);
    setup.micro[8..16].copy_from_slice(&0x4000_02ff_1001_0801u64.to_le_bytes());
    setup.begin_batch();
    setup.run_vu1(Some(0)).unwrap();
    assert!(setup.defer_write(true, 8, 0x1001_0804).unwrap());
    setup.run_vu1(Some(0)).unwrap();
    setup.end_batch().unwrap();
    assert_eq!(setup.vu.vi[1], 5);
    // Returning ownership also allows the EE to replace the program.
    setup.micro[8..12].copy_from_slice(&0x1001_0808u32.to_le_bytes());
    setup.begin_batch();
    setup.run_vu1(Some(0)).unwrap();
    setup.end_batch().unwrap();
    assert_eq!(setup.vu.vi[1], 13);
}
