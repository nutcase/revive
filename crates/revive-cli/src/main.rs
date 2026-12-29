use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

mod audio;
mod cheat_panel;
mod egui_input;
mod events;
mod frame_clock;
mod hud;
mod input;
mod perf;
mod render;
mod repaint;
mod session;
mod state;
mod wgpu_game;
mod window;

use audio::AudioPlayback;
use cheat_panel::CheatPanel;
use egui_input::EguiInput;
use events::{process_sdl_events, EventLoopAction};
use frame_clock::FrameClock;
use hud::HudToast;
use input::{GameInput, InputState};
use perf::{FrameProfiler, Stage};
use render::{RenderState, UiRenderData};
use revive_cheat::CheatManager;
use revive_core::{CoreInstance, SystemKind, ROM_EXTENSIONS};
use session::{print_session_banner, CheatPaths};
use window::bring_window_to_front;

const PANEL_WIDTH_DEFAULT: f32 = 420.0;
const PANEL_WIDTH_MIN: f32 = 300.0;

#[derive(Debug)]
struct Options {
    rom_path: Option<PathBuf>,
    system: Option<SystemKind>,
    cheat_path: Option<PathBuf>,
    no_audio: bool,
    select_rom: bool,
}

fn ps2_double_resolution() -> bool {
    std::env::var("REVIVE_PS2_SCALE").as_deref() == Ok("2")
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let options = parse_args(std::env::args().skip(1))?;
    let Some(rom_path) = resolve_rom_path(&options) else {
        println!("ROM selection canceled");
        return Ok(());
    };

    let core = CoreInstance::load_rom_with_audio(&rom_path, options.system, !options.no_audio)?;
    let cheat_paths = CheatPaths::resolve(options.cheat_path.as_deref(), core.system(), &rom_path);
    let cheats = if core.system() == SystemKind::PlayStation2 {
        if options.cheat_path.is_some() {
            return Err("PS2 cheats are unavailable".into());
        }
        CheatManager::new()
    } else {
        cheat_paths.load(options.cheat_path.is_some())?
    };

    print_session_banner(&core, &rom_path, cheat_paths.active());
    run_session(core, |core| {
        run_sdl_loop(core, cheats, cheat_paths.active(), &options)
    })
}

fn run_session(
    mut core: CoreInstance,
    run_loop: impl FnOnce(&mut CoreInstance) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let result = run_loop(&mut core);
    if let Err(err) = core.flush_persistent_save() {
        eprintln!("warning: failed to flush persistent save: {err}");
    }
    result
}

fn parse_args<I>(args: I) -> Result<Options, Box<dyn Error>>
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter().peekable();
    if matches!(args.peek().map(String::as_str), Some("run")) {
        args.next();
    }

    let mut rom_path = None;
    let mut system = None;
    let mut cheat_path = None;
    let mut no_audio = false;
    let mut select_rom = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--system" => {
                let value = args.next().ok_or("--system requires a value")?;
                system = Some(
                    SystemKind::parse(&value).ok_or_else(|| format!("unknown system '{value}'"))?,
                );
            }
            "--cheats" => {
                let value = args.next().ok_or("--cheats requires a JSON file path")?;
                cheat_path = Some(PathBuf::from(value));
            }
            "--no-audio" => {
                no_audio = true;
            }
            "--select" => {
                select_rom = true;
            }
            _ if arg.starts_with('-') => return Err(format!("unknown option: {arg}").into()),
            _ => {
                if rom_path.is_some() {
                    return Err("multiple ROM paths provided".into());
                }
                rom_path = Some(PathBuf::from(arg));
            }
        }
    }

    Ok(Options {
        rom_path,
        system,
        cheat_path,
        no_audio,
        select_rom,
    })
}

fn print_usage() {
    println!("Usage:");
    println!(
        "  revive [rom] [--system nes|snes|sg1000|sms|megadrive|pce|gb|gbc|gba|ps1|ps2|n64] [--cheats file.json] [--no-audio]"
    );
    println!(
        "  revive run [rom] [--system nes|snes|sg1000|sms|megadrive|pce|gb|gbc|gba|ps1|ps2|n64] [--cheats file.json] [--no-audio]"
    );
    println!("  revive --select");
    println!();
    println!("If no ROM path is provided, a local file selection dialog opens.");
    println!("Supported ROM extensions: .{}", ROM_EXTENSIONS.join(", ."));
}

fn resolve_rom_path(options: &Options) -> Option<PathBuf> {
    if options.select_rom || options.rom_path.is_none() {
        select_rom_path()
    } else {
        options.rom_path.clone()
    }
}

fn select_rom_path() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Select ROM")
        .add_filter("ROM files", ROM_EXTENSIONS)
        .add_filter(SystemKind::Nes.label(), SystemKind::Nes.dialog_extensions())
        .add_filter(
            SystemKind::Snes.label(),
            SystemKind::Snes.dialog_extensions(),
        )
        .add_filter(
            SystemKind::Sg1000.label(),
            SystemKind::Sg1000.dialog_extensions(),
        )
        .add_filter(
            SystemKind::MasterSystem.label(),
            SystemKind::MasterSystem.dialog_extensions(),
        )
        .add_filter(
            SystemKind::MegaDrive.label(),
            SystemKind::MegaDrive.dialog_extensions(),
        )
        .add_filter(SystemKind::Pce.label(), SystemKind::Pce.dialog_extensions())
        .add_filter(
            SystemKind::PlayStation.label(),
            SystemKind::PlayStation.dialog_extensions(),
        )
        .add_filter(
            SystemKind::PlayStation2.label(),
            SystemKind::PlayStation2.dialog_extensions(),
        )
        .add_filter(
            SystemKind::Nintendo64.label(),
            SystemKind::Nintendo64.dialog_extensions(),
        )
        .add_filter("Game Boy", &["gb", "gbc"])
        .add_filter(
            SystemKind::GameBoyAdvance.label(),
            SystemKind::GameBoyAdvance.dialog_extensions(),
        )
        .pick_file()
}

fn run_sdl_loop(
    core: &mut CoreInstance,
    mut cheats: CheatManager,
    cheat_path: &Path,
    options: &Options,
) -> Result<(), Box<dyn Error>> {
    sdl3::hint::set("SDL_DISABLE_IMMINTRIN_H", "1");
    sdl3::hint::set("SDL_MAC_CTRL_CLICK_EMULATE_RIGHT_CLICK", "0");

    let sdl = sdl3::init().map_err(sdl_error)?;
    // Drop the window before waiting for any pending audio open on shutdown.
    let mut audio = AudioPlayback::new(core, !options.no_audio);
    let mut video = sdl.video().map_err(sdl_error)?;

    let (frame_width, frame_height) = {
        let frame = core.frame();
        (frame.width, frame.height)
    };

    let window_title = format!("Revive - {} - {}", core.system().label(), core.title());
    let (initial_w, initial_h) = RenderState::initial_window_size(frame_width, frame_height);
    let mut window_builder = video.window(&window_title, initial_w, initial_h);
    window_builder
        .position_centered()
        .resizable()
        .high_pixel_density();
    #[cfg(target_os = "macos")]
    window_builder.metal_view();
    let mut window = window_builder
        .build()
        .map_err(|err| io::Error::other(err.to_string()))?;

    bring_window_to_front(&mut window);
    let mut egui_input = EguiInput::new(&window);
    let egui_ctx = egui_input.context();
    let repaint = repaint::RepaintSchedule::default();
    let repaint_callback = repaint.clone();
    egui_ctx.set_request_repaint_callback(move |info| repaint_callback.request_after(info.delay));
    let text_input = video.text_input();
    let mut text_input_active = false;
    text_input.stop(&window);

    let mut render_state = RenderState::new(
        &window,
        frame_width,
        frame_height,
        PANEL_WIDTH_DEFAULT as u32,
        if core.system() == SystemKind::PlayStation2 {
            crate::wgpu_game::RgbFilter::Cubic
        } else {
            crate::wgpu_game::RgbFilter::Nearest
        },
    )?;
    if matches!(
        core.system(),
        SystemKind::PlayStation | SystemKind::PlayStation2 | SystemKind::Nintendo64
    ) {
        render_state.set_display_aspect((4, 3));
    }
    render_state.resize_window_for_panel(&mut window, false);

    let mut event_pump = sdl.event_pump().map_err(sdl_error)?;
    let mut frame_clock = FrameClock::with_rate(core.frame_rate_hz());
    let mut input_state = InputState::default();
    let mut game_input = GameInput::new(&sdl);
    let mut cheat_panel = CheatPanel::new(core.system());
    let mut hud_toast = HudToast::default();
    let mut prev_panel_visible = cheat_panel.is_visible();
    let input_debug = std::env::var_os("REVIVE_INPUT_DEBUG").is_some();
    // Retrying for 12 emulated fields would steal focus for several seconds
    // during a slow PS2 boot. The window was already raised at creation.
    let mut front_retry_frames = if core.system() == SystemKind::PlayStation2 {
        0
    } else {
        12u8
    };
    if let CoreInstance::PlayStation2(ps2) = core {
        ps2.set_double_resolution(ps2_double_resolution())?;
    }
    let mut ps2_status = String::new();
    let started = std::time::Instant::now();
    let mut core_changed = true;
    let mut uploaded_ps2_frame = None;
    let mut was_paused = false;
    let mut profiler = FrameProfiler::from_env();
    let mut pending_event = None;
    let mut redraw_requested = true;

    'running: loop {
        let should_enable_text_input = cheat_panel.is_visible();
        if should_enable_text_input != text_input_active {
            if should_enable_text_input {
                text_input.start(&window);
            } else {
                text_input.stop(&window);
            }
            text_input_active = should_enable_text_input;
        }

        egui_input.update_window_metrics(&window);
        if matches!(
            process_sdl_events(
                &mut event_pump,
                &mut pending_event,
                &mut redraw_requested,
                &video,
                &mut egui_input,
                &egui_ctx,
                core,
                &mut cheat_panel,
                &mut input_state,
                &mut hud_toast,
                input_debug,
                &mut core_changed,
            ),
            EventLoopAction::Exit
        ) {
            break 'running;
        }

        if cheat_panel.is_visible() != prev_panel_visible {
            render_state.resize_window_for_panel(&mut window, cheat_panel.is_visible());
            prev_panel_visible = cheat_panel.is_visible();
        }

        if cheat_panel.controls_open() {
            game_input.preview(&mut cheat_panel.controls, &event_pump);
        }
        if !window.has_input_focus()
            || cheat_panel.controls_open()
            || (cheat_panel.is_visible() && egui_ctx.egui_wants_keyboard_input())
        {
            input_state.clear();
            input::release_input(core);
        } else {
            game_input.sync(core, &event_pump, &mut input_state, &cheat_panel.controls);
        }
        if let CoreInstance::PlayStation2(ps2) = core {
            if ps2.take_audio_reset() {
                // Flush pre-load PCM like a pause, before the first slice can yield.
                audio.update(&sdl, core, true);
                frame_clock.reset();
            }
        }
        let core_started = profiler.start();
        core_changed |= apply_cheats(core, &cheats);
        let mut paused = cheat_panel.is_paused()
            || matches!(core, CoreInstance::PlayStation2(ps2) if ps2.fault().is_some());
        if !paused {
            if let CoreInstance::PlayStation2(ps2) = core {
                // Pump events during the interpreter's long fields. Presentation
                // and frame pacing still happen only at a field boundary.
                match ps2.step_slice() {
                    Ok(false) => {
                        profiler.end(Stage::Core, core_started);
                        continue;
                    }
                    Ok(true) => {}
                    Err(error) if ps2.fault().is_some() => {
                        eprintln!("PS2 stopped: {error}");
                        paused = true;
                        hud_toast.show("PS2 stopped. Load a state to resume.");
                    }
                    Err(error) => return Err(error.into()),
                }
                let status = if let Some(error) = ps2.fault() {
                    format!(" - Stopped (load a state) - {error}")
                } else if ps2.halted() {
                    " - BREAK".to_owned()
                } else if ps2.waiting_for_video() {
                    format!(
                        " - Booting ({}s, {} sectors read)",
                        started.elapsed().as_secs(),
                        ps2.sectors_read()
                    )
                } else {
                    String::new()
                };
                if status != ps2_status {
                    window.set_title(&format!("{window_title}{status}"))?;
                    ps2_status = status;
                }
                // Audio and input still advance every field. Only the
                // completed 2x scanout is stable between GS redraws.
                let frame = ps2.enhanced_frame_id();
                core_changed |= frame.is_none() || frame != uploaded_ps2_frame;
            } else {
                core.step_frame()?;
                core_changed = true;
            }
        }
        core_changed |= apply_cheats(core, &cheats);

        profiler.end(Stage::Core, core_started);
        let audio_started = profiler.start();
        if !paused || !was_paused {
            audio.update(&sdl, core, paused);
        }
        was_paused = paused;
        profiler.end(Stage::Audio, audio_started);
        let upload_started = profiler.start();

        let minimized = window.is_minimized();
        redraw_requested |= core_changed;
        if core_changed && !minimized {
            render_state.upload_core_frame(core, &mut window, cheat_panel.is_visible());
            if let CoreInstance::PlayStation2(ps2) = core {
                uploaded_ps2_frame = ps2.enhanced_frame_id();
            }
            cheat_panel.invalidate_memory();
            core_changed = false;
        }

        profiler.end(Stage::Upload, upload_started);
        let presented = !minimized
            && (redraw_requested
                || (!paused
                    && (uploaded_ps2_frame.is_none()
                        || cheat_panel.is_visible()
                        || hud_toast.is_visible()))
                || repaint.due());
        if presented {
            redraw_requested = false;
            repaint.begin_frame();
            let draw_ui = cheat_panel.is_visible() || hud_toast.is_visible();
            if draw_ui {
                let ui_started = profiler.start();
                let ctx = egui_input.begin_frame(&window);
                let mut pending_writes = Vec::new();
                let mut resize_for_panel = false;
                let mut panel_width_pixels = 0;
                if cheat_panel.is_visible() {
                    #[allow(deprecated)]
                    let panel_resp = egui::SidePanel::right("cheat_panel")
                        .resizable(true)
                        .min_width(PANEL_WIDTH_MIN)
                        .default_width(PANEL_WIDTH_DEFAULT)
                        .show(&ctx, |ui| {
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    pending_writes = cheat_panel.show_panel(
                                        ui,
                                        core,
                                        &mut cheats,
                                        Some(cheat_path),
                                    );
                                });
                        });
                    let width_points = panel_resp.response.rect.width();
                    panel_width_pixels = (width_points * ctx.pixels_per_point()).ceil() as u32;
                    let actual_w = egui_input.panel_width_window_units(width_points);
                    if actual_w != render_state.panel_width_window_units() {
                        render_state.set_panel_width_window_units(actual_w);
                        resize_for_panel = true;
                    }
                }
                hud_toast.draw(&ctx);

                let full_output = egui_input.end_frame(&mut video);
                let primitives = egui_input.tessellate(&full_output);
                profiler.end(Stage::Ui, ui_started);
                let present_started = profiler.start();
                render_state.present_frame(
                    &window,
                    Some(UiRenderData {
                        textures_delta: &full_output.textures_delta,
                        primitives: &primitives,
                        pixels_per_point: full_output.pixels_per_point,
                        panel_width_pixels,
                    }),
                )?;

                profiler.end(Stage::Present, present_started);
                // The UI geometry above belongs to the old surface size. Resize
                // only after presenting it, then lay out again next frame.
                if resize_for_panel {
                    render_state.resize_window_for_panel(&mut window, true);
                    redraw_requested = true;
                }
                for write in pending_writes {
                    core_changed |=
                        core.write_memory_byte(&write.region, write.offset, write.value);
                }
            } else {
                let present_started = profiler.start();
                render_state.present_frame(&window, None)?;
                profiler.end(Stage::Present, present_started);
            }
        }

        if front_retry_frames > 0 {
            bring_window_to_front(&mut window);
            front_retry_frames -= 1;
        }
        let wait_started = profiler.start();
        if cheat_panel.is_paused()
            || matches!(core, CoreInstance::PlayStation2(ps2) if ps2.fault().is_some())
        {
            // Immediate egui animation requests must not turn pause into a
            // busy loop. Pace actual redraws at the native frame rate.
            if presented {
                frame_clock.wait();
            }
            // Preserve the waking event for the next iteration; never consume
            // and discard the first key, click, expose or quit event.
            let timeout = if (core_changed || redraw_requested) && !minimized {
                std::time::Duration::ZERO
            } else {
                repaint.wait_timeout(minimized)
            };
            pending_event = event_pump.wait_event_timeout(timeout);
            if matches!(core, CoreInstance::PlayStation2(_)) {
                frame_clock.reset();
            }
        } else if matches!(core, CoreInstance::PlayStation2(ps2) if !ps2.halted()) {
            frame_clock.wait_ps2_field();
        } else {
            frame_clock.wait();
        }
        profiler.end(Stage::Wait, wait_started);
        profiler.finish_frame();
    }

    Ok(())
}

fn apply_cheats(core: &mut CoreInstance, cheats: &CheatManager) -> bool {
    let mut changed = false;
    for entry in cheats.enabled_entries() {
        let offset = entry.offset as usize;
        if core
            .read_memory(&entry.region)
            .and_then(|bytes| bytes.get(offset))
            != Some(&entry.value)
        {
            changed |= core.write_memory_byte(&entry.region, offset, entry.value);
        }
    }
    changed
}

fn sdl_error(message: sdl3::Error) -> io::Error {
    io::Error::other(message.to_string())
}

#[cfg(test)]
fn test_core() -> CoreInstance {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "revive-test-{}-{}.sg",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, [0u8; 16384]).unwrap();
    let core = CoreInstance::load_rom(&path, Some(SystemKind::Sg1000)).unwrap();
    std::fs::remove_file(path).unwrap();
    core
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_flushes_battery_on_success_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.nes");
        // iNES mapper 1 with battery-backed PRG RAM.
        let mut rom = vec![0; 16 + 0x8000];
        rom[..7].copy_from_slice(b"NES\x1a\x02\x00\x12");
        std::fs::write(&path, rom).unwrap();
        let save = path.with_extension("sav");
        std::fs::write(&save, [0; 8192]).unwrap();

        for (fail, value) in [(false, 42), (true, 73)] {
            let core = CoreInstance::load_rom(&path, None).unwrap();
            let result = run_session(core, |core| {
                assert!(core.write_memory_byte("prg_ram", 0, value));
                if fail {
                    return Err("frame failed".into());
                }
                Ok(())
            });
            if fail {
                assert_eq!(result.unwrap_err().to_string(), "frame failed");
            } else {
                result.unwrap();
            }
            assert_eq!(std::fs::read(&save).unwrap()[0], value);
        }
    }

    #[test]
    fn cheats_only_invalidate_when_memory_changes() {
        let mut core = test_core();
        let mut cheats = CheatManager::new();
        cheats.add("wram", 0, 42, "test".into());
        assert!(apply_cheats(&mut core, &cheats));
        assert_eq!(core.read_memory("wram").unwrap()[0], 42);
        assert!(!apply_cheats(&mut core, &cheats));
        core.write_memory_byte("wram", 0, 3);
        assert!(apply_cheats(&mut core, &cheats));
    }
}
