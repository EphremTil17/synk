//! The host's input thread body, driven by the bench: the same per-packet work as the daemon's
//! `daemon/input.rs` (blocking receive with a 250 ms timeout, drain the socket queue, open every
//! datagram, `HostInputProcessor::apply`, one `flush` per burst).

use std::io::{self, ErrorKind};
use std::time::{Duration, Instant};

use synk_core::crypto::{UdpOpener, UdpReject};
use synk_core::host_input::{HostInputProcessor, InputSink};
use synk_core::transport::UdpInputReceiver;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;

const RECV_TIMEOUT: Duration = Duration::from_millis(250);
const ERROR_PAUSE: Duration = Duration::from_millis(10);

/// A replayed sequence number this long after the last accepted datagram is a new sender starting
/// again from 1 under the same key, not a replay: the receiver starts a new run.
pub(crate) const NEW_RUN_GAP: Duration = Duration::from_secs(1);

/// Datagrams taken from the socket queue after the one that woke the thread, per burst.
const MAX_BURST: usize = 64;

/// What `--no-inject` and the remote listener use instead of `SendInput`: accepts every input.
pub(crate) struct CountingSink;

impl InputSink for CountingSink {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a batch holds a handful of events"
    )]
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        inputs.len() as u32
    }
}

/// The datagrams one `poll` accepted: sequence number and arrival instant, and when the burst's
/// events had been handed to the sink.
pub(crate) struct Burst {
    packets: [(u64, Instant); MAX_BURST + 1],
    len: usize,
    pub done: Instant,
    /// How many times a sender restarted its sequence numbers after the receiver had been idle (a new
    /// `--target` run; each starts a new replay window), as of this burst. It differs from the
    /// previous burst's when this one started a new run.
    pub run: u64,
}

impl Burst {
    pub(crate) fn packets(&self) -> &[(u64, Instant)] {
        &self.packets[..self.len]
    }
}

/// Run the calling thread at `THREAD_PRIORITY_HIGHEST`, like the daemon's input thread, so the bench
/// measures the production scheduling class.
pub(crate) fn raise_thread_priority() {
    // SAFETY: plain call on the current thread's pseudo handle.
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } == 0 {
        eprintln!("synk-bench: could not raise the receiver thread priority");
    }
}

pub(crate) struct Receiver {
    socket: UdpInputReceiver,
    key: [u8; 32],
    opener: UdpOpener,
    last_accepted: Option<Instant>,
    runs: u64,
    processor: HostInputProcessor,
    buf: [u8; 64],
    burst: Burst,
    rejected: u64,
}

impl Receiver {
    pub(crate) fn new(
        socket: UdpInputReceiver,
        key: &[u8; 32],
        sink: Box<dyn InputSink>,
    ) -> io::Result<Self> {
        socket.set_read_timeout(Some(RECV_TIMEOUT))?;
        let now = Instant::now();
        Ok(Self {
            socket,
            key: *key,
            opener: UdpOpener::new(key),
            last_accepted: None,
            runs: 0,
            processor: HostInputProcessor::new(sink),
            buf: [0; 64],
            burst: Burst {
                packets: [(0, now); MAX_BURST + 1],
                len: 0,
                done: now,
                run: 0,
            },
            rejected: 0,
        })
    }

    /// Datagrams dropped for a wrong length (too short, or too long for the receive buffer), a
    /// replayed or old sequence number, a bad tag, or a receive error that consumed them.
    pub(crate) const fn rejected(&self) -> u64 {
        self.rejected
    }

    /// Batches the OS refused (always 0 with the counting sink).
    pub(crate) const fn inject_failures(&self) -> u64 {
        self.processor.failures()
    }

    /// Wait up to 250 ms for a datagram, then handle it and everything queued behind it as one
    /// burst. The burst is empty when the wait timed out or nothing authentic arrived. A datagram
    /// longer than the buffer (`InvalidData`) counts as one rejected datagram and the poll loop
    /// carries on at once; like the daemon's input thread, any other failed wait pauses 10 ms so a
    /// recurring socket error cannot spin.
    pub(crate) fn poll(&mut self) -> &Burst {
        self.burst.len = 0;
        self.burst.run = self.runs;
        match self.socket.recv_raw(&mut self.buf) {
            Ok((len, _)) => {
                self.accept(len);
                for _ in 0..MAX_BURST {
                    match self.socket.try_recv_raw(&mut self.buf) {
                        Ok((len, _)) => self.accept(len),
                        Err(err) if is_empty_queue(&err) => break,
                        Err(_) => self.rejected += 1,
                    }
                }
                self.processor.flush();
                self.burst.done = Instant::now();
                self.burst.run = self.runs;
            }
            Err(err) if is_empty_queue(&err) => {}
            Err(err) if err.kind() == ErrorKind::InvalidData => self.rejected += 1,
            Err(_) => {
                self.rejected += 1;
                std::thread::sleep(ERROR_PAUSE);
            }
        }
        &self.burst
    }

    fn accept(&mut self, len: usize) {
        let arrived = Instant::now();
        let mut opened = self.opener.open(&self.buf[..len]);
        if matches!(opened, Err(UdpReject::Replay))
            && self
                .last_accepted
                .is_some_and(|last| arrived.saturating_duration_since(last) >= NEW_RUN_GAP)
        {
            self.opener = UdpOpener::new(&self.key);
            self.runs += 1;
            opened = self.opener.open(&self.buf[..len]);
        }
        match opened {
            Ok((seq, pkt)) => {
                self.last_accepted = Some(arrived);
                self.processor.apply(seq, &pkt, 1.0, true);
                self.burst.packets[self.burst.len] = (seq, arrived);
                self.burst.len += 1;
            }
            Err(_) => self.rejected += 1,
        }
    }
}

fn is_empty_queue(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use synk_core::protocol::InputState;
    use synk_core::transport::UdpInputSender;

    use super::*;

    const KEY: [u8; 32] = [9; 32];

    fn receiver() -> (Receiver, std::net::SocketAddr) {
        let socket = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        (
            Receiver::new(socket, &KEY, Box::new(CountingSink)).unwrap(),
            addr,
        )
    }

    /// Poll until `want` datagrams were accepted; every poll must succeed.
    fn poll_until(rx: &mut Receiver, want: usize) -> Vec<u64> {
        let mut seqs = Vec::new();
        for _ in 0..10 {
            let burst = rx.poll();
            seqs.extend(burst.packets().iter().map(|p| p.0));
            if seqs.len() >= want {
                break;
            }
        }
        seqs
    }

    #[test]
    fn wrong_key_and_wrong_length_are_rejected_and_do_not_disturb_valid_packets() {
        let (mut rx, addr) = receiver();
        let good = UdpInputSender::connect(addr, &KEY).unwrap();
        let wrong_key = UdpInputSender::connect(addr, &[1; 32]).unwrap();
        let raw = UdpSocket::bind("127.0.0.1:0").unwrap();
        let pkt = InputState {
            dx: 8,
            ..Default::default()
        };

        raw.send_to(&[0u8; 100], addr).unwrap();
        good.send(&pkt).unwrap();
        wrong_key.send(&pkt).unwrap();
        raw.send_to(&[0u8; 10], addr).unwrap();
        raw.send_to(&[0u8; 39], addr).unwrap();
        good.send(&pkt).unwrap();
        raw.send_to(&[0u8; 100], addr).unwrap();
        good.send(&pkt).unwrap();

        assert_eq!(poll_until(&mut rx, 3), vec![1, 2, 3]);
        assert_eq!(rx.rejected(), 5);
        assert_eq!(rx.inject_failures(), 0);
    }

    #[test]
    fn an_oversized_datagram_is_counted_and_never_pauses_the_receiver() {
        let (mut rx, addr) = receiver();
        let good = UdpInputSender::connect(addr, &KEY).unwrap();
        let raw = UdpSocket::bind("127.0.0.1:0").unwrap();
        let pkt = InputState::default();

        // A pause on every oversized datagram would make every round take at least ERROR_PAUSE;
        // the fastest of a few rounds is immune to a scheduling hiccup.
        let mut fastest = Duration::MAX;
        for _ in 0..5 {
            raw.send_to(&[0u8; 100], addr).unwrap();
            good.send(&pkt).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            let started = Instant::now();
            while rx.poll().packets().is_empty() {}
            fastest = fastest.min(started.elapsed());
        }
        assert_eq!(rx.rejected(), 5);
        assert!(
            fastest < ERROR_PAUSE.checked_sub(Duration::from_millis(2)).unwrap(),
            "every round took {fastest:?}"
        );
    }

    #[test]
    fn a_sender_that_restarts_after_a_pause_starts_a_new_run() {
        let (mut rx, addr) = receiver();
        let pkt = InputState::default();
        let first = UdpInputSender::connect(addr, &KEY).unwrap();
        for _ in 0..30 {
            first.send(&pkt).unwrap();
        }
        assert_eq!(poll_until(&mut rx, 30).len(), 30);
        assert_eq!(rx.runs, 0);

        // Sequence numbers 1..=20 are replays of the first run while it is still fresh.
        let second = UdpInputSender::connect(addr, &KEY).unwrap();
        second.send(&pkt).unwrap();
        assert_eq!(rx.poll().packets(), []);
        assert_eq!((rx.rejected(), rx.runs), (1, 0));

        std::thread::sleep(NEW_RUN_GAP + Duration::from_millis(100));
        let third = UdpInputSender::connect(addr, &KEY).unwrap();
        for _ in 0..20 {
            third.send(&pkt).unwrap();
        }
        assert_eq!(poll_until(&mut rx, 20), (1..=20).collect::<Vec<u64>>());
        assert_eq!((rx.rejected(), rx.runs), (1, 1));
    }
}
