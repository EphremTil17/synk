//! Transfer speed for the UIs: one exponentially weighted rate with about a one-second horizon,
//! so both apps show the same MB/s and time left for the same transfer.

use std::time::{Duration, Instant};

/// How far back the rate looks (its time constant).
const HORIZON_SECS: f64 = 1.0;
/// Samples closer together than this are folded into the next one.
const MIN_STEP: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Default)]
pub struct RateMeter {
    bytes_per_sec: f64,
    last: Option<(Instant, u64)>,
    primed: bool,
}

impl RateMeter {
    pub const fn new() -> Self {
        Self {
            bytes_per_sec: 0.0,
            last: None,
            primed: false,
        }
    }

    /// Record that `done` bytes (a running total) were reached at `now`. A total that went
    /// backwards (a restart from 0) starts a new measurement.
    #[expect(
        clippy::cast_precision_loss,
        reason = "byte counts far below 2^52 per step; the rate is an estimate"
    )]
    pub fn update(&mut self, done: u64, now: Instant) {
        let Some((at, bytes)) = self.last else {
            self.last = Some((now, done));
            return;
        };
        if done < bytes {
            *self = Self::new();
            self.last = Some((now, done));
            return;
        }
        let dt = now.saturating_duration_since(at);
        if dt < MIN_STEP {
            return;
        }
        let instant = (done - bytes) as f64 / dt.as_secs_f64();
        if self.primed {
            let alpha = 1.0 - (-dt.as_secs_f64() / HORIZON_SECS).exp();
            self.bytes_per_sec = alpha.mul_add(instant - self.bytes_per_sec, self.bytes_per_sec);
        } else {
            self.bytes_per_sec = instant;
            self.primed = true;
        }
        self.last = Some((now, done));
    }

    /// The current rate; 0 until a first interval was measured.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a non-negative rate, rounded to whole bytes"
    )]
    pub const fn bytes_per_sec(&self) -> u64 {
        self.bytes_per_sec.round() as u64
    }

    /// Seconds until `remaining` more bytes are done at the current rate; `None` while unknown.
    pub fn eta_secs(&self, remaining: u64) -> Option<u64> {
        let rate = self.bytes_per_sec();
        (rate > 0).then(|| remaining.div_ceil(rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steady_rate_is_measured_and_a_change_is_followed_within_about_a_second() {
        let start = Instant::now();
        let mut meter = RateMeter::new();
        assert_eq!(meter.bytes_per_sec(), 0);
        assert_eq!(meter.eta_secs(100), None);
        let mut done = 0;
        for step in 1..=20u32 {
            done += 1_000_000;
            meter.update(done, start + Duration::from_millis(u64::from(step) * 100));
        }
        assert_eq!(meter.bytes_per_sec(), 10_000_000);
        assert_eq!(meter.eta_secs(25_000_000), Some(3));

        // The link halves: after one horizon the meter is most of the way there.
        for step in 21..=30u32 {
            done += 500_000;
            meter.update(done, start + Duration::from_millis(u64::from(step) * 100));
        }
        let rate = meter.bytes_per_sec();
        assert!((5_000_000..7_000_000).contains(&rate), "{rate}");

        // Samples a few microseconds apart do not make it jump.
        meter.update(done + 10_000_000, start + Duration::from_millis(3001));
        assert_eq!(meter.bytes_per_sec(), rate);

        meter.update(0, start + Duration::from_secs(4));
        assert_eq!(meter.bytes_per_sec(), 0, "a restart starts over");
    }
}
