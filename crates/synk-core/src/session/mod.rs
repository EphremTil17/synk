//! Everything that runs on an established control channel, shared by both platforms:
//! - `handshake`: Hello exchange, session-bound SAS pairing and UDP key derivation
//! - `Session`: full-duplex runner with an interactive priority lane, keepalive and dead-peer detection

mod handshake;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep, timeout, Instant, MissedTickBehavior};
use tracing::warn;

use crate::error::SynkError;
use crate::protocol::{ChunkData, ControlFrame};
use crate::transport::{FrameReader, FrameWriter};

pub use handshake::{
    handshake, HandshakeOutcome, LocalInfo, PairingPrompt, Role, CODE_TIMED_OUT, PRE_PROMPT_TIMEOUT,
};

#[cfg(test)]
mod tests;

const HI_QUEUE: usize = 1024;
const BULK_QUEUE: usize = 8;
const INCOMING_QUEUE: usize = 64;
const PING_INTERVAL: Duration = Duration::from_secs(2);
const DEAD_AFTER: Duration = Duration::from_millis(6500);
/// How long an orderly close may take to send `close_notify`, and to wait for the peer to close its side
/// in return, before the connection is dropped anyway.
const CLOSE_NOTIFY_BOUND: Duration = Duration::from_secs(1);
/// Round-trip samples `rtt_min_us` is the smallest of.
const RTT_WINDOW: usize = 8;

/// A frame for the bulk lane: transfer traffic that must never delay interactive frames.
#[derive(Debug)]
pub enum BulkItem {
    Frame(ControlFrame),
    Chunk {
        transfer_id: u64,
        offset: u64,
        data: ChunkData,
    },
}

/// Why a session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// Closed locally: `SessionClosed::close`, `SessionClosed::close_orderly` or the handles were dropped.
    Closed,
    /// The peer ended the session on purpose: TLS `close_notify`, then EOF between two frames.
    PeerEnded,
    /// No byte was received from the peer for 6.5 s.
    Timeout,
    /// A transport or protocol failure, including the peer's connection dropping abruptly.
    Error(SynkError),
}

/// Control over a running session, cheap to clone.
#[derive(Clone)]
pub struct SessionClosed {
    stop: Arc<watch::Sender<bool>>,
    orderly: Arc<AtomicBool>,
    final_frame: Arc<Mutex<Option<ControlFrame>>>,
    end: watch::Receiver<Option<Arc<SessionEnd>>>,
}

impl SessionClosed {
    /// Ask both session tasks to stop.
    pub fn close(&self) {
        self.stop.send_replace(true);
    }

    /// Like `close`, but the writer first sends TLS `close_notify` (bounded to about a second), so the
    /// peer's session ends with `SessionEnd::PeerEnded` instead of an error. Frames still queued are dropped.
    pub fn close_orderly(&self) {
        self.orderly.store(true, Ordering::Relaxed);
        self.stop.send_replace(true);
    }

    /// Like `close_orderly`, but writes `frame` first (e.g. `HostBusy` when another phone takes
    /// over) before sending TLS `close_notify`.
    pub fn close_orderly_with(&self, frame: ControlFrame) {
        *self
            .final_frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(frame);
        self.orderly.store(true, Ordering::Relaxed);
        self.stop.send_replace(true);
    }

    /// True once both tasks have stopped and the connection is dropped.
    pub fn is_closed(&self) -> bool {
        self.end.borrow().is_some()
    }

    /// Wait for the session to end and report why.
    pub async fn wait(&mut self) -> Arc<SessionEnd> {
        let end = self
            .end
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|end| end.clone());
        end.unwrap_or_else(|| Arc::new(SessionEnd::Closed))
    }
}

/// The application's side of a running session.
pub struct SessionHandles {
    /// Interactive frames (keys, clipboard text, transfer answers, results and stops); always written
    /// before bulk data. Bounded; use `try_send` from latency-sensitive callers.
    pub hi: mpsc::Sender<ControlFrame>,
    /// Transfer traffic; senders await capacity, which paces them to the network.
    pub bulk: mpsc::Sender<BulkItem>,
    /// Every received frame except `Ping`/`Pong`, which the session answers itself. Dropping this
    /// receiver ends the session.
    pub incoming: mpsc::Receiver<ControlFrame>,
    /// Latest round-trip time from keepalive pings, in microseconds; 0 until the first reply.
    pub rtt_us: Arc<AtomicU64>,
    /// Smallest of the last 8 round-trip times, in microseconds; 0 until the first reply.
    pub rtt_min_us: Arc<AtomicU64>,
    pub closed: SessionClosed,
}

pub struct Session;

impl Session {
    /// Spawn the reader and writer tasks for an authenticated, handshaken control stream.
    ///
    /// The writer polls `hi` first, then the keepalive tick, then `bulk`, and writes at most one
    /// bulk item between checks of `hi`. Each side pings every 2 s and ends the session when
    /// no byte has been received for 6.5 s.
    pub fn start<R, W>(reader: FrameReader<R>, writer: FrameWriter<W>) -> SessionHandles
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (hi_tx, hi_rx) = mpsc::channel(HI_QUEUE);
        let (bulk_tx, bulk_rx) = mpsc::channel(BULK_QUEUE);
        let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_QUEUE);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (end_tx, end_rx) = watch::channel(None);
        let stop_tx = Arc::new(stop_tx);
        let orderly = Arc::new(AtomicBool::new(false));
        let final_frame = Arc::new(Mutex::new(None));
        let rtt = Rtt::default();
        let epoch = Instant::now();

        let read_task = tokio::spawn(read_loop(
            reader,
            incoming_tx,
            hi_tx.clone(),
            rtt.clone(),
            epoch,
            stop_rx.clone(),
            Arc::clone(&orderly),
        ));
        let write_task = tokio::spawn(write_loop(
            writer,
            hi_rx,
            bulk_rx,
            epoch,
            stop_rx,
            Arc::clone(&orderly),
            Arc::clone(&final_frame),
        ));
        tokio::spawn(supervise(
            read_task,
            write_task,
            Arc::clone(&stop_tx),
            Arc::clone(&orderly),
            end_tx,
        ));

        SessionHandles {
            hi: hi_tx,
            bulk: bulk_tx,
            incoming: incoming_rx,
            rtt_us: rtt.last,
            rtt_min_us: rtt.min,
            closed: SessionClosed {
                stop: stop_tx,
                orderly,
                final_frame,
                end: end_rx,
            },
        }
    }
}

/// Where the read loop publishes round-trip times.
#[derive(Clone, Default)]
struct Rtt {
    last: Arc<AtomicU64>,
    min: Arc<AtomicU64>,
}

/// The last `RTT_WINDOW` round-trip samples.
#[derive(Default)]
struct RttWindow {
    samples: [u64; RTT_WINDOW],
    next: usize,
    filled: usize,
}

impl RttWindow {
    /// Add a sample and return the smallest of the samples kept.
    fn push(&mut self, rtt_us: u64) -> u64 {
        self.samples[self.next] = rtt_us;
        self.next = (self.next + 1) % RTT_WINDOW;
        self.filled = (self.filled + 1).min(RTT_WINDOW);
        self.samples[..self.filled]
            .iter()
            .copied()
            .min()
            .unwrap_or(0)
    }
}

/// Sends `HostNotice` frames on a session's interactive lane, one per change of what it says. The
/// phone starts from "input reaches Windows, helper off", so that state is never sent first.
pub struct HostNotifier {
    hi: mpsc::Sender<ControlFrame>,
    sent: Mutex<(u8, bool)>,
}

impl HostNotifier {
    pub const fn new(hi: mpsc::Sender<ControlFrame>) -> Self {
        Self {
            hi,
            sent: Mutex::new((0, false)),
        }
    }

    /// Tell the phone `input_block` and `helper_on` unless that is what it was last told. Never
    /// waits: when the lane is full nothing is sent and the next call tries again. True when a frame
    /// was queued.
    pub fn notify(&self, input_block: u8, helper_on: bool) -> bool {
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        if *sent == (input_block, helper_on) {
            return false;
        }
        let queued = self
            .hi
            .try_send(ControlFrame::HostNotice {
                input_block,
                helper_on,
            })
            .is_ok();
        if queued {
            *sent = (input_block, helper_on);
        }
        queued
    }
}

/// Resolves once the session has been told to stop. Returns a unit so no `watch::Ref` (which is not
/// `Send`) is held by the caller across an await.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopped| *stopped).await;
}

fn micros_since(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// The read side's part of a local stop. After an orderly close the connection must not be dropped
/// with the peer's bytes still unread: that makes the OS reset it, and the reset can overtake and
/// discard the `close_notify` we just sent. So keep reading until the peer, having seen `close_notify`,
/// closes its side (or the close bound passes), and only then let go.
async fn stop_reading<R: AsyncRead + Unpin>(
    reader: &mut FrameReader<R>,
    orderly: &AtomicBool,
) -> SessionEnd {
    if orderly.load(Ordering::Relaxed) {
        let _ = timeout(CLOSE_NOTIFY_BOUND, async {
            while reader.recv().await.is_ok() {}
        })
        .await;
    }
    SessionEnd::Closed
}

async fn read_loop<R: AsyncRead + Unpin>(
    mut reader: FrameReader<R>,
    incoming: mpsc::Sender<ControlFrame>,
    hi: mpsc::Sender<ControlFrame>,
    rtt: Rtt,
    epoch: Instant,
    mut stop: watch::Receiver<bool>,
    orderly: Arc<AtomicBool>,
) -> SessionEnd {
    let dead = sleep(DEAD_AFTER);
    tokio::pin!(dead);
    // A large frame (2 MiB of clipboard text on a slow link) holds the peer's pings behind it, so
    // bytes still arriving count as liveness, not only complete frames.
    let mut seen = reader.bytes_received();
    let mut window = RttWindow::default();
    loop {
        // `recv` is cancel-safe, so racing it against the other branches never loses bytes.
        let frame = tokio::select! {
            biased;
            received = reader.recv() => match received {
                Ok(frame) => frame,
                Err(SynkError::PeerClosed) if reader.ended_cleanly() => return SessionEnd::PeerEnded,
                Err(err) => return SessionEnd::Error(err),
            },
            () = &mut dead => {
                if reader.bytes_received() == seen {
                    return SessionEnd::Timeout;
                }
                seen = reader.bytes_received();
                dead.as_mut().reset(Instant::now() + DEAD_AFTER);
                continue;
            }
            () = stopped(&mut stop) => return stop_reading(&mut reader, &orderly).await,
            () = incoming.closed() => return SessionEnd::Closed,
        };
        seen = reader.bytes_received();
        dead.as_mut().reset(Instant::now() + DEAD_AFTER);

        match frame {
            ControlFrame::Ping { timestamp_us } => {
                // A full queue only means the writer is saturated with traffic the peer is seeing anyway.
                let _ = hi.try_send(ControlFrame::Pong { timestamp_us });
            }
            ControlFrame::Pong { timestamp_us } => {
                let sample = micros_since(epoch).saturating_sub(timestamp_us).max(1);
                rtt.last.store(sample, Ordering::Relaxed);
                rtt.min.store(window.push(sample), Ordering::Relaxed);
            }
            other => {
                tokio::select! {
                    sent = incoming.send(other) => if sent.is_err() { return SessionEnd::Closed },
                    () = stopped(&mut stop) => return stop_reading(&mut reader, &orderly).await,
                }
            }
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: FrameWriter<W>,
    mut hi: mpsc::Receiver<ControlFrame>,
    mut bulk: mpsc::Receiver<BulkItem>,
    epoch: Instant,
    mut stop: watch::Receiver<bool>,
    orderly: Arc<AtomicBool>,
    final_frame: Arc<Mutex<Option<ControlFrame>>>,
) -> SessionEnd {
    let mut keepalive = interval(PING_INTERVAL);
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let sent = tokio::select! {
            biased;
            () = stopped(&mut stop) => {
                if orderly.load(Ordering::Relaxed) {
                    let last = final_frame
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(frame) = last {
                        let _ = timeout(CLOSE_NOTIFY_BOUND, writer.send(&frame)).await;
                    }
                    let _ = timeout(CLOSE_NOTIFY_BOUND, writer.shutdown()).await;
                }
                return SessionEnd::Closed;
            }
            Some(frame) = hi.recv() => writer.send(&frame).await,
            _ = keepalive.tick() => {
                writer.send(&ControlFrame::Ping { timestamp_us: micros_since(epoch) }).await
            }
            Some(item) = bulk.recv() => match item {
                BulkItem::Frame(frame) => writer.send(&frame).await,
                BulkItem::Chunk { transfer_id, offset, data } => {
                    writer.send_chunk(transfer_id, offset, &data).await
                }
            },
        };
        match sent {
            Ok(()) => {}
            // Encoding failed before any byte was written: drop that frame, keep the session.
            Err(SynkError::Protocol(reason)) => warn!("dropping unsendable frame: {reason}"),
            Err(err) => return SessionEnd::Error(err),
        }
    }
}

/// Wait for either task to end, stop the other, and publish why. After an orderly close the other
/// task gets the time `close_notify` may take before it is aborted.
async fn supervise(
    mut read_task: JoinHandle<SessionEnd>,
    mut write_task: JoinHandle<SessionEnd>,
    stop: Arc<watch::Sender<bool>>,
    orderly: Arc<AtomicBool>,
    end: watch::Sender<Option<Arc<SessionEnd>>>,
) {
    let (first, mut other) = tokio::select! {
        done = &mut read_task => (done, write_task),
        done = &mut write_task => (done, read_task),
    };
    let reason = first.unwrap_or_else(|err| {
        SessionEnd::Error(SynkError::Transport(format!("session task failed: {err}")))
    });
    stop.send_replace(true);
    let finished = orderly.load(Ordering::Relaxed)
        && timeout(CLOSE_NOTIFY_BOUND * 2, &mut other).await.is_ok();
    if !finished {
        other.abort();
        // Wait for the aborted task so the connection is really dropped before the end is announced.
        let _ = other.await;
    }
    end.send_replace(Some(Arc::new(reason)));
}
