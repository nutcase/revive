use std::error::Error;
use std::io;

use revive_core::CoreInstance;
use sdl3::audio::{AudioFormat, AudioSpec, AudioStreamOwner};

pub(crate) struct AudioOutput {
    stream: AudioStreamOwner,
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

impl AudioOutput {
    pub(crate) fn clear(&mut self) {
        let _ = self.stream.pause();
        let _ = self.stream.clear();
        self.playing = false;
    }
}

pub(crate) fn open_audio_output(
    sdl: &sdl3::Sdl,
    core: &mut CoreInstance,
) -> Result<AudioOutput, Box<dyn Error>> {
    let audio = sdl.audio().map_err(sdl_error)?;
    let source = core.audio_spec();
    let desired = AudioSpec {
        freq: Some(source.sample_rate_hz as i32),
        channels: Some(source.channels as i32),
        format: Some(AudioFormat::s16_sys()),
    };
    let device = audio
        .open_playback_device(&desired)
        .map_err(|err| io::Error::other(err.to_string()))?;
    let stream = device
        .open_device_stream(Some(&desired))
        .map_err(|err| io::Error::other(err.to_string()))?;
    // The stream was opened for the core's native PCM. SDL alone converts
    // it to the device format. Feeding device-rate PCM here resamples twice.
    core.configure_audio_output(source.sample_rate_hz);
    // N64 delivers audio in DMA bursts, not one fixed block per video frame.
    // Start paused so the first callback cannot consume an empty stream.
    stream
        .pause()
        .map_err(|err| io::Error::other(err.to_string()))?;
    println!(
        "Audio source: {} Hz, {} ch",
        source.sample_rate_hz, source.channels
    );

    Ok(AudioOutput {
        stream,
        source,
        playing: false,
        underruns: 0,
        source_gaps: 0,
        overflows: 0,
        refill_ms: 50,
        debug: std::env::var_os("REVIVE_AUDIO_DEBUG").is_some(),
    })
}

pub(crate) fn feed_audio(
    output: &mut AudioOutput,
    core: &mut CoreInstance,
    scratch: &mut Vec<i16>,
) {
    core.drain_audio_i16(scratch);
    output.feed(scratch);
    scratch.clear();
}

impl AudioOutput {
    fn feed(&mut self, samples: &[i16]) {
        let queued = self.stream.queued_bytes().unwrap_or(0) as usize;
        if self.playing && queued == 0 {
            if samples.is_empty() {
                // Games can stop the AI DMA entirely during scene transitions.
                self.source_gaps += 1;
            } else {
                self.underruns += 1;
                self.refill_ms = (self.refill_ms + 25).min(100);
                if self.debug {
                    eprintln!(
                        "Audio buffer empty #{}; refilling {} ms",
                        self.underruns, self.refill_ms
                    );
                }
            }
            // Preserve the stream's resampler history across an empty queue.
            let _ = self.stream.pause();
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
            self.clear();
        }
        if !samples.is_empty() {
            if let Err(err) = self.stream.put_data_i16(samples) {
                eprintln!("Audio queue failed: {err}");
                return;
            }
        }
        // Start with 50 ms for DMA bursts; increase to at most 100 ms after
        // scheduling stalls. Refill after pause/underrun instead of repeatedly
        // playing tiny fragments.
        if !self.playing
            && self.stream.queued_bytes().unwrap_or(0) as usize
                >= queued_bytes_for_ms(self.source, self.refill_ms)
        {
            match self.stream.resume() {
                Ok(()) => self.playing = true,
                Err(err) => eprintln!("Audio resume failed: {err}"),
            }
        }
    }
}

fn sdl_error(message: sdl3::Error) -> io::Error {
    io::Error::other(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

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
        let mut output = open_audio_output(&sdl, &mut core).unwrap();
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
        output.feed(&vec![0; short_block]);
        assert!(!output.playing);
        assert!(output.stream.device_paused().unwrap());
        output.clear();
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
        let start = Instant::now();
        for frame in 0..frames {
            let tick = Instant::now();
            core.step_frame().unwrap();
            max_core_ms = max_core_ms.max(tick.elapsed().as_secs_f64() * 1000.0);
            let queued = output.stream.queued_bytes().unwrap();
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
            output.feed(&scratch);
            scratch.clear();
            clock.wait();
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
