//! Two-machine mode: a listener that reports loss and arrival jitter, and a paced sender.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use synk_core::crypto::random_bytes;
use synk_core::transport::{UdpInputReceiver, UdpInputSender};

use crate::pace::{nanos, pace};
use crate::receiver::{raise_thread_priority, Burst, CountingSink, Receiver};
use crate::report::us;
use crate::stats::{pacing_limited, percentile, SeqTracker};
use crate::sweep::{interval_of, pointer_packet};
use crate::{to_hex, KEY_LEN};

const REPORT_EVERY: Duration = Duration::from_secs(1);

/// Inter-arrival samples kept per report interval; later arrivals in the interval are not sampled.
const MAX_GAP_SAMPLES: usize = 65_536;

/// What the listener has seen of the current run: one run is one `--target` invocation, and a new
/// one starts when the receiver sees the sender's sequence numbers restart.
struct RunStats {
    run: u64,
    tracker: SeqTracker,
    gaps: Vec<u64>,
    last_arrival: Option<Instant>,
    received_before: u64,
    /// `Receiver::rejected` when this run started: the listener's count never restarts.
    rejected_before: u64,
}

impl RunStats {
    fn new(run: u64) -> Self {
        Self {
            run,
            tracker: SeqTracker::default(),
            gaps: Vec::with_capacity(MAX_GAP_SAMPLES),
            last_arrival: None,
            received_before: 0,
            rejected_before: 0,
        }
    }

    /// Poll `receiver` once and account for the burst; true when it started a new run.
    fn step(&mut self, receiver: &mut Receiver) -> bool {
        let new_run = self.record(receiver.poll());
        if new_run {
            self.rejected_before = receiver.rejected();
        }
        new_run
    }

    /// Account for `burst`; returns true when it started a new run, whose statistics start from zero.
    fn record(&mut self, burst: &Burst) -> bool {
        let new_run = burst.run != self.run;
        if new_run {
            *self = Self::new(burst.run);
        }
        for &(seq, arrived) in burst.packets() {
            self.tracker.record(seq);
            if let Some(prev) = self
                .last_arrival
                .filter(|_| self.gaps.len() < MAX_GAP_SAMPLES)
            {
                self.gaps
                    .push(nanos(arrived.saturating_duration_since(prev)));
            }
            self.last_arrival = Some(arrived);
        }
        new_run
    }
}

/// Bind `addr`, print a fresh key, and report once per second until killed. Nothing is injected.
/// Every `--target` run that uses the key is reported from zero.
pub(crate) fn listen(addr: SocketAddr) -> Result<(), String> {
    let key = random_bytes::<KEY_LEN>();
    let socket = UdpInputReceiver::bind(addr).map_err(|e| e.to_string())?;
    let local = socket.local_addr().map_err(|e| e.to_string())?;
    let mut receiver =
        Receiver::new(socket, &key, Box::new(CountingSink)).map_err(|e| e.to_string())?;
    println!("listening on {local}");
    println!("key {}", to_hex(&key));
    raise_thread_priority();

    let mut stats = RunStats::new(0);
    let started = Instant::now();
    let mut next_report = started + REPORT_EVERY;
    loop {
        if stats.step(&mut receiver) {
            println!("new run");
        }
        let now = Instant::now();
        if now >= next_report {
            stats.gaps.sort_unstable();
            println!(
                "t={:>3}s rx/s={:<5} received={:<8} lost={:<6} reordered={:<5} rejected={:<5} gap us p50={} p99={} max={}",
                started.elapsed().as_secs(),
                stats.tracker.received - stats.received_before,
                stats.tracker.received,
                stats.tracker.lost,
                stats.tracker.reordered,
                receiver.rejected() - stats.rejected_before,
                us(percentile(&stats.gaps, 500)),
                us(percentile(&stats.gaps, 990)),
                us(stats.gaps.last().copied().unwrap_or(0)),
            );
            stats.received_before = stats.tracker.received;
            stats.gaps.clear();
            next_report += REPORT_EVERY;
        }
    }
}

/// Send paced packets to `target` for `seconds` and report how well the pacing held.
pub(crate) fn send(
    target: SocketAddr,
    key: &[u8; KEY_LEN],
    hz: u32,
    seconds: u32,
) -> Result<(), String> {
    let sender = UdpInputSender::connect(target, key).map_err(|e| e.to_string())?;
    let interval = interval_of(hz);
    let count = hz as usize * seconds as usize;
    let epoch = Instant::now();
    let log = pace(epoch, epoch, interval, count, |i| {
        sender
            .send(&pointer_packet(i))
            .map(|_| ())
            .map_err(|e| e.to_string())
    })?;

    let mut pacing = log.pacing_ns;
    pacing.sort_unstable();
    let p99 = percentile(&pacing, 990);
    println!(
        "sent {count} packets to {target} at {hz} Hz over {seconds} s; pacing error us p50={} p99={} max={}{}",
        us(percentile(&pacing, 500)),
        us(p99),
        us(pacing.last().copied().unwrap_or(0)),
        if pacing_limited(p99, nanos(interval)) {
            " (pacing-limited)"
        } else {
            ""
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use crate::receiver::NEW_RUN_GAP;

    use super::*;

    /// Poll until `want` packets were accounted for, returning how many bursts started a new run.
    fn record_until(rx: &mut Receiver, stats: &mut RunStats, want: u64) -> usize {
        let mut new_runs = 0;
        for _ in 0..10 {
            new_runs += usize::from(stats.step(rx));
            if stats.tracker.received >= want {
                break;
            }
        }
        new_runs
    }

    #[test]
    fn one_listener_reports_a_second_target_run_from_zero() {
        let key = [4u8; KEY_LEN];
        let socket = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        let mut rx = Receiver::new(socket, &key, Box::new(CountingSink)).unwrap();
        let mut stats = RunStats::new(0);

        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(&[0; 9], addr)
            .unwrap();
        let first = UdpInputSender::connect(addr, &key).unwrap();
        for i in 0..40 {
            first.send(&pointer_packet(i)).unwrap();
        }
        assert_eq!(record_until(&mut rx, &mut stats, 40), 0);
        assert_eq!(stats.tracker.received, 40);

        std::thread::sleep(NEW_RUN_GAP + Duration::from_millis(100));
        let second = UdpInputSender::connect(addr, &key).unwrap();
        for i in 0..25 {
            second.send(&pointer_packet(i)).unwrap();
        }
        assert_eq!(record_until(&mut rx, &mut stats, 25), 1);
        assert_eq!(stats.tracker.received, 25);
        assert_eq!(stats.tracker.lost, 0);
        assert_eq!(rx.rejected(), 1, "the junk datagram of the first run");
        assert_eq!(rx.rejected() - stats.rejected_before, 0, "counted per run");
        assert_eq!(stats.run, 1);
    }
}
