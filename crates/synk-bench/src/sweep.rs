//! One sweep step: a paced `UdpInputSender` thread feeding a `Receiver` thread over loopback.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use synk_core::crypto::random_bytes;
use synk_core::host_input::InputSink;
use synk_core::protocol::InputState;
use synk_core::transport::{UdpInputReceiver, UdpInputSender};

use crate::pace::{nanos, pace, SendLog};
use crate::receiver::{raise_thread_priority, Receiver};
use crate::stats::{p999, pacing_limited, percentile, SeqTracker};

/// Marks a packet that never arrived in the receive log.
const MISSING: u64 = u64::MAX;

/// Motion units per packet: 8 units = 1 dp = 2.5 host pixels at sensitivity 1.0, so each packet
/// moves the cursor a whole 2 px and the +8/-8 pair nets to zero.
const STEP_DX: i16 = 8;

pub(crate) struct Step {
    pub hz: u32,
    pub sent: u64,
    pub received: u64,
    pub lost: u64,
    pub reordered: u64,
    /// Latency from the send instant to the end of the burst's inject call, in nanoseconds.
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: Option<u64>,
    pub max_ns: u64,
    pub pacing_p99_ns: u64,
    pub pacing_limited: bool,
    pub inject_failures: u64,
}

struct RecvLog {
    /// Instant the burst finished injecting, nanoseconds after the epoch, by send order.
    done_ns: Vec<u64>,
    tracker: SeqTracker,
    inject_failures: u64,
}

pub(crate) fn interval_of(hz: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(hz))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the product is non-negative and bounded by MAX_RATE_HZ times the run length"
)]
fn packets_in(hz: u32, d: Duration) -> usize {
    (d.as_secs_f64() * f64::from(hz)).round() as usize
}

/// The i-th packet of a run: alternating motion, so the cursor ends where it started.
pub(crate) fn pointer_packet(i: usize) -> InputState {
    InputState {
        dx: if i.is_multiple_of(2) {
            STEP_DX
        } else {
            -STEP_DX
        },
        ..Default::default()
    }
}

/// Send `warmup + measure` seconds of packets at `hz`, discard the warm-up packets, and summarise
/// the rest. Events go to `sink`: the real `SendInput` one, or a counting sink.
pub(crate) fn run_step(
    hz: u32,
    warmup: Duration,
    measure: Duration,
    sink: Box<dyn InputSink>,
) -> Result<Step, String> {
    let key = random_bytes::<32>();
    let socket =
        UdpInputReceiver::bind(SocketAddr::from(([127, 0, 0, 1], 0))).map_err(|e| e.to_string())?;
    let target = socket.local_addr().map_err(|e| e.to_string())?;
    let sender = UdpInputSender::connect(target, &key).map_err(|e| e.to_string())?;
    let mut receiver = Receiver::new(socket, &key, sink).map_err(|e| e.to_string())?;

    let warm = packets_in(hz, warmup);
    let total = warm + packets_in(hz, measure);
    let epoch = Instant::now();
    let sender_done = Arc::new(AtomicBool::new(false));

    let recv_thread = {
        let sender_done = Arc::clone(&sender_done);
        thread::Builder::new()
            .name("bench-recv".into())
            .spawn(move || {
                raise_thread_priority();
                collect(&mut receiver, epoch, total, warm, &sender_done)
            })
            .map_err(|e| e.to_string())?
    };
    let send_thread = thread::Builder::new()
        .name("bench-send".into())
        .spawn(move || {
            let start = Instant::now() + Duration::from_millis(20);
            let log = pace(epoch, start, interval_of(hz), total, |i| {
                sender
                    .send(&pointer_packet(i))
                    .map(|seq| debug_assert_eq!(seq, i as u64 + 1, "fresh sender numbers from 1"))
                    .map_err(|e| e.to_string())
            });
            sender_done.store(true, Ordering::Release);
            log
        })
        .map_err(|e| e.to_string())?;

    let sent = send_thread.join().map_err(|_| "sender thread panicked")?;
    let recv = recv_thread.join().map_err(|_| "receiver thread panicked")?;
    let sent = sent?;
    Ok(summarize(hz, warm, &sent, &recv))
}

/// Receive until every packet has arrived, or the sender is done and the socket has gone quiet.
#[expect(
    clippy::cast_possible_truncation,
    reason = "sequence numbers are at most the 6 million packets of a run"
)]
fn collect(
    receiver: &mut Receiver,
    epoch: Instant,
    total: usize,
    warm: usize,
    sender_done: &AtomicBool,
) -> RecvLog {
    let mut log = RecvLog {
        done_ns: vec![MISSING; total],
        tracker: SeqTracker::default(),
        inject_failures: 0,
    };
    let mut arrived = 0;
    while arrived < total {
        let burst = receiver.poll();
        if burst.packets().is_empty() && sender_done.load(Ordering::Acquire) {
            break;
        }
        let done = nanos(burst.done.saturating_duration_since(epoch));
        for &(seq, _) in burst.packets() {
            let index = seq as usize - 1;
            if let Some(slot) = log.done_ns.get_mut(index) {
                *slot = done;
                arrived += 1;
            }
            if index >= warm {
                log.tracker.record(seq);
            }
        }
    }
    log.inject_failures = receiver.inject_failures();
    log
}

fn summarize(hz: u32, warm: usize, sent: &SendLog, recv: &RecvLog) -> Step {
    let mut latency: Vec<u64> = sent.sent_ns[warm..]
        .iter()
        .zip(&recv.done_ns[warm..])
        .filter(|&(_, &done)| done != MISSING)
        .map(|(&sent, &done)| done.saturating_sub(sent))
        .collect();
    latency.sort_unstable();
    let mut pacing = sent.pacing_ns[warm..].to_vec();
    pacing.sort_unstable();

    let measured = pacing.len() as u64;
    let received = latency.len() as u64;
    let pacing_p99_ns = percentile(&pacing, 990);
    Step {
        hz,
        sent: measured,
        received,
        lost: measured - received,
        reordered: recv.tracker.reordered,
        p50_ns: percentile(&latency, 500),
        p99_ns: percentile(&latency, 990),
        p999_ns: p999(&latency),
        max_ns: latency.last().copied().unwrap_or(0),
        pacing_p99_ns,
        pacing_limited: pacing_limited(pacing_p99_ns, nanos(interval_of(hz))),
        inject_failures: recv.inject_failures,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::CountingSink;

    #[test]
    fn a_loopback_step_delivers_every_measured_packet() {
        let step = run_step(
            100,
            Duration::from_millis(200),
            Duration::from_millis(500),
            Box::new(CountingSink),
        )
        .unwrap();
        assert_eq!(step.sent, 50);
        assert_eq!(step.received, 50);
        assert_eq!((step.lost, step.reordered, step.inject_failures), (0, 0, 0));
        assert!(step.p50_ns > 0 && step.p50_ns <= step.p99_ns && step.p99_ns <= step.max_ns);
        assert_eq!(step.p999_ns, None);
    }
}
