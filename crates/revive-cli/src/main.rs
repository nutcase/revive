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

fn ps2_render_scale() -> revive_core::Ps2RenderScale {
    use revive_core::Ps2RenderScale;
    match std::env::var("REVIVE_PS2_SCALE").as_deref() {
        Ok("2x1") => Ps2RenderScale::Horizontal2x,
        Ok("2") => Ps2RenderScale::Double,
        _ => Ps2RenderScale::Native,
    }
}

fn ps2_filter(scale: revive_core::Ps2RenderScale, filter: Option<&str>) -> wgpu_game::RgbFilter {
    match (scale, filter) {
        (revive_core::Ps2RenderScale::Native, None | Some("fxaa-cas")) => {
            wgpu_game::RgbFilter::FxaaCas
        }
        _ => wgpu_game::RgbFilter::Cubic,
    }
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
    let cheats = cheat_paths.load(options.cheat_path.is_some())?;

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

#[derive(Default)]
struct NativeFrame {
    width: usize,
    pixels: Vec<u8>,
}

impl NativeFrame {
    fn update(&mut self, width: usize, rgb: &[u8]) -> bool {
        if self.width == width && self.pixels == rgb {
            return false;
        }
        self.width = width;
        self.pixels.clear();
        self.pixels.extend_from_slice(rgb);
        true
    }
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
            ps2_filter(
                ps2_render_scale(),
                std::env::var("REVIVE_PS2_FILTER").ok().as_deref(),
            )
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
        ps2.set_render_scale(ps2_render_scale())?;
    }
    let mut ps2_status = String::new();
    let started = std::time::Instant::now();
    let mut core_changed = true;
    let mut uploaded_ps2_frame = None;
    let mut native_ps2_frame = NativeFrame::default();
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
                // A loaded state may hit the same fault before the next field.
                // Treat it as a new stop even if the error text is identical.
                if !ps2_status.is_empty() {
                    window.set_title(&window_title)?;
                    ps2_status.clear();
                }
                native_ps2_frame.pixels.clear();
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
                // Several short slices can fit between input polls. Stop
                // immediately at a field boundary, fault or long slice.
                let poll = std::time::Instant::now();
                let result = loop {
                    match ps2.step_slice() {
                        Ok(false) if poll.elapsed() < std::time::Duration::from_millis(2) => {
                            continue
                        }
                        result => break result,
                    }
                };
                match result {
                    Ok(false) => {
                        profiler.end(Stage::Core, core_started);
                        continue;
                    }
                    Ok(true) => {}
                    Err(_) if ps2.fault().is_some() => paused = true,
                    Err(error) => return Err(error.into()),
                }
                // Even a repeated field can have fresh EE memory and audio.
                cheat_panel.invalidate_memory();
                let frame = ps2.enhanced_frame_id();
                if let Some(id) = frame {
                    native_ps2_frame.pixels.clear();
                    core_changed |= uploaded_ps2_frame != Some(id);
                } else {
                    // Native pixels may change mid-packet without advancing
                    // the GS frame counter. Compare the actual scanout.
                    let view = ps2.frame();
                    core_changed |= native_ps2_frame.update(view.width, view.data);
                }
            } else {
                core.step_frame()?;
                core_changed = true;
            }
        }
        // A deferred GS error can also surface during a save/load shortcut,
        // before the execution loop runs. Report that stop just once.
        if let CoreInstance::PlayStation2(ps2) = core {
            let status = if let Some(error) = ps2.fault() {
                let recovery = if matches!(ps2.recovery_result(), Some(Ok(_))) {
                    format!("Recovery saved ({} to load)", state::RECOVERY_KEY)
                } else {
                    "Recovery save failed".to_owned()
                };
                let status = format!(" - Stopped - {recovery} - {error}");
                if status != ps2_status {
                    eprintln!("PS2 stopped: {error}");
                    match ps2.recovery_result() {
                        Some(Ok(path)) => eprintln!("PS2 recovery saved: {}", path.display()),
                        Some(Err(err)) => eprintln!("PS2 recovery save failed: {err}"),
                        None => {}
                    }
                    hud_toast.show(format!("PS2 stopped. {recovery}"));
                }
                status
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
                    && (!matches!(core, CoreInstance::PlayStation2(_))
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
    // PS2 can pause between slices or fault during a field. Only freeze
    // at a field boundary, both before and after running the guest.
    if matches!(core, CoreInstance::PlayStation2(ps2) if !ps2.at_field_start() || ps2.fault().is_some())
    {
        return false;
    }
    let mut changed = false;
    for entry in cheats.enabled_entries() {
        let offset = entry.offset as usize;
        if !entry.width.fits(entry.value)
            || (entry.width != revive_cheat::Width::Byte
                && core.system() != SystemKind::PlayStation2)
        {
            continue;
        }
        let bytes = entry.value.to_le_bytes();
        let bytes = &bytes[..entry.width.len_bytes()];
        // Reject a truncated range before writing even the first byte.
        let Some(current) = core
            .read_memory(&entry.region)
            .and_then(|ram| ram.get(offset..)?.get(..bytes.len()))
        else {
            continue;
        };
        if current != bytes {
            for (i, &byte) in bytes.iter().enumerate() {
                changed |= core.write_memory_byte(&entry.region, offset + i, byte);
            }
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
    fn ps2_defaults_to_fxaa_cas_only_at_native_scale() {
        use revive_core::Ps2RenderScale::{Double, Horizontal2x, Native};
        use wgpu_game::RgbFilter::{Cubic, FxaaCas};
        assert!(matches!(ps2_filter(Native, None), FxaaCas));
        assert!(matches!(ps2_filter(Native, Some("fxaa-cas")), FxaaCas));
        assert!(matches!(ps2_filter(Native, Some("off")), Cubic));
        for scale in [Horizontal2x, Double] {
            assert!(matches!(ps2_filter(scale, None), Cubic));
            assert!(matches!(ps2_filter(scale, Some("fxaa-cas")), Cubic));
        }
    }

    #[test]
    fn native_frame_skips_only_identical_scanouts() {
        let mut last = NativeFrame::default();
        assert!(last.update(2, &[0; 6]));
        assert!(!last.update(2, &[0; 6]));
        assert!(last.update(1, &[0; 6]));
        assert!(last.update(1, &[0, 0, 0, 0, 0, 1]));
    }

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

    fn check_ps2_cheats(core: &mut CoreInstance) {
        use revive_cheat::Width;
        crate::cheat_panel::tests::check_ps2_panel(core);
        let len = 32 * 1024 * 1024;
        let region = &core.memory_regions()[0];
        assert!(region.writable && region.id == "ram" && region.len == len);
        assert!(!core.write_memory_byte("ram", len, 0));
        assert!(core.read_memory("bios").is_none());
        assert!(!core.write_memory_byte("bios", 0, 0));
        let offset = len - 8;
        let original = core.read_memory("ram").unwrap()[offset..].to_vec();
        let mut cheats = CheatManager::new();
        cheats.add_value("ram", offset as u32, Width::Word, 0x89abcdef, "word".into());
        cheats.add_value(
            "ram",
            (offset + 4) as u32,
            Width::Half,
            0x1234,
            "half".into(),
        );
        cheats.add("ram", (offset + 6) as u32, 42, "byte".into());
        cheats.add_value(
            "ram",
            (offset + 7) as u32,
            Width::Half,
            0xbeef,
            "truncated".into(),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cheats.json");
        cheats.save_to_file(&path).unwrap();
        let paths = CheatPaths::resolve(Some(&path), core.system(), Path::new("disc.iso"));
        let mut cheats = paths.load(true).unwrap();
        assert!(apply_cheats(core, &cheats));
        assert_eq!(
            &core.read_memory("ram").unwrap()[offset..],
            &[0xef, 0xcd, 0xab, 0x89, 0x34, 0x12, 42, original[7]]
        );
        assert!(!apply_cheats(core, &cheats));
        let mut search = revive_cheat::CheatSearch::new(len);
        search.set_width(Width::Word);
        search.apply_filter(
            revive_cheat::SearchFilter::Equal(0x89abcdef),
            core.read_memory("ram").unwrap(),
        );
        core.write_memory_byte("ram", offset, 0);
        search.apply_filter(
            revive_cheat::SearchFilter::Decreased,
            core.read_memory("ram").unwrap(),
        );
        assert_eq!(search.candidate_count(), 1);
        assert_eq!(search.candidate(0), Some(offset as u32));
        assert!(apply_cheats(core, &cheats));
        cheats.entries[0].enabled = false;
        core.write_memory_byte("ram", offset, 0);
        assert!(!apply_cheats(core, &cheats));
        for (i, byte) in original.into_iter().enumerate() {
            core.write_memory_byte("ram", offset + i, byte);
        }
    }

    #[test]
    fn ps2_cheats_roundtrip_freeze_and_reject_partial_writes() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("disc.iso");
        let mut disc = vec![0; 17 * 2048];
        let pvd = &mut disc[16 * 2048..];
        pvd[..7].copy_from_slice(b"\x01CD001\x01");
        pvd[80] = 17;
        pvd[87] = 17;
        pvd[128..132].copy_from_slice(&[0, 8, 8, 0]);
        std::fs::write(&iso, disc).unwrap();
        std::fs::write(
            dir.path().join("OpenPS2BIOS-0.8-revive-v2.bin"),
            vec![0; 4 * 1024 * 1024],
        )
        .unwrap();
        let mut core = CoreInstance::load_rom(&iso, None).unwrap();
        check_ps2_cheats(&mut core);
        let CoreInstance::PlayStation2(ps2) = &mut core else {
            unreachable!()
        };
        assert!(!ps2.step_slice().unwrap());
        let mut cheats = CheatManager::new();
        let old = core.read_memory("ram").unwrap()[0];
        cheats.add("ram", 0, !old, "mid-field".into());
        assert!(!apply_cheats(&mut core, &cheats));
        assert_eq!(core.read_memory("ram").unwrap()[0], old);
    }

    #[test]
    #[ignore = "requires a local PS2 ISO and slot 1"]
    fn local_ps2_cheats() {
        let iso = std::env::var_os("REVIVE_PS2_TEST_ISO").unwrap();
        let mut core = CoreInstance::load_rom(Path::new(&iso), None).unwrap();
        // Cargo starts tests in the crate directory. Run this opt-in test alone.
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).unwrap();
        let loaded = core.load_state_from_slot(1);
        std::env::set_current_dir(old).unwrap();
        loaded.unwrap();
        // A real slot may resume between slices. The frontend only
        // freezes RAM at field boundaries, so finish the partial field.
        let CoreInstance::PlayStation2(ps2) = &mut core else {
            unreachable!()
        };
        if !ps2.at_field_start() {
            ps2.step_frame().unwrap();
            assert!(ps2.at_field_start());
        }
        check_ps2_cheats(&mut core);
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
