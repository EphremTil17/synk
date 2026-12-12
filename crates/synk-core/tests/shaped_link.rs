//! A32 (Decision 23): the real session and transfer engine over a link shaped like the phone's
//! Wi-Fi uplink, to show that the credit window keeps keys sent the same way as a file quick
//! without slowing the file.

#![expect(
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a benchmark: the measurements print, and byte counts and ranks are far inside an \
              f64's and a usize's exact range"
)]

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use synk_core::crypto::random_bytes;
use synk_core::protocol::{ControlFrame, KeyEventFrame, TransferKind};
use synk_core::session::{Session, SessionHandles};
use synk_core::transfer::{
    for_receiver, for_sender, Commit, FileSink, Held, IncomingFile, Limits, OutgoingFile, Source,
    TransferReceiver, TransferSender, CREDIT_WINDOW, RECEIVE_QUEUE_FRAMES,
};
use synk_core::transport::{FrameReader, FrameWriter};
use synk_core::SynkResult;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

const MIB: u64 = 1 << 20;
/// The phone's measured upload rate, in bytes per second.
const RATE: f64 = 30e6;
/// Half the idle round trip.
const ONE_WAY: Duration = Duration::from_millis(4);
/// How often the link's clock looks for bytes that have arrived.
const TICK: Duration = Duration::from_micros(250);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One direction of the link: bytes leave at `RATE` and arrive `ONE_WAY` later. The queue in
/// front of the bottleneck has no bound (a bloated Wi-Fi queue), so only the engine's window
/// limits what is in flight ahead of a key.
#[derive(Default)]
struct Pipe(Mutex<PipeState>);

#[derive(Default)]
struct PipeState {
    /// When the bottleneck has sent everything accepted so far.
    free_at: Option<Instant>,
    /// Bytes on their way: when they arrive, the bytes, and how many of them were read.
    transit: VecDeque<(Instant, Vec<u8>, usize)>,
    reader: Option<Waker>,
    closed: bool,
}

/// The two ends of one direction. A thread of its own wakes the reader when bytes arrive, with
/// `thread::sleep`, which is precise to about a millisecond on Windows, where tokio's timers
/// follow the 15.6 ms system tick.
fn pipe() -> (PipeWriter, PipeReader) {
    let pipe = Arc::new(Pipe::default());
    let clock = Arc::clone(&pipe);
    thread::spawn(move || {
        // Runs until both ends are gone.
        while Arc::strong_count(&clock) > 1 {
            let mut state = lock(&clock.0);
            let arrived = state
                .transit
                .front()
                .is_some_and(|(at, ..)| *at <= Instant::now());
            let waker = (arrived || state.closed)
                .then(|| state.reader.take())
                .flatten();
            drop(state);
            if let Some(waker) = waker {
                waker.wake();
            }
            thread::sleep(TICK);
        }
    });
    (PipeWriter(Arc::clone(&pipe)), PipeReader(pipe))
}

struct PipeWriter(Arc<Pipe>);
struct PipeReader(Arc<Pipe>);

impl AsyncWrite for PipeWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let (now, data) = (Instant::now(), buf.to_vec());
        let mut state = lock(&self.0 .0);
        if state.closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let start = state.free_at.map_or(now, |at| at.max(now));
        let sent = start + Duration::from_secs_f64(data.len() as f64 / RATE);
        state.free_at = Some(sent);
        state.transit.push_back((sent + ONE_WAY, data, 0));
        drop(state);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        lock(&self.0 .0).closed = true;
        Poll::Ready(Ok(()))
    }
}

impl Drop for PipeWriter {
    fn drop(&mut self) {
        lock(&self.0 .0).closed = true;
    }
}

impl AsyncRead for PipeReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let now = Instant::now();
        let mut state = lock(&self.0 .0);
        let mut copied = false;
        while buf.remaining() > 0 {
            let Some((at, data, read)) = state.transit.front_mut() else {
                break;
            };
            if *at > now {
                break;
            }
            let n = buf.remaining().min(data.len() - *read);
            buf.put_slice(&data[*read..*read + n]);
            *read += n;
            copied = true;
            if *read == data.len() {
                state.transit.pop_front();
            }
        }
        if copied || (state.closed && state.transit.is_empty()) {
            return Poll::Ready(Ok(()));
        }
        state.reader = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Counts what it is given and keeps nothing.
struct CountSink(Arc<AtomicU64>);

impl FileSink for CountSink {
    type Partial = ();

    fn begin(&mut self, _: &IncomingFile<'_>) -> SynkResult<((), Option<Held>)> {
        Ok(((), None))
    }
    fn make_dir(&mut self, _: &IncomingFile<'_>) -> SynkResult<()> {
        Ok(())
    }
    fn group_folder(&mut self, _: &[u8; 16], folder: &str) -> SynkResult<String> {
        Ok(folder.to_owned())
    }
    fn truncate(&mut self, (): &mut (), _: u64) -> SynkResult<()> {
        Ok(())
    }
    fn write_at(&mut self, (): &mut (), _: u64, data: &[u8]) -> SynkResult<()> {
        self.0.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(())
    }
    fn commit(&mut self, (): (), _: u64, done: Commit) {
        done.finish(Ok(()));
    }
    fn abort(&mut self, (): (), _: bool) {}
    fn discard(&mut self, _: &[u8; 16], _: bool) {}
}

fn key() -> ControlFrame {
    ControlFrame::KeyEvent(KeyEventFrame {
        text: "a".into(),
        virtual_key: 0,
        is_down: true,
    })
}

/// The `p`-th quantile of `sorted`, in milliseconds.
fn ms(sorted: &[Duration], p: f64) -> f64 {
    let rank = (sorted.len() as f64 * p).ceil().max(1.0) as usize;
    sorted[rank.min(sorted.len()) - 1].as_secs_f64() * 1e3
}

/// A32: a file streams from A to B over the shaped link while keys go the same way, one every
/// 20 ms after the last arrived. The file keeps the link full (at least 95 % of its rate, the
/// 8 MiB window's figure on the same link being 29.9 MB/s) and keys stay under 50 ms at p95.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a benchmark: about 10 s of shaped traffic, sensitive to a busy machine"]
async fn a_file_on_a_30_mb_s_link_leaves_room_for_keys() {
    let started = Instant::now();
    thread::sleep(Duration::from_millis(1));
    let tick = started.elapsed();
    assert!(
        tick < Duration::from_millis(3),
        "thread::sleep(1 ms) took {tick:?}: this machine's timer is too coarse for the link"
    );

    let (ab_write, ab_read) = pipe();
    let (ba_write, ba_read) = pipe();
    let SessionHandles {
        hi: a_hi,
        bulk: a_bulk,
        incoming: mut a_in,
        closed: a_closed,
        ..
    } = Session::start(FrameReader::new(ba_read), FrameWriter::new(ab_write));
    let SessionHandles {
        hi: b_hi,
        incoming: mut b_in,
        closed: b_closed,
        ..
    } = Session::start(FrameReader::new(ab_read), FrameWriter::new(ba_write));

    let sender = TransferSender::start(a_bulk, Arc::new(|_| {}));
    {
        let sender = sender.clone();
        tokio::spawn(async move {
            while let Some(frame) = a_in.recv().await {
                if for_sender(&frame) {
                    sender.handle(frame);
                }
            }
        });
    }
    // B: the receiver on a thread of its own behind `RECEIVE_QUEUE_FRAMES`, as on the
    // platforms; keys are timed as they come off the session, before anything else.
    let written = Arc::new(AtomicU64::new(0));
    let (to_receiver, mut frames) = mpsc::channel::<ControlFrame>(RECEIVE_QUEUE_FRAMES);
    {
        let (written, hi) = (Arc::clone(&written), b_hi.clone());
        thread::spawn(move || {
            let limits = Limits {
                max_image_bytes: MIB,
            };
            let replies = Arc::new(move |frame| {
                let _ = hi.blocking_send(frame);
            });
            let mut receiver =
                TransferReceiver::new(CountSink(written), limits, replies, Arc::new(|_| {}));
            while let Some(frame) = frames.blocking_recv() {
                receiver.handle(&frame);
            }
        });
    }
    let (keys_in, mut keys) = mpsc::unbounded_channel::<Instant>();
    tokio::spawn(async move {
        while let Some(frame) = b_in.recv().await {
            if matches!(frame, ControlFrame::KeyEvent(_)) {
                let _ = keys_in.send(Instant::now());
            } else if for_receiver(&frame) && to_receiver.send(frame).await.is_err() {
                return;
            }
        }
    });

    let source: Arc<dyn Source> = Arc::new(vec![0u8; (384 * MIB) as usize]);
    assert!(sender.send(OutgoingFile::file(
        1,
        TransferKind::File,
        random_bytes(),
        "big.bin",
        source
    )));
    // Let the window and the queues settle, then measure for 5 s.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (from, measured) = (written.load(Ordering::SeqCst), Instant::now());
    let mut took = Vec::new();
    while measured.elapsed() < Duration::from_secs(5) {
        let sent = Instant::now();
        a_hi.send(key()).await.unwrap();
        let arrived = tokio::time::timeout(Duration::from_secs(5), keys.recv())
            .await
            .expect("a key never arrived")
            .unwrap();
        took.push(arrived - sent);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let bytes = written.load(Ordering::SeqCst) - from;
    let rate = bytes as f64 / measured.elapsed().as_secs_f64();
    a_closed.close();
    b_closed.close();

    took.sort_unstable();
    let (p50, p95, worst) = (ms(&took, 0.5), ms(&took, 0.95), ms(&took, 1.0));
    println!(
        "A32: window {} KiB, link {:.0} MB/s with an {} ms round trip: {:.1} MB/s; {} keys the \
         same way p50 {p50:.1} ms, p95 {p95:.1} ms, worst {worst:.1} ms (thread::sleep(1 ms) \
         took {tick:?})",
        CREDIT_WINDOW >> 10,
        RATE / 1e6,
        2 * ONE_WAY.as_millis(),
        rate / 1e6,
        took.len()
    );
    assert!(
        rate >= 0.95 * RATE,
        "the file slowed to {:.1} MB/s",
        rate / 1e6
    );
    assert!(p95 < 50.0, "keys took {p95:.1} ms at p95");
}
