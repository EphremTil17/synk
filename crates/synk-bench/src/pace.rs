//! Absolute-deadline pacing for the sender thread.

use std::thread;
use std::time::{Duration, Instant};

/// When each packet was sent and how late it was, both indexed by send order.
pub(crate) struct SendLog {
    /// Send instant in nanoseconds after the epoch handed to `pace`.
    pub sent_ns: Vec<u64>,
    /// `send instant - deadline` in nanoseconds: how far the thread missed its slot.
    pub pacing_ns: Vec<u64>,
}

/// Call `send(i)` for `i` in `0..count`, the i-th call at `start + i * interval`.
///
/// Deadlines are absolute, so a late wake-up does not push later packets back: the next ones go out
/// as soon as possible until the schedule is caught up. The thread sleeps until each deadline and
/// never spins; the cost is the OS timer resolution, which shows up in `pacing_ns`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a run is at most the 6 million packets MAX_RATE_HZ allows, which fits u32"
)]
pub(crate) fn pace<E>(
    epoch: Instant,
    start: Instant,
    interval: Duration,
    count: usize,
    mut send: impl FnMut(usize) -> Result<(), E>,
) -> Result<SendLog, E> {
    let mut log = SendLog {
        sent_ns: Vec::with_capacity(count),
        pacing_ns: Vec::with_capacity(count),
    };
    for i in 0..count {
        let deadline = start + interval * i as u32;
        let now = Instant::now();
        if deadline > now {
            thread::sleep(deadline - now);
        }
        let at = Instant::now();
        log.sent_ns.push(nanos(at.saturating_duration_since(epoch)));
        log.pacing_ns
            .push(nanos(at.saturating_duration_since(deadline)));
        send(i)?;
    }
    Ok(log)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a benchmark run lasts far less than the 584 years a u64 of nanoseconds holds"
)]
pub(crate) const fn nanos(d: Duration) -> u64 {
    d.as_nanos() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::percentile;

    #[test]
    fn paces_200_hz_for_one_second_without_drift() {
        let start = Instant::now();
        let mut sends = 0;
        let log = pace(start, start, Duration::from_millis(5), 200, |_| {
            sends += 1;
            Ok::<(), ()>(())
        })
        .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(sends, 200);
        assert_eq!(log.sent_ns.len(), 200);
        assert!(
            (Duration::from_millis(990)..Duration::from_millis(1030)).contains(&elapsed),
            "200 sends at 200 Hz took {elapsed:?}"
        );
        let mut pacing = log.pacing_ns;
        pacing.sort_unstable();
        let p99 = percentile(&pacing, 990);
        assert!(p99 < 2_000_000, "pacing p99 error {p99} ns");
    }

    #[test]
    fn a_send_error_stops_the_loop() {
        let start = Instant::now();
        let mut sends = 0;
        let result = pace(start, start, Duration::from_millis(1), 10, |i| {
            sends += 1;
            if i == 3 {
                Err("boom")
            } else {
                Ok(())
            }
        });
        assert_eq!(result.err(), Some("boom"));
        assert_eq!(sends, 4);
    }
}
