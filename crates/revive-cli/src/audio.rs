use std::error::Error;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use revive_core::CoreInstance;
use sdl3::audio::{AudioDevice, AudioDeviceID, AudioFormat, AudioSpec, AudioStreamOwner};
use sdl3::sys::audio::{SDL_OpenAudioDevice, SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK};

mod stretch;

struct AudioOutput {
    stretch: Option<stretch::Stretch>,
    stream: AudioStreamOwner,
    // The bound device must outlive the stream.
    _device: AudioDevice,
    source: revive_core::AudioSpec,
    playing: bool,
    underruns: usize,
    source_gaps: usize,
    overflows: usize,
    refill_ms: usize,
    debug: bool,
}

// SDL_GetAudioStreamQueued counts unconverted input bytes. The device can
// have a different rate, channel count and sample format (e.g. 44.1 kHz f32).
fn queued_bytes_for_ms(source: revive_core::AudioSpec, ms: usize) -> usize {
    source.sample_rate_hz as usize * source.channels as usize * size_of::<i16>() * ms / 1000
}

const RETRY_DELAY: Duration = Duration::from_secs(5);

enum PlaybackState {
    Disabled,
    Waiting(Instant),
    Opening(AudioStartup),
    Ready(AudioOutput),
}

pub(crate) struct AudioPlayback {
    state: PlaybackState,
    scratch: Vec<i16>,
    ps2: bool,
}

impl AudioPlayback {
    pub(crate) fn new(core: &mut CoreInstance, enabled: bool) -> Self {
        let state = if enabled {
            core.configure_audio_output(core.audio_spec().sample_rate_hz);
            PlaybackState::Waiting(Instant::now())
        } else {
            PlaybackState::Disabled
        };
        Self {
            state,
            scratch: Vec::new(),
            ps2: matches!(core, CoreInstance::PlayStation2(_)),
        }
    }

    pub(crate) fn update(&mut self, sdl: &sdl3::Sdl, core: &mut CoreInstance, paused: bool) {
        if !paused {
            // Discard unavailable frames rather than queuing stale audio for recovery.
            core.drain_audio_i16(&mut self.scratch);
        }
        if let Err(err) = self.try_update(sdl, core.audio_spec(), paused) {
            eprintln!(
                "warning: audio unavailable ({err}), continuing silently. Retrying default output in {}s",
                RETRY_DELAY.as_secs()
            );
            self.state = PlaybackState::Waiting(Instant::now() + RETRY_DELAY);
        }
        self.scratch.clear();
    }

    fn try_update(
        &mut self,
        sdl: &sdl3::Sdl,
        source: revive_core::AudioSpec,
        paused: bool,
    ) -> Result<(), Box<dyn Error>> {
        match &mut self.state {
            PlaybackState::Waiting(retry_at) if Instant::now() >= *retry_at => {
                self.state = PlaybackState::Opening(AudioStartup::start(sdl, source, self.ps2)?);
            }
            PlaybackState::Opening(startup) if startup.is_finished() => {
                self.state = PlaybackState::Ready(startup.finish()?);
            }
            _ => {}
        }
        if let PlaybackState::Ready(output) = &mut self.state {
            if paused {
                output.clear()?;
            } else {
                output.feed(&self.scratch)?;
            }
        }
        Ok(())
    }
}

// Opening a disconnected display's audio device can block in CoreAudio for
// several seconds. Keep pumping events and draining PCM while SDL opens it.
struct AudioStartup {
    ps2: bool,
    audio: sdl3::AudioSubsystem,
    source: revive_core::AudioSpec,
    worker: Option<JoinHandle<Result<AudioDeviceID, sdl3::Error>>>,
}

fn playback_spec(source: revive_core::AudioSpec) -> AudioSpec {
    AudioSpec {
        freq: Some(source.sample_rate_hz as i32),
        channels: Some(source.channels as i32),
        format: Some(AudioFormat::s16_sys()),
    }
}

fn open_default_device(spec: AudioSpec) -> Result<AudioDeviceID, sdl3::Error> {
    // SAFETY: SDL_OpenAudioDevice is thread-safe. The spec lives through the
    // call and AudioStartup joins the worker before releasing the subsystem.
    // Only the device ID crosses threads, never SDL's main-thread RAII types.
    let opened = unsafe { SDL_OpenAudioDevice(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec.into()) };
    if opened.0 == 0 {
        Err(sdl3::get_error())
    } else {
        Ok(AudioDeviceID::Device(opened))
    }
}

impl AudioStartup {
    fn start(
        sdl: &sdl3::Sdl,
        source: revive_core::AudioSpec,
        ps2: bool,
    ) -> Result<Self, Box<dyn Error>> {
        // CoreAudio queues multiple device buffers beyond SDL's stream.
        // Keep those callbacks short and respect an explicit SDL override.
        #[cfg(target_os = "macos")]
        if ps2 {
            sdl3::hint::set_with_priority(
                "SDL_AUDIO_DEVICE_SAMPLE_FRAMES",
                "256",
                &sdl3::hint::Hint::Default,
            );
        }
        let audio = sdl.audio()?;
        let worker = std::thread::Builder::new()
            .name("audio-open".into())
            .spawn(move || open_default_device(playback_spec(source)))?;
        Ok(Self {
            ps2,
            audio,
            source,
            worker: Some(worker),
        })
    }

    fn is_finished(&self) -> bool {
        self.worker.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn join(&mut self) -> Result<AudioDevice, Box<dyn Error>> {
        let id = self
            .worker
            .take()
            .ok_or("audio device worker already joined")?
            .join()
            .map_err(|_| "audio device worker panicked")??;
        Ok(AudioDevice::new(id, self.audio.clone()))
    }

    fn finish(&mut self) -> Result<AudioOutput, Box<dyn Error>> {
        let device = self.join()?;
        let source = self.source;
        // Bind the stream to the device we already opened. SDL converts from
        // the core's native PCM to the playback device's format.
        let stream = self
            .audio
            .new_playback_stream(&playback_spec(source), None)?;
        device.bind_stream(&stream)?;
        stream.pause()?;
        println!(
            "Audio source: {} Hz, {} ch, output: {}",
            source.sample_rate_hz,
            source.channels,
            device.name().unwrap_or_default()
        );
        Ok(AudioOutput {
            stretch: self.ps2.then(stretch::Stretch::default),
            stream,
            _device: device,
            source,
            playing: false,
            underruns: 0,
            source_gaps: 0,
            overflows: 0,
            refill_ms: 50,
            debug: std::env::var_os("REVIVE_AUDIO_DEBUG").is_some(),
        })
    }
}

impl Drop for AudioStartup {
    fn drop(&mut self) {
        // An early quit must close a late device before SDL shuts down.
        if self.worker.is_some() {
            let _ = self.join();
        }
    }
}

impl AudioOutput {
    fn clear(&mut self) -> Result<(), sdl3::Error> {
        if let Some(s) = &mut self.stretch {
            s.reset();
        }
        self.stream.pause()?;
        self.stream.clear()?;
        self.playing = false;
        Ok(())
    }

    fn feed(&mut self, samples: &[i16]) -> Result<(), sdl3::Error> {
        let queued = self.stream.queued_bytes()? as usize;
        if self.playing && queued == 0 {
            // Never stretch a gap that has already elapsed on the device.
            if let Some(s) = &mut self.stretch {
                s.reset();
            }
            if samples.is_empty() {
                // Games can stop the AI DMA entirely during scene transitions.
                self.source_gaps += 1;
            } else {
                self.underruns += 1;
                if self.stretch.is_none() {
                    self.refill_ms = (self.refill_ms + 25).min(100);
                }
                if self.debug {
                    eprintln!(
                        "Audio buffer empty #{}; refilling {} ms",
                        self.underruns, self.refill_ms
                    );
                }
            }
            // Preserve the stream's resampler history across an empty queue.
            self.stream.pause()?;
            self.playing = false;
        } else if queued > queued_bytes_for_ms(self.source, 250) {
            self.overflows += 1;
            if self.debug {
                eprintln!(
                    "Audio buffer overflow #{} ({queued} queued bytes)",
                    self.overflows
                );
            }
            // Recover from a stalled device without leaving seconds of stale audio.
            self.clear()?;
        }
        if !samples.is_empty() {
            let samples = if let Some(s) = &mut self.stretch {
                s.block(samples, queued / (2 * size_of::<i16>()), Instant::now())
            } else {
                samples
            };
            self.stream.put_data_i16(samples)?;
        }
        // A 50 ms refill holds three PS2 fields. Only unstretched streams
        // grow this reserve on underruns.
        if !self.playing
            && self.stream.queued_bytes()? as usize
                >= queued_bytes_for_ms(self.source, self.refill_ms)
        {
            self.stream.resume()?;
            self.playing = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_limits_count_source_pcm_bytes() {
        let snes = revive_core::AudioSpec {
            sample_rate_hz: 32_000,
            channels: 2,
        };
        assert_eq!(queued_bytes_for_ms(snes, 50), 6400);
        assert_eq!(queued_bytes_for_ms(snes, 250), 32000);
        let mono = revive_core::AudioSpec {
            sample_rate_hz: 44_100,
            channels: 1,
        };
        assert_eq!(queued_bytes_for_ms(mono, 50), 4410);
    }

    #[test]
    fn megadrive_keeps_running_until_default_audio_recovers() {
        // SDL initialization is process-global and thread-affine. Isolate the
        // dummy driver from the gamepad test and the user's real audio output.
        const CHILD: &str = "REVIVE_AUDIO_RECOVERY_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .env("SDL_AUDIO_DRIVER", "dummy")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let sdl = sdl3::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loop.md");
        let mut rom = vec![0; 0x400];
        rom[4..8].copy_from_slice(&0x200_u32.to_be_bytes());
        rom[0x200..0x202].copy_from_slice(&[0x60, 0xfe]); // BRA.S to self
        std::fs::write(&path, rom).unwrap();
        let mut core = CoreInstance::load_rom(&path, None).unwrap();

        let mut playback = AudioPlayback::new(&mut core, false);
        playback.update(&sdl, &mut core, false);
        assert!(matches!(playback.state, PlaybackState::Disabled));

        // Hold the open in flight for several frames, then return the error
        // observed on a display whose audio hardware stopped responding.
        let (release, wait) = std::sync::mpsc::channel();
        let mut playback = AudioPlayback::new(&mut core, true);
        playback.state = PlaybackState::Opening(AudioStartup {
            ps2: false,
            audio: sdl.audio().unwrap(),
            source: core.audio_spec(),
            worker: Some(std::thread::spawn(move || {
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                sdl3::set_error("CoreAudio error (AudioQueueStart): 1937010544").unwrap();
                Err(sdl3::get_error())
            })),
        });
        for _ in 0..4 {
            core.step_frame().unwrap();
            playback.update(&sdl, &mut core, false);
            assert!(matches!(playback.state, PlaybackState::Opening(_)));
        }
        release.send(()).unwrap();
        let poll = |playback: &mut AudioPlayback, core: &mut CoreInstance| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while matches!(playback.state, PlaybackState::Opening(_)) {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
                playback.update(&sdl, core, false);
            }
        };
        poll(&mut playback, &mut core);
        core.step_frame().unwrap();
        playback.update(&sdl, &mut core, false);
        assert!(matches!(playback.state, PlaybackState::Waiting(at) if at > Instant::now()));
        let mut remaining = Vec::new();
        core.drain_audio_i16(&mut remaining);
        assert!(remaining.is_empty());

        playback.state = PlaybackState::Waiting(Instant::now());
        playback.update(&sdl, &mut core, false);
        poll(&mut playback, &mut core);
        let PlaybackState::Ready(output) = &playback.state else {
            panic!("expected recovery on dummy device")
        };
        assert_eq!(output.stream.queued_bytes().unwrap(), 0);
        for _ in 0..5 {
            core.step_frame().unwrap();
            playback.update(&sdl, &mut core, false);
        }
        assert!(matches!(&playback.state, PlaybackState::Ready(output) if output.playing));
        playback.update(&sdl, &mut core, true);
        assert!(matches!(&playback.state, PlaybackState::Ready(output)
            if !output.playing && output.stream.queued_bytes().unwrap() == 0));
    }

    #[test]
    fn ps2_underrun_discards_stall_and_keeps_three_field_refill() {
        const CHILD: &str = "REVIVE_PS2_AUDIO_UNDERRUN_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .env("SDL_AUDIO_DRIVER", "dummy")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let sdl = sdl3::init().unwrap();
        let source = revive_core::AudioSpec {
            sample_rate_hz: 48_000,
            channels: 2,
        };
        let mut output = AudioStartup::start(&sdl, source, true)
            .unwrap()
            .finish()
            .unwrap();
        let field = [42; 1600];
        // Simulate a long stall with the device queue already drained.
        output.stretch.as_mut().unwrap().block(
            &field,
            0,
            Instant::now() - Duration::from_millis(400),
        );
        output.playing = true;
        output.feed(&field).unwrap();
        assert_eq!(output.underruns, 1);
        assert_eq!(
            output.stream.queued_bytes().unwrap() as usize,
            size_of_val(&field)
        );
        output.feed(&field).unwrap();
        assert!(!output.playing);
        output.feed(&field).unwrap();
        assert!(output.playing);
        assert_eq!(output.refill_ms, 50);
    }

    #[test]
    #[ignore = "plays a local ROM through the real SDL audio device; set REVIVE_AUDIO_TEST_ROM"]
    fn local_rom_audio_delivery() {
        let path =
            std::fs::canonicalize(std::env::var_os("REVIVE_AUDIO_TEST_ROM").unwrap()).unwrap();
        // Run this opt-in test alone: the temporary working directory isolates saves.
        let old_dir = std::env::current_dir().unwrap();
        let save_dir =
            std::env::temp_dir().join(format!("revive-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&save_dir).unwrap();
        std::env::set_current_dir(&save_dir).unwrap();
        let sdl = sdl3::init().unwrap();
        let mut core = CoreInstance::load_rom(&path, None).unwrap();
        let source = core.audio_spec();
        core.configure_audio_output(source.sample_rate_hz);
        let ps2 = matches!(core, CoreInstance::PlayStation2(_));
        let mut output = AudioStartup::start(&sdl, source, ps2)
            .unwrap()
            .finish()
            .unwrap();
        if let CoreInstance::PlayStation2(adapter) = &mut core {
            assert!(output.stretch.is_some());
            adapter
                .set_double_resolution(std::env::var("REVIVE_PS2_SCALE").as_deref() != Ok("1"))
                .unwrap();
            if let Some(slot) = std::env::var_os("REVIVE_AUDIO_TEST_PS2_SLOT") {
                let slot = slot.to_str().unwrap().parse::<u8>().unwrap();
                std::env::set_current_dir(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
                )
                .unwrap();
                core.load_state_from_slot(slot).unwrap();
                std::env::set_current_dir(&save_dir).unwrap();
            }
        }
        if std::env::var_os("REVIVE_AUDIO_TEST_MUTE").is_some() {
            output.stream.set_gain(0.0).unwrap();
        }
        let (input, device) = output.stream.get_format().unwrap();
        let input = input.unwrap();
        println!("SDL formats: {input:?} -> {device:?}");
        assert_eq!(input.freq, Some(output.source.sample_rate_hz as i32));
        assert_eq!(input.channels, Some(output.source.channels as i32));
        assert_eq!(input.format, Some(AudioFormat::s16_sys()));
        // Startup and explicit pause must buffer, even when samples are ready.
        assert!(output.stream.device_paused().unwrap());
        let short_block = queued_bytes_for_ms(output.source, 10) / size_of::<i16>();
        output.feed(&vec![0; short_block]).unwrap();
        assert!(!output.playing);
        assert!(output.stream.device_paused().unwrap());
        output.clear().unwrap();
        assert_eq!(output.stream.queued_bytes().unwrap(), 0);
        let mut clock = crate::frame_clock::FrameClock::with_rate(core.frame_rate_hz());
        let mut scratch = vec![];
        let mut empty = 0;
        let mut delivered_samples = 0usize;
        let mut active_frames = 0;
        let frames: usize = std::env::var("REVIVE_AUDIO_TEST_FRAMES")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(900);
        let mut max_core_ms = 0.0f64;
        let mut queue_ms = Vec::new();
        let start = Instant::now();
        for frame in 0..frames {
            let tick = Instant::now();
            core.step_frame().unwrap();
            max_core_ms = max_core_ms.max(tick.elapsed().as_secs_f64() * 1000.0);
            let queued = output.stream.queued_bytes().unwrap();
            if output.playing {
                queue_ms.push(queued as f64 * 1000.0 / queued_bytes_for_ms(source, 1000) as f64);
            }
            if queued == 0 {
                empty += 1;
            }
            if frame % 60 == 0 {
                println!("audio frame={frame} queued={queued} empty={empty} max_core_ms={max_core_ms:.2} elapsed={:.3}", start.elapsed().as_secs_f64());
            }
            core.drain_audio_i16(&mut scratch);
            delivered_samples += scratch.len();
            active_frames += usize::from(scratch.iter().any(|&s| s != 0));
            if queued == 0 || scratch.is_empty() {
                println!(
                    "audio gap frame={frame} samples={} playing={} core_ms={:.2}",
                    scratch.len(),
                    output.playing,
                    tick.elapsed().as_secs_f64() * 1000.0
                );
            }
            output.feed(&scratch).unwrap();
            scratch.clear();
            if ps2 {
                clock.wait_ps2_field();
            } else {
                clock.wait();
            }
        }
        if !queue_ms.is_empty() {
            queue_ms.sort_by(f64::total_cmp);
            println!(
                "SDL queue before feed (ms): median={:.1} p95={:.1}",
                queue_ms[queue_ms.len() / 2],
                queue_ms[queue_ms.len() * 95 / 100]
            );
        }
        println!(
            "audio delivery: empty={empty}/{frames} underruns={} source_gaps={} overflows={} refill_ms={} samples={delivered_samples} active_frames={active_frames} max_core_ms={max_core_ms:.2}",
            output.underruns, output.source_gaps, output.overflows, output.refill_ms
        );
        assert!(delivered_samples > 0);
        if core.system() == revive_core::SystemKind::Snes {
            // Allow for fractional samples and the rounded video refresh rate.
            let expected = frames as f64 * input.freq.unwrap() as f64 / core.frame_rate_hz();
            let actual = delivered_samples as f64 / input.channels.unwrap() as f64;
            assert!(
                (actual - expected).abs() < 1.0 + expected * 0.0001,
                "expected {expected} PCM frames at the SDL input rate, received {actual}"
            );
            assert_eq!(output.overflows, 0);
        }
        drop(core);
        std::env::set_current_dir(old_dir).unwrap();
        std::fs::remove_dir_all(save_dir).unwrap();
    }
}
