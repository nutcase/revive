use std::time::{Duration, Instant};

pub(crate) struct FrameClock {
    last_frame: Instant,
    frame_duration: Duration,
}

impl FrameClock {
    pub(crate) fn with_rate(hz: f64) -> Self {
        Self {
            last_frame: Instant::now(),
            frame_duration: Duration::from_secs_f64(1.0 / hz),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.last_frame = Instant::now();
    }

    pub(crate) fn wait(&mut self) {
        self.wait_until_next(false);
    }

    pub(crate) fn wait_ps2_field(&mut self) {
        self.wait_until_next(true);
    }

    fn wait_until_next(&mut self, ps2_field: bool) {
        let delay = self.schedule(Instant::now(), ps2_field);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }

    fn schedule(&mut self, now: Instant, ps2_field: bool) -> Duration {
        let target = self.last_frame + self.frame_duration;
        let late = now.saturating_duration_since(target);
        self.last_frame = if late < self.frame_duration {
            // Preserve cadence across small overruns to avoid starving audio.
            target
        } else if ps2_field && late < self.frame_duration * 6 {
            // A redraw often takes almost two fields. Preserve small
            // overruns across the following pair, but cap catch-up at
            // two fields so a stall cannot trigger a long burst.
            target.max(now - self.frame_duration * 2)
        } else {
            // Discard elapsed time across long stalls (e.g. debugger stops).
            now
        };
        target.saturating_duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps2_alternating_fields_recover_short_redraw_overruns() {
        let mut clock = FrameClock::with_rate(60_000.0 / 1_001.0);
        let period = clock.frame_duration;
        let start = clock.last_frame;
        // One slow redraw, one cheap field, then a normal redraw.
        for elapsed in [
            period * 2 + period / 4,
            period * 2 + period / 2,
            period * 3 + period / 2,
        ] {
            assert_eq!(clock.schedule(start + elapsed, true), Duration::ZERO);
        }
        let now = start + period * 4 - period / 4;
        assert_eq!(clock.schedule(now, true), period / 4);
        assert_eq!(clock.last_frame, start + period * 4);
    }

    #[test]
    fn ps2_catch_up_is_bounded_after_a_stall() {
        let mut clock = FrameClock::with_rate(60.0);
        let period = clock.frame_duration;
        let now = clock.last_frame + period * 5;
        assert_eq!(clock.schedule(now, true), Duration::ZERO);
        assert_eq!(clock.last_frame, now - period * 2);
        assert_eq!(clock.schedule(now, true), Duration::ZERO);
        assert_eq!(clock.schedule(now, true), Duration::ZERO);
        assert_eq!(clock.schedule(now, true), period);
    }

    #[test]
    fn ordinary_frames_and_long_ps2_stalls_rebase() {
        for (fields, ps2) in [(3, false), (60, true)] {
            let mut clock = FrameClock::with_rate(60.0);
            let period = clock.frame_duration;
            let now = clock.last_frame + period * fields;
            assert_eq!(clock.schedule(now, ps2), Duration::ZERO);
            assert_eq!(clock.schedule(now, ps2), period);
        }
    }

    #[test]
    fn brief_overrun_preserves_cadence() {
        let period = Duration::from_secs(1);
        let mut clock = FrameClock {
            last_frame: Instant::now() - period - Duration::from_millis(50),
            frame_duration: period,
        };
        let expected = clock.last_frame + period;
        clock.wait();
        assert_eq!(clock.last_frame, expected);
    }

    #[test]
    fn long_stall_does_not_accumulate_catch_up_frames() {
        let before = Instant::now();
        let mut clock = FrameClock {
            last_frame: before - Duration::from_secs(5),
            frame_duration: Duration::from_millis(16),
        };
        clock.wait();
        assert!(clock.last_frame >= before);
    }
}
