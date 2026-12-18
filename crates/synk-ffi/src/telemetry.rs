//! Lock-free pointer-path telemetry: packet counters and a fixed-bucket latency histogram.
//!
//! Everything here is plain atomics, so recording from the touch thread never allocates or blocks.

use std::sync::atomic::{AtomicU64, Ordering};

/// Values below this get one bucket each; above it, 8 buckets per power of two (about 12% wide).
const LINEAR: u64 = 16;
const SUB_BITS: u32 = 3;
const SUBS: u64 = 1 << SUB_BITS;
/// Covers 0..2^32 microseconds (over an hour); anything larger lands in the last bucket.
#[expect(clippy::cast_possible_truncation, reason = "the bucket count is 240")]
const BUCKETS: usize = (LINEAR + (32 - 4) * SUBS) as usize;

pub struct Histogram {
    buckets: [AtomicU64; BUCKETS],
}

impl Histogram {
    pub fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    pub fn record_us(&self, micros: u64) {
        self.buckets[bucket_of(micros)].fetch_add(1, Ordering::Relaxed);
    }

    /// The `pct`th percentile (1..=100) in microseconds, as the lower edge of its bucket; 0 when empty.
    pub fn percentile_us(&self, pct: u64) -> u64 {
        let counts: [u64; BUCKETS] =
            std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed));
        let total: u64 = counts.iter().sum();
        if total == 0 {
            return 0;
        }
        let rank = (total * pct).div_ceil(100).max(1);
        let mut seen = 0;
        for (index, count) in counts.iter().enumerate() {
            seen += count;
            if seen >= rank {
                return bucket_floor(index);
            }
        }
        bucket_floor(BUCKETS - 1)
    }

    pub fn reset(&self) {
        for bucket in &self.buckets {
            bucket.store(0, Ordering::Relaxed);
        }
    }
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "values below 16 fit any usize, and the index is capped at the bucket count; checked conversions would add a branch to every send"
)]
fn bucket_of(micros: u64) -> usize {
    if micros < LINEAR {
        return micros as usize;
    }
    let msb = micros.ilog2();
    let shift = msb - SUB_BITS;
    let index = LINEAR + u64::from(shift - 1) * SUBS + ((micros >> shift) & (SUBS - 1));
    (index as usize).min(BUCKETS - 1)
}

const fn bucket_floor(index: usize) -> u64 {
    let index = index as u64;
    if index < LINEAR {
        return index;
    }
    let rel = index - LINEAR;
    let shift = rel / SUBS + 1;
    (SUBS + rel % SUBS) << shift
}

/// Counters for the UDP pointer path plus touch-to-wire latency (sample time to `send` returning).
pub struct Telemetry {
    pub packets_sent: AtomicU64,
    pub send_errors: AtomicU64,
    pub touch_to_wire: Histogram,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct TelemetrySnapshot {
    pub touch_to_wire_p50_us: u64,
    pub touch_to_wire_p99_us: u64,
    pub packets_sent: u64,
    pub send_errors: u64,
    pub rtt_us: u64,
    /// Smallest of the session's last 8 round-trip times; 0 before the first.
    pub rtt_min_us: u64,
}

impl Telemetry {
    pub fn new() -> Self {
        Self {
            packets_sent: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            touch_to_wire: Histogram::new(),
        }
    }

    /// `rtt` is the session's (latest, smallest of the last 8) round-trip time.
    pub fn snapshot(&self, (rtt_us, rtt_min_us): (u64, u64)) -> TelemetrySnapshot {
        TelemetrySnapshot {
            touch_to_wire_p50_us: self.touch_to_wire.percentile_us(50),
            touch_to_wire_p99_us: self.touch_to_wire.percentile_us(99),
            packets_sent: self.packets_sent.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            rtt_us,
            rtt_min_us,
        }
    }

    pub fn reset(&self) {
        self.packets_sent.store(0, Ordering::Relaxed);
        self.send_errors.store(0, Ordering::Relaxed);
        self.touch_to_wire.reset();
    }
}

impl Default for Telemetry {
    fn default() -> Self {
        Self::new()
    }
}

/// Nanoseconds on `CLOCK_MONOTONIC`, the base of Android's `MotionEvent` times.
#[cfg(target_os = "android")]
pub fn monotonic_nanos() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out-pointer and CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    ts.tv_sec.cast_unsigned() * 1_000_000_000 + ts.tv_nsec.cast_unsigned()
}

/// Off Android there is no `MotionEvent`; a process-local monotonic clock keeps the same contract.
#[cfg(not(target_os = "android"))]
#[expect(
    clippy::cast_possible_truncation,
    reason = "u64 nanoseconds last 584 years"
)]
pub fn monotonic_nanos() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_edges_round_trip_and_are_monotonic() {
        let mut previous = 0;
        for index in 0..BUCKETS {
            let floor = bucket_floor(index);
            assert_eq!(bucket_of(floor), index, "floor of bucket {index}");
            assert!(index == 0 || floor > previous);
            previous = floor;
        }
        assert_eq!(bucket_of(u64::MAX), BUCKETS - 1);
    }

    #[test]
    fn every_value_is_within_one_bucket_width_of_its_floor() {
        for v in [
            0u64, 1, 15, 16, 17, 100, 999, 1000, 5000, 123_456, 70_000_000,
        ] {
            let floor = bucket_floor(bucket_of(v));
            assert!(floor <= v && (v - floor) * 8 <= v.max(8), "{v} -> {floor}");
        }
    }

    #[test]
    fn percentiles_of_known_inputs() {
        let h = Histogram::new();
        assert_eq!(h.percentile_us(50), 0);
        // 98 fast samples at 10 us, one at 2000 us, one at 40000 us.
        for _ in 0..98 {
            h.record_us(10);
        }
        h.record_us(2000);
        h.record_us(40_000);
        assert_eq!(h.percentile_us(50), 10);
        assert_eq!(h.percentile_us(98), 10);
        assert_eq!(h.percentile_us(99), bucket_floor(bucket_of(2000)));
        assert_eq!(h.percentile_us(100), bucket_floor(bucket_of(40_000)));
        h.reset();
        assert_eq!(h.percentile_us(99), 0);
    }

    #[test]
    fn p50_and_p99_over_a_uniform_ramp() {
        let h = Histogram::new();
        for v in 1..=1000u64 {
            h.record_us(v * 10);
        }
        let near = |got: u64, want: u64| got <= want && got * 100 >= want * 85;
        assert!(near(h.percentile_us(50), 5000), "{}", h.percentile_us(50));
        assert!(near(h.percentile_us(99), 9900), "{}", h.percentile_us(99));
    }

    #[test]
    fn monotonic_clock_never_goes_backwards() {
        let a = monotonic_nanos();
        let b = monotonic_nanos();
        assert!(b >= a);
    }
}
