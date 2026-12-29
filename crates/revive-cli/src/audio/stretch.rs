//! Keep PS2 stereo output moving during slow fields. Repeat short sections
//! at their original sample rate, crossfading at the best waveform match.
use std::time::Instant;

const RATE: usize = 48_000;
const FADE: usize = 128;
const MIN_LAG: usize = 160;

#[derive(Default)]
pub(super) struct Stretch {
    last: Option<Instant>,
    debt: isize,
    slow_fields: u8,
    expanded: Vec<i16>,
}

impl Stretch {
    pub(super) fn reset(&mut self) {
        self.last = None;
        self.slow_fields = 0;
        self.debt = 0;
    }

    pub(super) fn block<'a>(
        &'a mut self,
        samples: &'a [i16],
        queued: usize,
        now: Instant,
    ) -> &'a [i16] {
        let frames = samples.len() / 2;
        let Some(last) = self.last.replace(now) else {
            return samples;
        };
        // Queue counts stereo frames. Let a healthy queue absorb scheduling
        // jitter. Never try to make up a whole pause or a long host stall.
        let demand = (now.duration_since(last).as_secs_f64() * RATE as f64).round() as isize;
        // A field with a full redraw may take several times as long as
        // the intervening idle fields. Build a reserve only if this repeats.
        self.slow_fields = if demand > (2 * frames) as isize {
            self.slow_fields.saturating_add(3).min(16)
        } else {
            self.slow_fields.saturating_sub(1)
        };
        let slow = self.slow_fields >= 8;
        let ceiling = if slow { RATE * 17 / 100 } else { RATE / 10 };
        if frames < 2 * MIN_LAG + FADE || queued > ceiling + RATE / 25 {
            self.debt = 0;
            return samples;
        }
        let reserve = if slow && queued < RATE * 14 / 100 {
            (frames / 3) as isize
        } else {
            0
        };
        self.debt = (self.debt + demand + reserve - frames as isize)
            .clamp(-(frames as isize), 4 * frames as isize);
        if self.debt < MIN_LAG as isize || queued > ceiling {
            return samples;
        }
        self.expanded.clear();
        let join = frames - FADE;
        self.expanded.extend_from_slice(&samples[..join * 2]);
        let previous = &samples[join * 2..];
        let limit = (join - MIN_LAG).min(560);
        while self.debt >= MIN_LAG as isize {
            let needed = self.debt as usize;
            let target = needed.div_ceil(needed.div_ceil(limit));
            let lag = best_lag(samples, join, target, limit);
            let start = join - lag;
            for (i, (&a, &b)) in previous.iter().zip(&samples[start * 2..]).enumerate() {
                let t = (i / 2) as i32;
                let value = i32::from(a) + (i32::from(b) - i32::from(a)) * t / FADE as i32;
                self.expanded.push(value as i16);
            }
            self.expanded
                .extend_from_slice(&samples[(start + FADE) * 2..join * 2]);
            self.debt -= lag as isize;
        }
        self.expanded.extend_from_slice(previous);
        &self.expanded
    }
}

fn best_lag(samples: &[i16], join: usize, target: usize, limit: usize) -> usize {
    // Match both channels with one offset to preserve stereo phase.
    (target.saturating_sub(96).max(MIN_LAG)..=(target + 96).min(limit))
        .min_by_key(|&lag| {
            let left = &samples[(join - lag) * 2..];
            let right = &samples[join * 2..];
            let mut error = 0u64;
            for i in (0..FADE * 2).step_by(8) {
                for ch in 0..2 {
                    let d = i64::from(left[i + ch]) - i64::from(right[i + ch]);
                    error += (d * d) as u64;
                }
            }
            (error, lag.abs_diff(target))
        })
        .unwrap_or(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn normal_rate_and_reset_leave_samples_untouched() {
        let mut s = Stretch::default();
        let mut now = Instant::now();
        let input = vec![42; 1600];
        for _ in 0..12 {
            assert_eq!(s.block(&input, 0, now), input);
            now += Duration::from_secs_f64(1. / 60.);
        }
        s.reset();
        now += Duration::from_secs(3);
        assert_eq!(s.block(&input, 0, now), input);
        now += Duration::from_secs(3);
        assert_eq!(s.block(&input, 7000, now), input);
    }
    #[test]
    fn slow_fields_keep_stereo_period_and_bounded_length() {
        let mut s = Stretch::default();
        let now = Instant::now();
        let input: Vec<i16> = (0..800)
            .flat_map(|i| {
                let x = (i % 80) * 100;
                [x, -x]
            })
            .collect();
        s.block(&input, 0, now);
        let out = s.block(&input, 0, now + Duration::from_secs_f64(2. / 60.));
        assert_eq!(out, input.repeat(2));
        assert!(s.block(&input, 0, now + Duration::from_secs(5)).len() <= input.len() * 5 + 192);
    }
}
