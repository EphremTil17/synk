//! The v3 transfer engine end to end over loopback mTLS sessions: resume, pause and cancel from
//! either side, folders, pipelined offers, asynchronous commits, and keys during a transfer.

#![expect(
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::significant_drop_tightening,
    reason = "integration tests: a failed unwrap is a failed test, the measurements print, and \
              short-lived test locks are held for their whole statement block"
)]

mod common;

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use synk_core::crypto::{random_bytes, DeviceIdentity};
use synk_core::protocol::{AskAction, ControlFrame, KeyEventFrame, TransferGroup, TransferKind};
use synk_core::session::{Session, SessionHandles};
use synk_core::transfer::{
    for_receiver, for_sender, free_folder_name, Commit, FileSink, FileSource, Held, IncomingFile,
    Limits, OutgoingFile, ResumeRecord, Source, TransferEvent, TransferReceiver, TransferSender,
    TransferState, CREDIT_WINDOW, PIECE_BYTES, RECEIVE_QUEUE_FRAMES,
};
use synk_core::{SynkError, SynkResult};
use tokio::sync::mpsc;

const MIB: u64 = 1 << 20;

// ---------------------------------------------------------------------------------------------
// Sinks

/// Writes partials and resume records under `<root>/.parts`, and commits into `<root>/<placement>`.
/// What a partial holds is never recorded: the receiver re-hashes it at every resume.
#[derive(Clone)]
struct DirSink {
    root: PathBuf,
    groups: Arc<Mutex<HashMap<[u8; 16], String>>>,
    truncated_to: Arc<Mutex<Vec<u64>>>,
}

struct DirPart {
    data: File,
    data_path: PathBuf,
    record_path: PathBuf,
    /// Written when the commit lands: this file (by key) was received, with its size.
    done_path: PathBuf,
    size: u64,
    dest: PathBuf,
}

impl DirSink {
    fn new(root: &Path) -> Self {
        fs::create_dir_all(root.join(".parts")).unwrap();
        Self {
            root: root.to_owned(),
            groups: Arc::default(),
            truncated_to: Arc::default(),
        }
    }

    fn paths(&self, key: &[u8; 16]) -> (PathBuf, PathBuf) {
        let hex = hex::encode(key);
        let parts = self.root.join(".parts");
        (
            parts.join(format!("{hex}.part")),
            parts.join(format!("{hex}.resume")),
        )
    }

    /// The persisted mark of a committed file (a real sink also drops it after 7 days).
    fn done_path(&self, key: &[u8; 16]) -> PathBuf {
        self.root
            .join(".parts")
            .join(format!("{}.done", hex::encode(key)))
    }

    /// The persisted folder of a folder transfer.
    fn group_path(&self, group_key: &[u8; 16]) -> PathBuf {
        self.root
            .join(".parts")
            .join(format!("{}.grp", hex::encode(group_key)))
    }

    fn partial_len(&self, key: &[u8; 16]) -> Option<u64> {
        fs::metadata(self.paths(key).0).ok().map(|m| m.len())
    }
}

fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, data, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, data, offset)?;
        offset += n as u64;
        data = &data[n..];
    }
    Ok(())
}

impl FileSink for DirSink {
    type Partial = DirPart;

    fn begin(&mut self, file: &IncomingFile<'_>) -> SynkResult<(DirPart, Option<Held>)> {
        let (data_path, record_path) = self.paths(&file.file_key);
        let kept = fs::read(&record_path)
            .ok()
            .and_then(|bytes| ResumeRecord::parse(&bytes))
            .filter(|record| record.is_for(file) && Path::new(&record.partial) == data_path)
            .and_then(|_| File::open(&data_path).ok())
            .and_then(|data| FileSource::new(data).ok());
        let data = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(kept.is_none())
            .open(&data_path)?;
        if kept.is_none() {
            let record = ResumeRecord::new(file, data_path.to_string_lossy());
            fs::write(&record_path, record.encode())?;
        }
        let part = DirPart {
            data,
            data_path,
            record_path,
            done_path: self.done_path(&file.file_key),
            size: file.size,
            dest: self.root.join(file.placement.relative_path()),
        };
        Ok((part, kept.map(|source| Box::new(source) as Held)))
    }

    fn make_dir(&mut self, dir: &IncomingFile<'_>) -> SynkResult<()> {
        fs::create_dir_all(self.root.join(dir.placement.relative_path()))?;
        Ok(())
    }

    fn group_folder(&mut self, group_key: &[u8; 16], folder: &str) -> SynkResult<String> {
        let mut groups = self.groups.lock().unwrap();
        if let Some(name) = groups.get(group_key) {
            return Ok(name.clone());
        }
        // A folder resumed after a restart goes where it started (Decision 14): the members'
        // records first, then this sink's own group map.
        let recorded = fs::read_dir(self.root.join(".parts"))?
            .filter_map(|entry| fs::read(entry.ok()?.path()).ok())
            .filter_map(|bytes| ResumeRecord::parse(&bytes)?.group)
            .find(|group| group.key == *group_key)
            .map(|group| group.folder)
            .or_else(|| fs::read_to_string(self.group_path(group_key)).ok());
        if let Some(name) = recorded {
            groups.insert(*group_key, name.clone());
            return Ok(name);
        }
        let folders = self.root.join("Folders");
        let name = free_folder_name(folder, |candidate| {
            folders.join(candidate).exists() || groups.values().any(|n| n == candidate)
        });
        fs::write(self.group_path(group_key), &name)?;
        groups.insert(*group_key, name.clone());
        Ok(name)
    }

    fn already_received(&mut self, file: &IncomingFile<'_>) -> bool {
        fs::read_to_string(self.done_path(&file.file_key))
            .is_ok_and(|size| size == file.size.to_string())
    }

    fn truncate(&mut self, part: &mut DirPart, len: u64) -> SynkResult<()> {
        self.truncated_to.lock().unwrap().push(len);
        part.data.set_len(len)?;
        Ok(())
    }

    fn write_at(&mut self, part: &mut DirPart, offset: u64, data: &[u8]) -> SynkResult<()> {
        Ok(write_all_at(&part.data, offset, data)?)
    }

    fn commit(&mut self, part: DirPart, _mtime_ms: u64, done: Commit) {
        let result = (|| -> SynkResult<()> {
            part.data.sync_all()?;
            drop(part.data);
            fs::create_dir_all(part.dest.parent().unwrap())?;
            fs::rename(&part.data_path, &part.dest)?;
            fs::remove_file(&part.record_path)?;
            fs::write(&part.done_path, part.size.to_string())?;
            Ok(())
        })();
        done.finish(result);
    }

    fn abort(&mut self, part: DirPart, keep: bool) {
        drop(part.data);
        if !keep {
            let _ = fs::remove_file(&part.data_path);
            let _ = fs::remove_file(&part.record_path);
        }
    }

    fn discard(&mut self, key: &[u8; 16], whole_group: bool) {
        if whole_group {
            let _ = fs::remove_file(self.group_path(key));
        }
        let Ok(entries) = fs::read_dir(self.root.join(".parts")) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(record) = fs::read(&path).ok().and_then(|b| ResumeRecord::parse(&b)) else {
                continue;
            };
            let hit = if whole_group {
                record.group.is_some_and(|g| g.key == *key)
            } else {
                record.file_key == *key
            };
            if hit {
                let _ = fs::remove_file(&record.partial);
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// Keeps what arrives in memory (or only counts it), with an optionally slow, failing commit.
#[derive(Clone, Default)]
struct MemSink {
    log: Arc<MemLog>,
    discard: bool,
    commit_delay: Duration,
    /// Run the (slow) commit on the receiver's thread, one after another.
    commit_inline: bool,
    fail_commit_of: Option<String>,
    /// Refuse every offer with this reason.
    refuse_with: Option<String>,
    /// Every write takes this many microseconds (0: none): a disk slower than the link.
    write_delay_us: Arc<AtomicU64>,
    /// The file with this key already holds this many bytes of zeros (kept from an earlier try).
    held_zeros: Option<([u8; 16], u64)>,
}

/// A file of zeros that exists only in memory, read at any offset.
struct Zeros(u64);

impl Source for Zeros {
    fn size(&self) -> u64 {
        self.0
    }

    fn mtime_ms(&self) -> u64 {
        0
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = usize::try_from(self.0.saturating_sub(offset))
            .unwrap_or(usize::MAX)
            .min(buf.len());
        buf[..len].fill(0);
        Ok(len)
    }
}

#[derive(Default)]
struct MemLog {
    /// Committed files and directories by placement path, with their mtime.
    committed: Mutex<HashMap<PathBuf, (Vec<u8>, u64)>>,
    dirs: Mutex<HashMap<PathBuf, u64>>,
    bytes: AtomicU64,
    commits_running: AtomicUsize,
    most_commits_running: AtomicUsize,
}

struct MemPart {
    path: PathBuf,
    data: Vec<u8>,
}

impl FileSink for MemSink {
    type Partial = MemPart;

    fn begin(&mut self, file: &IncomingFile<'_>) -> SynkResult<(MemPart, Option<Held>)> {
        if let Some(reason) = &self.refuse_with {
            return Err(SynkError::Refused(reason.clone()));
        }
        let part = MemPart {
            path: file.placement.relative_path(),
            data: Vec::new(),
        };
        let held = self
            .held_zeros
            .filter(|(key, _)| *key == file.file_key)
            .map(|(_, len)| Box::new(Zeros(len)) as Held);
        Ok((part, held))
    }

    fn make_dir(&mut self, dir: &IncomingFile<'_>) -> SynkResult<()> {
        self.log
            .dirs
            .lock()
            .unwrap()
            .insert(dir.placement.relative_path(), dir.mtime_ms);
        Ok(())
    }

    fn group_folder(&mut self, _group_key: &[u8; 16], folder: &str) -> SynkResult<String> {
        Ok(folder.to_owned())
    }

    fn truncate(&mut self, _part: &mut MemPart, _len: u64) -> SynkResult<()> {
        Ok(())
    }

    fn write_at(&mut self, part: &mut MemPart, offset: u64, data: &[u8]) -> SynkResult<()> {
        let delay = self.write_delay_us.load(Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(Duration::from_micros(delay));
        }
        self.log
            .bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        if !self.discard {
            assert_eq!(offset, part.data.len() as u64);
            part.data.extend_from_slice(data);
        }
        Ok(())
    }

    fn commit(&mut self, part: MemPart, mtime_ms: u64, done: Commit) {
        let log = Arc::clone(&self.log);
        let fail = self
            .fail_commit_of
            .as_ref()
            .is_some_and(|name| part.path.ends_with(name));
        let delay = self.commit_delay;
        let work = move || {
            let running = log.commits_running.fetch_add(1, Ordering::SeqCst) + 1;
            log.most_commits_running
                .fetch_max(running, Ordering::SeqCst);
            std::thread::sleep(delay);
            log.commits_running.fetch_sub(1, Ordering::SeqCst);
            if fail {
                return Err(SynkError::Io(std::io::Error::other("injected")));
            }
            log.committed
                .lock()
                .unwrap()
                .insert(part.path, (part.data, mtime_ms));
            Ok(())
        };
        if delay.is_zero() || self.commit_inline {
            done.finish(work());
        } else {
            // A small pool in a real platform; a thread per commit is enough here.
            std::thread::spawn(move || done.finish(work()));
        }
    }

    fn abort(&mut self, _part: MemPart, _keep: bool) {}

    fn discard(&mut self, _key: &[u8; 16], _whole_group: bool) {}
}

// ---------------------------------------------------------------------------------------------
// One side of a session: a sender, a receiver on its own thread, and what the side observed.

enum ToReceiver {
    Frame(ControlFrame),
    Stop(u64, bool),
    StopGroup([u8; 16], bool),
    Ask([u8; 16], bool, AskAction),
}

#[derive(Default)]
struct Seen {
    events: Mutex<Vec<TransferEvent>>,
    /// Data bytes of the chunks this side received, in all and per transfer.
    chunk_bytes: AtomicU64,
    bytes_by_id: Mutex<HashMap<u64, u64>>,
    /// `TransferResult`s this side received, per transfer id.
    results: Mutex<HashMap<u64, u32>>,
    /// Offsets of the first chunk of each transfer this side received.
    first_offsets: Mutex<HashMap<u64, u64>>,
    /// When this side first saw an offer, sent an accept, saw an accept, saw a chunk; also per
    /// transfer ("offer in 7", "accept out 7").
    marks: Mutex<HashMap<String, Instant>>,
}

impl Seen {
    fn mark(&self, what: impl Into<String>) {
        self.marks
            .lock()
            .unwrap()
            .entry(what.into())
            .or_insert_with(Instant::now);
    }

    fn between(&self, from: &str, to: &str) -> Duration {
        let marks = self.marks.lock().unwrap();
        marks[to] - marks[from]
    }
}

impl Seen {
    fn state_of(&self, id: u64) -> Option<TransferState> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|e| match e {
                TransferEvent::State {
                    transfer_id, state, ..
                } if *transfer_id == id && state.is_final() => Some(state.clone()),
                _ => None,
            })
    }

    fn by_peer(&self, id: u64) -> bool {
        self.events.lock().unwrap().iter().any(|e| {
            matches!(e, TransferEvent::State { transfer_id, by_peer: true, state } if *transfer_id == id && state.is_final())
        })
    }

    /// Wait for an event that `wanted` picks.
    async fn wait_event(&self, wanted: impl Fn(&TransferEvent) -> bool) -> TransferEvent {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(event) = self.events.lock().unwrap().iter().find(|e| wanted(e)) {
                return event.clone();
            }
            assert!(Instant::now() < deadline, "the event never came");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Wait until `n` transfers have reached a final state.
    async fn wait_finals(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let finals = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, TransferEvent::State { state, .. } if state.is_final()))
                .count();
            if finals >= n {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "only {finals} of {n} transfers ended"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Ids of the offers this side's receiver accepted.
    fn incoming(&self) -> Vec<u64> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                TransferEvent::Incoming { transfer_id, .. } => Some(*transfer_id),
                _ => None,
            })
            .collect()
    }

    /// Wait until every offer this side's receiver accepted has reached a final state.
    async fn wait_incoming_finals(&self) -> Vec<u64> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let incoming = self.incoming();
            let open: Vec<u64> = incoming
                .iter()
                .copied()
                .filter(|&id| self.state_of(id).is_none())
                .collect();
            if open.is_empty() {
                return incoming;
            }
            assert!(Instant::now() < deadline, "still open: {open:?}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn wait_final(&self, id: u64) -> TransferState {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(state) = self.state_of(id) {
                return state;
            }
            assert!(Instant::now() < deadline, "transfer {id} never ended");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

struct Side {
    sender: TransferSender,
    to_receiver: mpsc::Sender<ToReceiver>,
    seen: Arc<Seen>,
    hi: mpsc::Sender<ControlFrame>,
    keys: mpsc::UnboundedReceiver<Instant>,
    closed: synk_core::session::SessionClosed,
    /// While set, chunks at or past this offset are not passed to the receiver, and the session
    /// is closed instead (a dropped link).
    cut_at: Arc<AtomicU64>,
    /// When set, the session is closed instead of passing on a `TransferComplete`.
    cut_before_complete: Arc<AtomicBool>,
    /// When set, the session is closed instead of passing on a `TransferResult`.
    cut_before_result: Arc<AtomicBool>,
}

impl Side {
    fn send(&self, item: OutgoingFile) {
        assert!(self.sender.send(item));
    }

    async fn ask(&self, key: [u8; 16], action: AskAction) {
        self.to_receiver
            .send(ToReceiver::Ask(key, false, action))
            .await
            .unwrap_or_else(|_| panic!("the receiver ended"));
    }

    async fn stop_incoming_group(&self, key: [u8; 16], keep: bool) {
        self.to_receiver
            .send(ToReceiver::StopGroup(key, keep))
            .await
            .unwrap_or_else(|_| panic!("the receiver ended"));
    }

    async fn stop_incoming(&self, id: u64, keep: bool) {
        self.to_receiver
            .send(ToReceiver::Stop(id, keep))
            .await
            .unwrap_or_else(|_| panic!("the receiver ended"));
    }
}

struct Options {
    reply_delay: Duration,
}

fn start_side<S: FileSink + Send + 'static>(
    handles: SessionHandles,
    sink: S,
    options: &Options,
) -> Side {
    let SessionHandles {
        hi,
        bulk,
        mut incoming,
        closed,
        ..
    } = handles;
    let seen = Arc::new(Seen::default());
    let events = {
        let seen = Arc::clone(&seen);
        Arc::new(move |e| seen.events.lock().unwrap().push(e))
    };
    let sender = TransferSender::start(bulk, events.clone());

    // Replies go out on the interactive lane, optionally after a fixed delay (a slower network).
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<(Instant, ControlFrame)>();
    let delay = options.reply_delay;
    let hi_out = hi.clone();
    tokio::spawn(async move {
        while let Some((at, frame)) = reply_rx.recv().await {
            // A timer, even an elapsed one, waits for the timer's next tick (about 1 ms here).
            if at + delay > Instant::now() {
                tokio::time::sleep_until((at + delay).into()).await;
            }
            if hi_out.send(frame).await.is_err() {
                return;
            }
        }
    });
    let replies = {
        let seen = Arc::clone(&seen);
        Arc::new(move |frame| {
            if let ControlFrame::TransferAccept { transfer_id, .. } = frame {
                seen.mark("accept out");
                seen.mark(format!("accept out {transfer_id}"));
            }
            let _ = reply_tx.send((Instant::now(), frame));
        })
    };

    // Bounded like the platforms' worker queues, and as the engine's flow control requires: it
    // holds a window of data, so the session's frames (keys above all) never wait behind it.
    let (to_receiver, mut from_session) = mpsc::channel::<ToReceiver>(RECEIVE_QUEUE_FRAMES);
    std::thread::spawn(move || {
        let limits = Limits {
            max_image_bytes: 32 * MIB,
        };
        let mut receiver = TransferReceiver::new(sink, limits, replies, events);
        while let Some(message) = from_session.blocking_recv() {
            match message {
                ToReceiver::Frame(frame) => receiver.handle(&frame),
                ToReceiver::Stop(id, keep) => {
                    receiver.stop(id, keep);
                }
                ToReceiver::StopGroup(key, keep) => receiver.stop_group(&key, keep),
                ToReceiver::Ask(key, group, action) => receiver.ask(key, group, action),
            }
        }
    });

    let (key_tx, keys) = mpsc::unbounded_channel();
    let cut_at = Arc::new(AtomicU64::new(u64::MAX));
    let cut_before_complete = Arc::new(AtomicBool::new(false));
    let cut_before_result = Arc::new(AtomicBool::new(false));
    {
        let (sender, to_receiver, seen, cut_at, closed, cut_complete, cut_result) = (
            sender.clone(),
            to_receiver.clone(),
            Arc::clone(&seen),
            Arc::clone(&cut_at),
            closed.clone(),
            Arc::clone(&cut_before_complete),
            Arc::clone(&cut_before_result),
        );
        tokio::spawn(async move {
            while let Some(frame) = incoming.recv().await {
                match &frame {
                    ControlFrame::KeyEvent(_) => {
                        let _ = key_tx.send(Instant::now());
                        continue;
                    }
                    ControlFrame::TransferChunk {
                        transfer_id,
                        offset,
                        data,
                    } => {
                        if *offset >= cut_at.load(Ordering::SeqCst) {
                            closed.close();
                            return;
                        }
                        seen.mark("chunk in");
                        seen.chunk_bytes
                            .fetch_add(data.len() as u64, Ordering::Relaxed);
                        *seen
                            .bytes_by_id
                            .lock()
                            .unwrap()
                            .entry(*transfer_id)
                            .or_default() += data.len() as u64;
                        seen.first_offsets
                            .lock()
                            .unwrap()
                            .entry(*transfer_id)
                            .or_insert(*offset);
                    }
                    ControlFrame::TransferComplete { .. }
                        if cut_complete.load(Ordering::SeqCst) =>
                    {
                        closed.close();
                        return;
                    }
                    ControlFrame::TransferOffer { transfer_id, .. } => {
                        seen.mark("offer in");
                        seen.mark(format!("offer in {transfer_id}"));
                    }
                    ControlFrame::TransferAccept { .. } => seen.mark("accept in"),
                    ControlFrame::TransferResult { .. } if cut_result.load(Ordering::SeqCst) => {
                        closed.close();
                        return;
                    }
                    ControlFrame::TransferResult { transfer_id, .. } => {
                        *seen
                            .results
                            .lock()
                            .unwrap()
                            .entry(*transfer_id)
                            .or_default() += 1;
                    }
                    _ => {}
                }
                if for_sender(&frame) {
                    sender.handle(frame.clone());
                }
                if for_receiver(&frame) && to_receiver.send(ToReceiver::Frame(frame)).await.is_err()
                {
                    return;
                }
            }
        });
    }
    Side {
        sender,
        to_receiver,
        seen,
        hi,
        keys,
        closed,
        cut_at,
        cut_before_complete,
        cut_before_result,
    }
}

/// A fresh session: `a` sends to `b`, whose receiver uses `sink`.
async fn link<S: FileSink + Send + 'static>(sink: S, options: &Options) -> (Side, Side) {
    let phone = DeviceIdentity::generate("phone").unwrap();
    let host = DeviceIdentity::generate("host").unwrap();
    let pair = common::connect_pair(&phone, &host, true, true).await;
    let (pr, pw) = pair.phone.into_split();
    let (hr, hw) = pair.host.into_split();
    let a = start_side(Session::start(pr, pw), MemSink::default(), options);
    let b = start_side(Session::start(hr, hw), sink, options);
    (a, b)
}

const fn no_delay() -> Options {
    Options {
        reply_delay: Duration::ZERO,
    }
}

fn data(len: u64, seed: u8) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64 ^ u64::from(seed);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("synk-engine-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source_file(dir: &TempDir, name: &str, bytes: &[u8]) -> (PathBuf, Arc<dyn Source>) {
    let path = dir.0.join(name);
    fs::write(&path, bytes).unwrap();
    let source = FileSource::new(File::open(&path).unwrap()).unwrap();
    (path, Arc::new(source))
}

/// Sends a key from one side every 10 ms on a task of its own and records how long each took to
/// reach the other side, whose key receiver it borrows until `stop`.
struct KeyProbe {
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<(Vec<Duration>, mpsc::UnboundedReceiver<Instant>)>,
}

impl KeyProbe {
    fn start(from: &Side, to: &mut Side) -> Self {
        let mut keys = std::mem::replace(&mut to.keys, mpsc::unbounded_channel().1);
        let (stop, hi) = (Arc::new(AtomicBool::new(false)), from.hi.clone());
        let stopped = Arc::clone(&stop);
        let task = tokio::spawn(async move {
            let mut took = Vec::new();
            while !stopped.load(Ordering::SeqCst) {
                let sent = Instant::now();
                let key = KeyEventFrame {
                    text: "a".into(),
                    virtual_key: 0,
                    is_down: true,
                };
                if hi.send(ControlFrame::KeyEvent(key)).await.is_err() {
                    break;
                }
                match tokio::time::timeout(Duration::from_secs(30), keys.recv()).await {
                    Ok(Some(at)) => took.push(at - sent),
                    _ => took.push(Duration::from_secs(30)),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            (took, keys)
        });
        Self { stop, task }
    }

    /// Stop probing, give `to` its key receiver back, and return how long each key took.
    async fn stop(self, to: &mut Side) -> Vec<Duration> {
        self.stop.store(true, Ordering::SeqCst);
        let (took, keys) = self.task.await.unwrap();
        to.keys = keys;
        took
    }

    /// Probe for `time`; see `stop`.
    async fn run_for(self, time: Duration, to: &mut Side) -> Vec<Duration> {
        tokio::time::sleep(time).await;
        self.stop(to).await
    }
}

/// The 90th-percentile delay.
fn p90(took: &[Duration]) -> Duration {
    let mut sorted = took.to_vec();
    sorted.sort_unstable();
    sorted
        .get((sorted.len() * 9).div_ceil(10).saturating_sub(1))
        .copied()
        .unwrap_or_default()
}

/// How long most keys may take while a transfer runs: 50 ms on top of what an idle key took in
/// this same run, so a loaded machine does not fail the test but keys stuck behind file data do.
fn key_bound(idle: &[Duration]) -> Duration {
    Duration::from_millis(50) + 2 * p90(idle)
}

fn file_item(id: u64, key: [u8; 16], name: &str, source: Arc<dyn Source>) -> OutgoingFile {
    OutgoingFile::file(id, TransferKind::File, key, name, source)
}

// ---------------------------------------------------------------------------------------------
// Resume, pause and cancel

/// Send 64 MiB, drop the link after 19 MiB arrived, and resume with a new offer for the same file.
/// Returns what crossed the wire on the second attempt and where it started.
/// What changes between the dropped attempt and the resume.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tamper {
    Nothing,
    /// One byte of the source inside the receiver's prefix.
    Source,
    /// The receiver's partial gets a 4 MiB region of zeros inside its prefix.
    ZeroedPartial,
    /// The receiver's partial is cut to 13.5 MiB.
    ShortPartial,
    /// The receiver's partial is the whole source followed by 1 MiB of junk.
    LongPartial,
}

async fn drop_then_resume(tamper: Tamper) -> (u64, Option<u64>, TransferState, Vec<u8>, Vec<u64>) {
    let tag = match tamper {
        Tamper::Nothing => "a2",
        Tamper::Source => "a3",
        Tamper::ZeroedPartial => "a15",
        Tamper::ShortPartial => "a16",
        Tamper::LongPartial => "a18-long",
    };
    let dir = TempDir::new(tag);
    let sink = DirSink::new(&dir.0.join("save"));
    let mut bytes = data(64 * MIB, 1);
    let (path, source) = source_file(&dir, "big.bin", &bytes);
    let key = random_bytes::<16>();

    let (a, b) = link(sink.clone(), &no_delay()).await;
    b.cut_at.store(19 * MIB, Ordering::SeqCst);
    a.send(file_item(1, key, "big.bin", source));
    assert_eq!(
        a.seen.wait_final(1).await,
        TransferState::Failed("disconnected".into())
    );
    // The receiver ends with the session (when its side is dropped) and keeps the partial.
    let b_seen = Arc::clone(&b.seen);
    drop((a, b));
    assert_eq!(
        b_seen.wait_final(1).await,
        TransferState::Failed("disconnected".into())
    );
    let arrived = b_seen.chunk_bytes.load(Ordering::SeqCst);
    assert!((19 * MIB..20 * MIB).contains(&arrived), "{arrived}");
    assert!(sink.partial_len(&key).is_some(), "the partial is kept");

    let partial = sink.paths(&key).0;
    match tamper {
        Tamper::Nothing => {}
        Tamper::Source => {
            // Same size, different bytes inside the first piece the receiver holds.
            bytes[usize::try_from(MIB).unwrap()] ^= 0xFF;
            fs::write(&path, &bytes).unwrap();
        }
        Tamper::ZeroedPartial => {
            // Piece 1 of the partial is lost (zeros, as after a power cut), its length unchanged.
            let file = OpenOptions::new().write(true).open(&partial).unwrap();
            write_all_at(
                &file,
                PIECE_BYTES,
                &vec![0; usize::try_from(PIECE_BYTES).unwrap()],
            )
            .unwrap();
        }
        Tamper::ShortPartial => {
            let file = OpenOptions::new().write(true).open(&partial).unwrap();
            file.set_len(13 * MIB + MIB / 2).unwrap();
        }
        Tamper::LongPartial => {
            let mut long = bytes.clone();
            long.extend_from_slice(&vec![0xEE; 1 << 20]);
            fs::write(&partial, long).unwrap();
        }
    }
    let source: Arc<dyn Source> = Arc::new(FileSource::new(File::open(&path).unwrap()).unwrap());
    let (a, b) = link(sink.clone(), &no_delay()).await;
    a.send(file_item(2, key, "big.bin", source));
    let state = a.seen.wait_final(2).await;
    assert_eq!(b.seen.wait_final(2).await, state);
    let sent = b.seen.chunk_bytes.load(Ordering::SeqCst);
    let first = b.seen.first_offsets.lock().unwrap().get(&2).copied();
    let saved = fs::read(dir.0.join("save").join("big.bin")).unwrap_or_default();
    assert_eq!(saved, bytes, "the saved file is the current source");
    let truncated = sink.truncated_to.lock().unwrap().clone();
    (sent, first, state, saved, truncated)
}

/// A2: a dropped link resumes at piece 4 and only the rest crosses the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_transfer_resumes_from_its_verified_prefix() {
    let (sent, first, state, _, truncated) = drop_then_resume(Tamper::Nothing).await;
    println!("A2: second attempt started at {first:?} and sent {sent} bytes");
    assert_eq!(state, TransferState::Done);
    assert_eq!(first, Some(4 * PIECE_BYTES), "resumes at piece 4 (16 MiB)");
    assert_eq!(sent, 64 * MIB - 16 * MIB, "only the rest crosses the wire");
    assert_eq!(
        truncated,
        [16 * MIB],
        "the partial piece past the prefix is cut"
    );
}

/// A3: the source changed inside the prefix, so the resume restarts at 0 and still verifies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_source_changed_inside_the_prefix_restarts_from_zero() {
    let (sent, first, state, _, truncated) = drop_then_resume(Tamper::Source).await;
    println!("A3: second attempt started at {first:?} and sent {sent} bytes");
    assert_eq!(state, TransferState::Done);
    assert_eq!(first, Some(0));
    assert_eq!(sent, 64 * MIB);
    assert_eq!(truncated, [0], "the stale partial is discarded");
}

/// A15: damage inside the receiver's partial prefix changes its fingerprint, so the sender
/// starts over at 0 and the file still verifies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_partial_prefix_restarts_from_zero() {
    let (sent, first, state, _, truncated) = drop_then_resume(Tamper::ZeroedPartial).await;
    println!("A15: second attempt started at {first:?} and sent {sent} bytes");
    assert_eq!(state, TransferState::Done);
    assert_eq!(first, Some(0));
    assert_eq!(sent, 64 * MIB);
    assert_eq!(truncated, [0], "the damaged partial is not used");
}

/// A16: a partial cut to 13.5 MiB resumes at piece 3 (12 MiB), whatever arrived before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shortened_partial_resumes_from_the_whole_pieces_it_still_has() {
    let (sent, first, state, _, truncated) = drop_then_resume(Tamper::ShortPartial).await;
    println!("A16: second attempt started at {first:?} and sent {sent} bytes");
    assert_eq!(state, TransferState::Done);
    assert_eq!(first, Some(3 * PIECE_BYTES));
    assert_eq!(sent, 64 * MIB - 12 * MIB);
    assert_eq!(truncated, [12 * MIB]);
}

/// A18: a partial longer than the file offers every piece, sends nothing, and the commit is cut
/// to exactly the file's size: the junk tail never lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partial_longer_than_the_file_never_commits_its_tail() {
    let (sent, first, state, saved, truncated) = drop_then_resume(Tamper::LongPartial).await;
    println!("A18: long partial resumed with {sent} bytes sent, first chunk {first:?}");
    assert_eq!(state, TransferState::Done);
    assert_eq!((sent, first), (0, None), "every piece was held");
    assert_eq!(saved.len() as u64, 64 * MIB, "exactly the file's size");
    assert_eq!(truncated, [64 * MIB], "the tail is cut before the commit");
}

/// A18: a 4 MiB-multiple file whose link dropped after its last chunk, before `Complete`,
/// resumes holding every piece and commits exactly `size` bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_holding_every_piece_commits_exactly_the_file() {
    let dir = TempDir::new("a18-whole");
    let sink = DirSink::new(&dir.0.join("save"));
    let bytes = data(16 * MIB, 5);
    let (path, source) = source_file(&dir, "whole.bin", &bytes);
    let key = random_bytes::<16>();
    let (a, b) = link(sink.clone(), &no_delay()).await;
    b.cut_before_complete.store(true, Ordering::SeqCst);
    a.send(file_item(1, key, "whole.bin", source));
    let b_seen = Arc::clone(&b.seen);
    assert_eq!(
        a.seen.wait_final(1).await,
        TransferState::Failed("disconnected".into())
    );
    drop((a, b));
    b_seen.wait_final(1).await;
    assert_eq!(
        sink.partial_len(&key),
        Some(16 * MIB),
        "every piece arrived"
    );

    let source: Arc<dyn Source> = Arc::new(FileSource::new(File::open(&path).unwrap()).unwrap());
    let (a, b) = link(sink.clone(), &no_delay()).await;
    a.send(file_item(2, key, "whole.bin", source));
    assert_eq!(a.seen.wait_final(2).await, TransferState::Done);
    assert_eq!(b.seen.chunk_bytes.load(Ordering::SeqCst), 0);
    assert_eq!(*sink.truncated_to.lock().unwrap(), [16 * MIB]);
    assert_eq!(fs::read(dir.0.join("save/whole.bin")).unwrap(), bytes);
}

/// A4: a pause keeps the partial and the next offer continues; a cancel drops it and the next
/// offer starts at 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_keeps_the_partial_and_cancel_discards_it() {
    let dir = TempDir::new("a4");
    let sink = DirSink::new(&dir.0.join("save"));
    let bytes = data(48 * MIB, 2);
    let (_, source) = source_file(&dir, "movie.mp4", &bytes);
    let key = random_bytes::<16>();
    let (a, b) = link(sink.clone(), &no_delay()).await;

    // Pause once more than two pieces arrived.
    a.send(file_item(1, key, "movie.mp4", Arc::clone(&source)));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < 9 * MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    a.sender.stop(1, true).wait().await;
    assert_eq!(a.seen.wait_final(1).await, TransferState::Paused);
    assert_eq!(b.seen.wait_final(1).await, TransferState::Paused);
    assert!(b.seen.by_peer(1) && !a.seen.by_peer(1));
    let kept = sink.partial_len(&key).unwrap();
    assert!(kept >= 8 * MIB, "kept {kept}");

    let before = b.seen.chunk_bytes.load(Ordering::SeqCst);
    a.send(file_item(2, key, "movie.mp4", Arc::clone(&source)));
    assert_eq!(a.seen.wait_final(2).await, TransferState::Done);
    let resumed_at = b.seen.first_offsets.lock().unwrap()[&2];
    assert!(resumed_at >= 2 * PIECE_BYTES, "resumed at {resumed_at}");
    assert_eq!(
        b.seen.chunk_bytes.load(Ordering::SeqCst) - before,
        48 * MIB - resumed_at
    );
    assert_eq!(
        fs::read(dir.0.join("save/Videos/movie.mp4")).unwrap(),
        bytes
    );

    // Cancel: the partial is gone and a new offer starts at 0.
    let key = random_bytes::<16>();
    let mark = b.seen.chunk_bytes.load(Ordering::SeqCst);
    a.send(file_item(3, key, "movie.mp4", Arc::clone(&source)));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < mark + 9 * MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    a.sender.stop(3, false).wait().await;
    assert_eq!(a.seen.wait_final(3).await, TransferState::Cancelled);
    assert_eq!(b.seen.wait_final(3).await, TransferState::Cancelled);
    assert_eq!(sink.partial_len(&key), None, "the partial is gone");
    a.send(file_item(4, key, "movie.mp4", source));
    assert_eq!(a.seen.wait_final(4).await, TransferState::Done);
    assert_eq!(b.seen.first_offsets.lock().unwrap()[&4], 0);
}

/// A5: the receiver pauses; the sender's job ends paused (by the peer), not failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiver_initiated_pause_leaves_the_senders_job_paused() {
    let dir = TempDir::new("a5");
    let sink = DirSink::new(&dir.0.join("save"));
    let bytes = data(40 * MIB, 3);
    let (_, source) = source_file(&dir, "x.zip", &bytes);
    let key = random_bytes::<16>();
    let (a, b) = link(sink.clone(), &no_delay()).await;

    a.send(file_item(7, key, "x.zip", Arc::clone(&source)));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < 5 * MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    b.stop_incoming(7, true).await;
    assert_eq!(a.seen.wait_final(7).await, TransferState::Paused);
    assert!(a.seen.by_peer(7), "the sender hears it from the receiver");
    assert_eq!(b.seen.wait_final(7).await, TransferState::Paused);
    assert!(sink.partial_len(&key).is_some());

    // And the receiver can cancel too.
    a.send(file_item(8, key, "x.zip", source));
    while b.seen.state_of(8).is_none() && b.seen.first_offsets.lock().unwrap().get(&8).is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    b.stop_incoming(8, false).await;
    assert_eq!(a.seen.wait_final(8).await, TransferState::Cancelled);
    assert_eq!(sink.partial_len(&key), None);
}

// ---------------------------------------------------------------------------------------------
// Folders, pipelining and asynchronous commits

fn folder_items(
    first_id: u64,
    group: &TransferGroup,
    files: u64,
    file_bytes: u64,
) -> Vec<OutgoingFile> {
    // Files first, then each directory after what is inside it, as a sender offers them.
    let mut items = Vec::new();
    for i in 0..files {
        let source: Arc<dyn Source> = Arc::new(data(file_bytes, u8::try_from(i % 251).unwrap()));
        let mut item = file_item(
            first_id + i,
            random_bytes(),
            &format!("sub{}/f{i}.txt", i % 7),
            source,
        );
        item.mtime_ms = 1_765_400_000_000 + i;
        items.push(item);
    }
    let dirs = first_id + files;
    items.extend([
        OutgoingFile::directory(dirs, random_bytes(), "empty", 1_000),
        OutgoingFile::directory(dirs + 1, random_bytes(), "nested/deeper/empty too", 2_000),
        OutgoingFile::directory(dirs + 2, random_bytes(), "nested", 3_000),
    ]);
    items
        .into_iter()
        .map(|item| item.in_group(group.clone()))
        .collect()
}

/// A6: 2,000 files and 3 empty directories arrive in place with their mtimes, and with a 5 ms
/// reply delay the run is far faster than one round trip per file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_of_2000_small_files_is_pipelined() {
    const FILES: u64 = 2000;
    // What the same folder costs now without the delay, under whatever load this run has.
    let plain = {
        let (a, _b) = link(MemSink::default(), &no_delay()).await;
        let group = TransferGroup {
            key: random_bytes(),
            folder: "Plain".into(),
            files: FILES,
            bytes: FILES * 1024,
        };
        let started = Instant::now();
        for item in folder_items(100, &group, FILES, 1024) {
            a.send(item);
        }
        a.seen
            .wait_finals(usize::try_from(FILES + 3).unwrap())
            .await;
        started.elapsed()
    };
    let sink = MemSink::default();
    let log = Arc::clone(&sink.log);
    let options = Options {
        reply_delay: Duration::from_millis(5),
    };
    let (a, b) = link(sink, &options).await;
    let group = TransferGroup {
        key: random_bytes(),
        folder: "Holiday: 2026".into(),
        files: FILES,
        bytes: FILES * 1024,
    };
    let started = Instant::now();
    for item in folder_items(100, &group, FILES, 1024) {
        a.send(item);
    }
    a.seen
        .wait_finals(usize::try_from(FILES + 3).unwrap())
        .await;
    let took = started.elapsed();
    for id in 100..100 + 3 + FILES {
        assert_eq!(a.seen.state_of(id), Some(TransferState::Done), "{id}");
    }
    let added = took.saturating_sub(plain);
    println!(
        "A6: {FILES} files + 3 directories with a 5 ms reply delay took {took:?}, {added:?} more \
         than without the delay ({plain:?})"
    );
    assert!(
        added < Duration::from_millis(FILES * 5 / 2),
        "the delay added {added:?}, not less than half of {FILES} x 5 ms"
    );

    let committed = log.committed.lock().unwrap();
    assert_eq!(committed.len(), usize::try_from(FILES).unwrap());
    let root = Path::new("Folders").join("Holiday_ 2026");
    for i in 0..FILES {
        let path = root.join(format!("sub{}", i % 7)).join(format!("f{i}.txt"));
        let (bytes, mtime) = &committed[&path];
        assert_eq!(
            *bytes,
            data(1024, u8::try_from(i % 251).unwrap()),
            "{path:?}"
        );
        assert_eq!(*mtime, 1_765_400_000_000 + i);
    }
    let dirs = log.dirs.lock().unwrap();
    assert_eq!(dirs[&root.join("empty")], 1_000);
    assert_eq!(
        dirs[&root.join("nested").join("deeper").join("empty too")],
        2_000
    );
    assert_eq!(dirs[&root.join("nested")], 3_000);
    drop(b);
}

/// A7: the same folder sent again goes to `<name> (2)`, every member together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_transfer_of_the_same_folder_lands_in_name_2() {
    let dir = TempDir::new("a7");
    let save = dir.0.join("save");
    let (a, b) = link(DirSink::new(&save), &no_delay()).await;
    for (round, first_id) in [(0u64, 10u64), (1, 100)] {
        let group = TransferGroup {
            key: random_bytes(),
            folder: "Album".into(),
            files: 20,
            bytes: 20 * 3000,
        };
        for item in folder_items(first_id, &group, 20, 3000) {
            a.send(item);
        }
        for id in first_id..first_id + 23 {
            assert_eq!(
                a.seen.wait_final(id).await,
                TransferState::Done,
                "round {round} id {id}"
            );
        }
    }
    for folder in ["Album", "Album (2)"] {
        let root = save.join("Folders").join(folder);
        for i in 0..20 {
            let path = root.join(format!("sub{}", i % 7)).join(format!("f{i}.txt"));
            assert_eq!(
                fs::read(&path).unwrap(),
                data(3000, u8::try_from(i).unwrap()),
                "{path:?}"
            );
        }
        assert!(root.join("nested/deeper/empty too").is_dir());
    }
    assert!(!save.join("Folders/Album (3)").exists());
    drop(b);
}

/// A20: a folder transfer dropped mid-way and resumed after a restart (a new receiver and sink
/// on the same storage) lands entirely in `<name>`, not `<name> (2)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_resumed_after_a_restart_lands_where_it_started() {
    let dir = TempDir::new("a20");
    let save = dir.0.join("save");
    let group = TransferGroup {
        key: random_bytes(),
        folder: "Album".into(),
        files: 6,
        bytes: 0,
    };
    let sizes = [3000, 5000, 20 * MIB, 7000, 9000, 11_000];
    let members: Vec<(u64, [u8; 16], String, Vec<u8>)> = sizes
        .iter()
        .enumerate()
        .map(|(i, &len)| {
            let i = i as u64;
            (
                i,
                random_bytes(),
                format!("sub/f{i}.bin"),
                data(len, u8::try_from(i).unwrap()),
            )
        })
        .collect();
    let item = |id: u64, (_, key, name, bytes): &(u64, [u8; 16], String, Vec<u8>)| {
        let source: Arc<dyn Source> = Arc::new(bytes.clone());
        file_item(id, *key, name, source).in_group(group.clone())
    };

    // First attempt: the link drops while the 20 MiB member streams.
    let (a, b) = link(DirSink::new(&save), &no_delay()).await;
    b.cut_at.store(9 * MIB, Ordering::SeqCst);
    for member in &members {
        a.send(item(10 + member.0, member));
    }
    assert_eq!(
        a.seen.wait_final(12).await,
        TransferState::Failed("disconnected".into())
    );
    let done: Vec<u64> = (10..16)
        .filter(|&id| a.seen.state_of(id) == Some(TransferState::Done))
        .collect();
    let b_seen = Arc::clone(&b.seen);
    drop((a, b));
    b_seen.wait_finals(6).await;
    assert!(save.join("Folders/Album").is_dir());

    // After a restart: a fresh sink and receiver on the same storage, the rest offered again.
    let (a, b) = link(DirSink::new(&save), &no_delay()).await;
    let again: Vec<u64> = members
        .iter()
        .filter(|m| !done.contains(&(10 + m.0)))
        .map(|m| {
            a.send(item(20 + m.0, m));
            20 + m.0
        })
        .collect();
    for &id in &again {
        assert_eq!(a.seen.wait_final(id).await, TransferState::Done, "{id}");
    }
    let resumed_at = b.seen.first_offsets.lock().unwrap()[&22];
    println!(
        "A20: {} members finished before the drop, {} after; the big one resumed at {resumed_at}",
        done.len(),
        again.len()
    );
    assert!(
        resumed_at >= 8 * MIB,
        "the big member resumed at {resumed_at}"
    );
    for (_, _, name, bytes) in &members {
        assert_eq!(
            &fs::read(save.join("Folders/Album").join(name)).unwrap(),
            bytes,
            "{name}"
        );
    }
    assert!(
        !save.join("Folders/Album (2)").exists(),
        "the folder was split"
    );
}

/// A20b: a folder of small files dropped between members keeps no partial, so no resume record
/// carries its folder; after a restart the sink's own group map still sends the rest to `<name>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_dropped_between_small_members_lands_where_it_started() {
    const FILES: u64 = 400;
    let dir = TempDir::new("a20b");
    let save = dir.0.join("save");
    let group = TransferGroup {
        key: random_bytes(),
        folder: "Album".into(),
        files: FILES,
        bytes: FILES * 3000,
    };
    let members: Vec<([u8; 16], String, Vec<u8>)> = (0..FILES)
        .map(|i| {
            let bytes = data(3000, u8::try_from(i % 251).unwrap());
            (random_bytes(), format!("f{i}.bin"), bytes)
        })
        .collect();
    let item = |id: u64, (key, name, bytes): &([u8; 16], String, Vec<u8>)| {
        let source: Arc<dyn Source> = Arc::new(bytes.clone());
        file_item(id, *key, name, source).in_group(group.clone())
    };

    // Cut the link at the next chunk once a few members are done.
    let (a, b) = link(DirSink::new(&save), &no_delay()).await;
    for (i, member) in (1000..).zip(&members) {
        a.send(item(i, member));
    }
    b.seen
        .wait_event(|e| {
            matches!(
                e,
                TransferEvent::State {
                    transfer_id: 1005,
                    state: TransferState::Done,
                    ..
                }
            )
        })
        .await;
    b.cut_at.store(0, Ordering::SeqCst);
    a.seen.wait_finals(usize::try_from(FILES).unwrap()).await;
    let done: Vec<u64> = (1000..1000 + FILES)
        .filter(|&id| a.seen.state_of(id) == Some(TransferState::Done))
        .collect();
    let b_seen = Arc::clone(&b.seen);
    drop((a, b));
    b_seen.wait_incoming_finals().await;
    let kept = fs::read_dir(save.join(".parts"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "resume"))
        .count();
    assert_eq!(
        kept, 0,
        "no member kept a partial, so no record names the folder"
    );
    assert!(
        done.len() < usize::try_from(FILES / 2).unwrap(),
        "{} members finished before the drop",
        done.len()
    );

    // After a restart: a fresh sink and receiver on the same storage, the rest offered again.
    let (a, _b) = link(DirSink::new(&save), &no_delay()).await;
    let mut again = Vec::new();
    for (i, member) in (5000..).zip(&members) {
        if !done.contains(&(i - 4000)) {
            a.send(item(i, member));
            again.push(i);
        }
    }
    for &id in &again {
        assert_eq!(a.seen.wait_final(id).await, TransferState::Done, "{id}");
    }
    println!(
        "A20b: {} members finished before the drop, {} after a restart",
        done.len(),
        again.len()
    );
    for (_, name, bytes) in &members {
        assert_eq!(
            &fs::read(save.join("Folders/Album").join(name)).unwrap(),
            bytes,
            "{name}"
        );
    }
    assert!(
        !save.join("Folders/Album (2)").exists(),
        "the folder was split"
    );
}

/// A21: a folder paused mid-way from either side ends every member paused on both sides,
/// members not yet offered included (none starts afterwards), and offering it again resumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_pause_from_either_side_pauses_every_member() {
    for from_receiver in [false, true] {
        let dir = TempDir::new(if from_receiver { "a21-rx" } else { "a21-tx" });
        let save = dir.0.join("save");
        let group = TransferGroup {
            key: random_bytes(),
            folder: "Batch".into(),
            files: 31,
            bytes: 0,
        };
        // One big member streams (big enough to still be streaming when the pause lands, even
        // under load); 16 are offered ahead of it; 14 are not offered yet.
        let members: Vec<(u64, [u8; 16], Vec<u8>)> = (0..31u64)
            .map(|i| {
                let len = if i == 0 { 64 * MIB } else { 4096 };
                (i, random_bytes(), data(len, u8::try_from(i).unwrap()))
            })
            .collect();
        let item = |id: u64, (i, key, bytes): &(u64, [u8; 16], Vec<u8>)| {
            let source: Arc<dyn Source> = Arc::new(bytes.clone());
            file_item(id, *key, &format!("m{i}.bin"), source).in_group(group.clone())
        };
        let (a, b) = link(DirSink::new(&save), &no_delay()).await;
        for member in &members {
            a.send(item(100 + member.0, member));
        }
        while b.seen.chunk_bytes.load(Ordering::SeqCst) < 9 * MIB {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if from_receiver {
            b.stop_incoming_group(group.key, true).await;
        } else {
            a.sender.stop_group(group.key, true).wait().await;
        }
        for id in 100..131 {
            assert_eq!(
                a.seen.wait_final(id).await,
                TransferState::Paused,
                "sender {id}"
            );
        }
        // The stops reach the receiver behind data already queued: wait until every member it
        // accepted has ended there (no open receiver entry is left).
        let incoming = b.seen.wait_incoming_finals().await;
        assert!(
            incoming.len() < 31,
            "every member was offered: {}",
            incoming.len()
        );
        for &id in &incoming {
            assert_eq!(
                b.seen.state_of(id),
                Some(TransferState::Paused),
                "receiver {id}"
            );
        }
        assert!(
            b.seen
                .first_offsets
                .lock()
                .unwrap()
                .keys()
                .all(|&id| id == 100),
            "only the big member had started"
        );
        let paused_by_peer = (100..131).filter(|&id| a.seen.by_peer(id)).count();
        println!(
            "A21 from the {}: {} members offered before the pause, all 31 paused; {paused_by_peer} by the peer on the sender",
            if from_receiver { "receiver" } else { "sender" },
            incoming.len()
        );

        // Offering the folder again resumes it.
        for member in &members {
            a.send(item(200 + member.0, member));
        }
        for id in 200..231 {
            assert_eq!(a.seen.wait_final(id).await, TransferState::Done, "{id}");
        }
        assert!(
            b.seen.first_offsets.lock().unwrap()[&200] >= 8 * MIB,
            "the big member resumed"
        );
        for (i, _, bytes) in &members {
            assert_eq!(
                &fs::read(save.join(format!("Folders/Batch/m{i}.bin"))).unwrap(),
                bytes
            );
        }
    }
}

/// A23: the receiver pauses a file and asks to resume it: the sender offers it again and it
/// continues from the last whole piece. It asks to cancel a paused one: its partial and record
/// are gone at once and the sender hears it. A request for a job the sender no longer has gets a
/// reason back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_receiver_can_ask_to_resume_or_cancel_and_hears_why_not() {
    let dir = TempDir::new("a23");
    let sink = DirSink::new(&dir.0.join("save"));
    let bytes = data(64 * MIB, 8);
    let (_, source) = source_file(&dir, "film.mkv", &bytes);
    let (a, b) = link(sink.clone(), &no_delay()).await;
    let asked = |want: AskAction| move |e: &TransferEvent| matches!(e, TransferEvent::Asked { action, .. } if *action == want);

    // Pause from the receiver, then ask to resume; the sender's "platform" offers it again.
    let key = random_bytes::<16>();
    a.send(file_item(1, key, "film.mkv", Arc::clone(&source)));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < 9 * MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    b.stop_incoming(1, true).await;
    assert_eq!(a.seen.wait_final(1).await, TransferState::Paused);
    b.ask(key, AskAction::Resume).await;
    let TransferEvent::Asked { key: asked_key, .. } =
        a.seen.wait_event(asked(AskAction::Resume)).await
    else {
        unreachable!()
    };
    assert_eq!(asked_key, key);
    a.send(file_item(2, key, "film.mkv", Arc::clone(&source)));
    assert_eq!(a.seen.wait_final(2).await, TransferState::Done);
    let resumed_at = b.seen.first_offsets.lock().unwrap()[&2];
    assert!(
        resumed_at >= 8 * MIB && resumed_at % PIECE_BYTES == 0,
        "{resumed_at}"
    );
    assert_eq!(fs::read(dir.0.join("save/Videos/film.mkv")).unwrap(), bytes);

    // Pause, then ask to cancel: the partial and its record go at once.
    let key = random_bytes::<16>();
    let mark = b.seen.chunk_bytes.load(Ordering::SeqCst);
    a.send(file_item(3, key, "film2.mkv", Arc::clone(&source)));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < mark + 9 * MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    b.stop_incoming(3, true).await;
    assert_eq!(a.seen.wait_final(3).await, TransferState::Paused);
    assert!(sink.partial_len(&key).is_some());
    b.ask(key, AskAction::Cancel).await;
    a.seen.wait_event(asked(AskAction::Cancel)).await;
    let (partial, record) = sink.paths(&key);
    assert!(
        !partial.exists() && !record.exists(),
        "the partial and its record are gone"
    );

    // A request for a job the sender no longer holds gets a reason, not silence.
    let gone = random_bytes::<16>();
    b.ask(gone, AskAction::Retry).await;
    a.seen.wait_event(asked(AskAction::Retry)).await;
    a.sender
        .unavailable(gone, false, "the PC no longer has this file");
    let answer = b
        .seen
        .wait_event(|e| matches!(e, TransferEvent::Unavailable { .. }))
        .await;
    println!("A23: resumed at {resumed_at}; cancel removed the partial; answer {answer:?}");
    assert_eq!(
        answer,
        TransferEvent::Unavailable {
            key: gone,
            whole_group: false,
            reason: "the PC no longer has this file".into()
        }
    );
}

/// A27: the receiver asks twice in a row to resume a paused file, and the sending platform offers
/// the file again on every `Asked` it gets: exactly one offer goes out, and the file completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_resume_asks_in_a_row_bring_one_offer() {
    let dir = TempDir::new("a27");
    let sink = DirSink::new(&dir.0.join("save"));
    let bytes = data(64 * MIB, 8);
    let (_, source) = source_file(&dir, "film.mkv", &bytes);
    let (a, b) = link(sink, &no_delay()).await;
    let key = random_bytes::<16>();
    a.send(file_item(1, key, "film.mkv", Arc::clone(&source)));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < 9 * MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    b.stop_incoming(1, true).await;
    assert_eq!(a.seen.wait_final(1).await, TransferState::Paused);
    b.ask(key, AskAction::Resume).await;
    b.ask(key, AskAction::Resume).await;
    let asked = || {
        a.seen
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, TransferEvent::Asked { .. }))
            .count()
    };
    let mut offered = 0;
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        while offered < asked() {
            offered += 1;
            a.send(file_item(
                1 + offered as u64,
                key,
                "film.mkv",
                Arc::clone(&source),
            ));
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    println!("A27: two asks, {offered} offer(s)");
    assert_eq!(offered, 1, "a repeated ask brought another offer");
    assert_eq!(a.seen.wait_final(2).await, TransferState::Done);
    assert_eq!(fs::read(dir.0.join("save/Videos/film.mkv")).unwrap(), bytes);
}

/// A29: the sender honours a cancel ask for a file it holds but has not offered yet: that
/// transfer ends cancelled by the peer, it is never offered, and the rest are unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_ask_ends_a_queued_file_that_is_then_never_offered() {
    let sink = MemSink {
        discard: true,
        ..MemSink::default()
    };
    let (a, b) = link(sink, &no_delay()).await;
    let big: Arc<dyn Source> = Arc::new(data(64 * MIB, 3));
    a.send(file_item(1, random_bytes(), "big.bin", big));
    // 16 are offered behind the big file; the last ones wait in the sender's queue.
    let keys: Vec<[u8; 16]> = (0..20).map(|_| random_bytes()).collect();
    for (id, key) in (10..).zip(&keys) {
        let small: Arc<dyn Source> = Arc::new(data(1000, 4));
        a.send(file_item(id, *key, &format!("s{id}.bin"), small));
    }
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    b.ask(keys[19], AskAction::Cancel).await;
    a.seen
        .wait_event(|e| {
            matches!(
                e,
                TransferEvent::Asked {
                    action: AskAction::Cancel,
                    ..
                }
            )
        })
        .await;
    assert_eq!(a.seen.wait_final(29).await, TransferState::Cancelled);
    assert!(a.seen.by_peer(29));
    for id in std::iter::once(1).chain(10..29) {
        assert_eq!(a.seen.wait_final(id).await, TransferState::Done, "{id}");
    }
    let offered_29 = b.seen.marks.lock().unwrap().contains_key("offer in 29");
    println!("A29: the cancelled file was offered: {offered_29}");
    assert!(!offered_29, "the cancelled file was offered");
}

/// A31 (Decision 22): a file is committed but its result is lost to a dropped link; offered
/// again after a reconnect, it is answered as already received: no byte crosses the wire, no
/// second copy appears, and both sides end `Done`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_whose_result_was_lost_is_not_received_twice() {
    let dir = TempDir::new("a31");
    let save = dir.0.join("save");
    let bytes = data(6 * MIB, 9);
    let (_, source) = source_file(&dir, "notes.bin", &bytes);
    let key = random_bytes::<16>();
    let (a, b) = link(DirSink::new(&save), &no_delay()).await;
    a.cut_before_result.store(true, Ordering::SeqCst);
    a.send(file_item(1, key, "notes.bin", Arc::clone(&source)));
    assert_eq!(
        a.seen.wait_final(1).await,
        TransferState::Failed("disconnected".into())
    );
    assert_eq!(b.seen.wait_final(1).await, TransferState::Done, "it landed");
    drop((a, b));

    // After a reconnect (a fresh sink on the same storage) the sender offers it again.
    let (a, b) = link(DirSink::new(&save), &no_delay()).await;
    a.send(file_item(2, key, "notes.bin", source));
    assert_eq!(a.seen.wait_final(2).await, TransferState::Done);
    assert!(a.seen.by_peer(2));
    assert_eq!(b.seen.wait_final(2).await, TransferState::Done);
    let sent = b.seen.chunk_bytes.load(Ordering::SeqCst);
    let saved: Vec<_> = fs::read_dir(&save)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name())
        .collect();
    let partials = fs::read_dir(save.join(".parts"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "part"))
        .count();
    println!("A31: the second offer sent {sent} bytes; saved {saved:?}; {partials} partials");
    assert_eq!(sent, 0, "bytes crossed the wire again");
    assert_eq!(saved, ["notes.bin"], "a second copy appeared");
    assert_eq!(partials, 0, "the second offer opened a partial");
    assert_eq!(fs::read(save.join("notes.bin")).unwrap(), bytes);
}

/// A24: a sink's refusal reaches the sender exactly as the sink wrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sink_refusal_reaches_the_sender_verbatim() {
    let sink = MemSink {
        refuse_with: Some("Phone storage is full".into()),
        ..MemSink::default()
    };
    let (a, _b) = link(sink, &no_delay()).await;
    let source: Arc<dyn Source> = Arc::new(data(1000, 1));
    a.send(file_item(1, random_bytes(), "a.bin", source));
    let state = a.seen.wait_final(1).await;
    println!("A24: the sender ended with {state:?}");
    assert_eq!(state, TransferState::Failed("Phone storage is full".into()));
    assert!(a.seen.by_peer(1));
}

/// A14: commits that take 5 ms each run while the stream goes on; every file gets exactly one
/// result, and a failed commit fails that file alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_commits_do_not_stall_the_stream() {
    /// Send a folder of `files` 4 KiB files to `sink` and return how long until every one ended.
    async fn run(sink: MemSink, files: u64) -> (Duration, Side, Side) {
        let (a, b) = link(sink, &no_delay()).await;
        let group = TransferGroup {
            key: random_bytes(),
            folder: "Many".into(),
            files,
            bytes: files * 4096,
        };
        let started = Instant::now();
        for item in folder_items(1, &group, files, 4096) {
            a.send(item);
        }
        a.seen
            .wait_finals(usize::try_from(files + 3).unwrap())
            .await;
        (started.elapsed(), a, b)
    }
    const FILES: u64 = 2000;
    const BASELINE_FILES: u64 = 200;
    // The sequential cost of a 5 ms commit, measured now under whatever load this run has: the
    // same sink with every commit run on the receiver's thread, one after another.
    let sequential = MemSink {
        commit_delay: Duration::from_millis(5),
        commit_inline: true,
        ..MemSink::default()
    };
    let (baseline, ..) = run(sequential, BASELINE_FILES).await;
    let sequential_estimate = baseline * u32::try_from(FILES / BASELINE_FILES).unwrap();
    // And what the folder costs with commits that take no time: the rest is the commits' share.
    let (plain, ..) = run(MemSink::default(), FILES).await;

    let sink = MemSink {
        commit_delay: Duration::from_millis(5),
        fail_commit_of: Some("f999.txt".into()),
        ..MemSink::default()
    };
    let log = Arc::clone(&sink.log);
    let (took, a, b) = run(sink, FILES).await;
    let failed: Vec<u64> = (1..4 + FILES)
        .filter(|&id| a.seen.state_of(id) != Some(TransferState::Done))
        .collect();
    let most = log.most_commits_running.load(Ordering::SeqCst);
    let (added, sequential_added) = (
        took.saturating_sub(plain),
        sequential_estimate.saturating_sub(plain),
    );
    println!(
        "A14: {FILES} files with a 5 ms commit took {took:?} against {sequential_estimate:?} \
         sequential ({BASELINE_FILES} measured in {baseline:?}) and {plain:?} with instant commits; \
         at most {most} commits ran at once"
    );
    assert!(
        added * 3 < sequential_added,
        "the commits added {added:?}, not under a third of the {sequential_added:?} they add one \
         after another"
    );
    assert!((4..=8).contains(&most), "{most} commits ran at once");
    // f999, the 1,000th file, is transfer 1 + 999.
    assert_eq!(failed, [1 + 999], "only file 1,000 (f999) fails");
    assert_eq!(
        b.seen.state_of(1 + 999),
        Some(TransferState::Failed("i/o error".into()))
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let results = a.seen.results.lock().unwrap();
    assert_eq!(results.len(), usize::try_from(FILES + 3).unwrap());
    assert!(
        results.values().all(|&n| n == 1),
        "exactly one result per transfer"
    );
}

// ---------------------------------------------------------------------------------------------
// Interactive latency and throughput

/// A11: a key on the interactive lane reaches the peer within 50 ms while 256 MiB stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_overtake_a_256_mib_transfer() {
    let sink = MemSink {
        discard: true,
        ..MemSink::default()
    };
    let (a, mut b) = link(sink, &no_delay()).await;
    let idle = KeyProbe::start(&a, &mut b)
        .run_for(Duration::from_millis(300), &mut b)
        .await;
    let source: Arc<dyn Source> = Arc::new(data(256 * MIB, 4));
    a.send(file_item(1, random_bytes(), "big.bin", source));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) < 16 * MIB {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let mut took = Vec::new();
    while a.seen.state_of(1).is_none() && took.len() < 20 {
        let sent = Instant::now();
        a.hi.send(ControlFrame::KeyEvent(KeyEventFrame {
            text: "a".into(),
            virtual_key: 0,
            is_down: true,
        }))
        .await
        .unwrap();
        let arrived = tokio::time::timeout(Duration::from_secs(5), b.keys.recv())
            .await
            .unwrap()
            .unwrap();
        took.push(arrived - sent);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let streamed = b.seen.chunk_bytes.load(Ordering::SeqCst);
    let (worst, bound) = (
        took.iter().max().copied().unwrap_or_default(),
        key_bound(&idle),
    );
    println!(
        "A11: {} keys during the transfer (at {streamed} bytes), p90 {:?}, worst {worst:?}, \
         against {bound:?}",
        took.len(),
        p90(&took)
    );
    assert!(
        took.len() >= 3,
        "the transfer ended before enough keys were sent"
    );
    assert!(p90(&took) < bound, "keys took {:?}", p90(&took));
    assert_eq!(a.seen.wait_final(1).await, TransferState::Done);
    b.closed.close();
}

/// A30 (Decision 21): a receiver whose every write takes 100 ms paces the sender instead of
/// filling its queue, so keys still arrive within 50 ms while a 48 MiB file streams; once the
/// disk is fast again the file completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_disk_paces_the_sender_and_keys_keep_flowing() {
    let sink = MemSink {
        discard: true,
        write_delay_us: Arc::new(AtomicU64::new(100_000)),
        ..MemSink::default()
    };
    let (slow, log) = (Arc::clone(&sink.write_delay_us), Arc::clone(&sink.log));
    let (a, mut b) = link(sink, &no_delay()).await;
    let idle = KeyProbe::start(&a, &mut b)
        .run_for(Duration::from_millis(300), &mut b)
        .await;
    let source: Arc<dyn Source> = Arc::new(data(48 * MIB, 7));
    a.send(file_item(1, random_bytes(), "big.bin", source));
    while b.seen.chunk_bytes.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Three seconds of keys, 20 ms apart, against about 10 writes a second.
    let mut took = Vec::new();
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        let sent = Instant::now();
        a.hi.send(ControlFrame::KeyEvent(KeyEventFrame {
            text: "a".into(),
            virtual_key: 0,
            is_down: true,
        }))
        .await
        .unwrap();
        let arrived = tokio::time::timeout(Duration::from_secs(20), b.keys.recv())
            .await
            .unwrap()
            .unwrap();
        took.push(arrived - sent);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let arrived = b.seen.chunk_bytes.load(Ordering::SeqCst);
    let written = log.bytes.load(Ordering::SeqCst);
    let (worst, bound) = (
        took.iter().max().copied().unwrap_or_default(),
        key_bound(&idle),
    );
    println!(
        "A30: {} keys while the disk took 100 ms per write, p90 {:?}, worst {worst:?}, against \
         {bound:?}; {arrived} bytes arrived and {written} written",
        took.len(),
        p90(&took)
    );
    assert!(p90(&took) < bound, "keys took {:?}", p90(&took));
    assert!(
        arrived - written <= CREDIT_WINDOW,
        "{} bytes queued beyond the disk",
        arrived - written
    );
    slow.store(0, Ordering::SeqCst);
    assert_eq!(a.seen.wait_final(1).await, TransferState::Done);
    assert_eq!(log.bytes.load(Ordering::SeqCst), 48 * MIB);
    b.closed.close();
}

/// A30b (final review, finding 1): the sending side pauses one pipelined file after another
/// while the receiver's disk is slower than the link. Each paused file's chunks still wait in
/// the receiver's queue (of exactly `RECEIVE_QUEUE_FRAMES`), so the next file may not send a
/// fresh window on top of them: keys keep arriving, and every file completes once resumed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pauses_on_the_sending_side_never_overfill_a_slow_receiver() {
    const PAUSES: u64 = 3;
    let sink = MemSink {
        discard: true,
        // About 8 MB/s, far below the link: the receiver paces the sender.
        write_delay_us: Arc::new(AtomicU64::new(2_000)),
        ..MemSink::default()
    };
    let delay = Arc::clone(&sink.write_delay_us);
    let (a, mut b) = link(sink, &no_delay()).await;
    let idle = KeyProbe::start(&a, &mut b)
        .run_for(Duration::from_millis(300), &mut b)
        .await;
    let source: Arc<dyn Source> = Arc::new(data(24 * MIB, 8));
    let keys: Vec<[u8; 16]> = (0..=PAUSES).map(|_| random_bytes()).collect();
    for (id, key) in (1..).zip(&keys) {
        a.send(file_item(id, *key, "f.bin", Arc::clone(&source)));
    }
    let probe = KeyProbe::start(&a, &mut b);
    for id in 1..=PAUSES {
        let deadline = Instant::now() + Duration::from_secs(60);
        while b
            .seen
            .bytes_by_id
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .unwrap_or(0)
            < 4 * MIB
        {
            assert!(Instant::now() < deadline, "file {id} never streamed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        a.sender.stop(id, true).wait().await;
        assert_eq!(a.seen.wait_final(id).await, TransferState::Paused);
    }
    // The next file streams after the last pause: its window lands behind the paused one's.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let during = probe.stop(&mut b).await;
    // Resume them with the disk fast again: every file completes.
    delay.store(0, Ordering::SeqCst);
    for (id, key) in (1..=PAUSES).zip(&keys) {
        a.send(file_item(100 + id, *key, "f.bin", Arc::clone(&source)));
    }
    for id in std::iter::once(PAUSES + 1).chain(101..=100 + PAUSES) {
        assert_eq!(a.seen.wait_final(id).await, TransferState::Done, "{id}");
    }
    let bound = key_bound(&idle);
    println!(
        "A30b: {PAUSES} pauses in a row; {} keys meanwhile, p90 {:?} (worst {:?}) against {bound:?}",
        during.len(),
        p90(&during),
        during.iter().max().copied().unwrap_or_default()
    );
    assert!(p90(&during) < bound, "keys waited behind file data");
    assert!(during.len() >= 20, "too few keys");
    b.closed.close();
}

/// A13: the throughput of the real engine for a 1 GiB file from disk over loopback mTLS, with
/// hashing on both ends, to compare with later changes. Set `SYNK_XFER_DIR` to a scratch folder.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark: needs SYNK_XFER_DIR and about 2 GiB of scratch space"]
async fn throughput_of_a_1_gib_file_over_loopback() {
    let dir = PathBuf::from(std::env::var("SYNK_XFER_DIR").unwrap());
    let src = dir.join("src-1g.bin");
    if fs::metadata(&src).map_or(true, |m| m.len() != 1 << 30) {
        let mut file = File::create(&src).unwrap();
        for i in 0..1024u32 {
            file.write_all(&data(MIB, u8::try_from(i % 256).unwrap()))
                .unwrap();
        }
    }
    for write in [false, true] {
        for rep in 0..3 {
            let save = dir.join("v3-save");
            let _ = fs::remove_dir_all(&save);
            let source: Arc<dyn Source> =
                Arc::new(FileSource::new(File::open(&src).unwrap()).unwrap());
            let size = source.size();
            let started = Instant::now();
            let (a, b) = if write {
                link(DirSink::new(&save), &no_delay()).await
            } else {
                let sink = MemSink {
                    discard: true,
                    ..MemSink::default()
                };
                link(sink, &no_delay()).await
            };
            let started_link = Instant::now();
            a.send(file_item(1, random_bytes(), "big.bin", source));
            assert_eq!(a.seen.wait_final(1).await, TransferState::Done);
            let secs = started_link.elapsed().as_secs_f64();
            #[expect(clippy::cast_precision_loss, reason = "a printed rate")]
            let rate = size as f64 / secs / 1e6;
            println!(
                "A13 v3 write={write} rep={rep}: {rate:.1} MB/s ({secs:.2} s, setup {:?})",
                started_link - started
            );
            a.closed.close();
            b.closed.close();
        }
    }
    let _ = fs::remove_dir_all(dir.join("v3-save"));
}

/// A17: resuming a 1 GiB partial over loopback, in a release build: how long each side takes to
/// re-hash its prefix (the receiver its partial, the sender its source), on every core. The files
/// were just written, so both reads come from the page cache. Set `SYNK_XFER_DIR`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark: needs SYNK_XFER_DIR and about 2 GiB of scratch space"]
async fn rehash_time_for_a_1_gib_resume() {
    let dir = PathBuf::from(std::env::var("SYNK_XFER_DIR").unwrap());
    let save = dir.join("a17-save");
    let _ = fs::remove_dir_all(&save);
    let sink = DirSink::new(&save);
    let key = random_bytes::<16>();
    let size = (1 << 30) + 4 * MIB + 17;
    let src = dir.join("a17-src.bin");
    {
        let mut out = File::create(&src).unwrap();
        let block = data(MIB, 9);
        for _ in 0..1028 {
            out.write_all(&block).unwrap();
        }
        out.write_all(&block[..17]).unwrap();
        out.sync_all().unwrap();
    }
    // The receiver kept the first 1 GiB from an earlier attempt.
    let (partial, record) = sink.paths(&key);
    {
        let mut out = File::create(&partial).unwrap();
        let block = data(MIB, 9);
        for _ in 0..1024 {
            out.write_all(&block).unwrap();
        }
        out.sync_all().unwrap();
    }
    let placement = synk_core::transfer::Placement::single(
        "big.bin",
        synk_core::transfer::PlacementPolicy::ByCategory,
    );
    let offered = IncomingFile {
        transfer_id: 1,
        kind: TransferKind::File,
        to_clipboard: false,
        file_key: key,
        placement: &placement,
        size,
        mtime_ms: 0,
        group: None,
    };
    fs::write(
        &record,
        ResumeRecord::new(&offered, partial.to_string_lossy()).encode(),
    )
    .unwrap();

    let source: Arc<dyn Source> = Arc::new(FileSource::new(File::open(&src).unwrap()).unwrap());
    let (a, b) = link(sink, &no_delay()).await;
    a.send(file_item(1, key, "big.bin", source));
    assert_eq!(a.seen.wait_final(1).await, TransferState::Done);
    let first = b.seen.first_offsets.lock().unwrap()[&1];
    let sent = b.seen.chunk_bytes.load(Ordering::SeqCst);
    let receiver = b.seen.between("offer in", "accept out");
    let sender =
        b.seen.marks.lock().unwrap()["chunk in"] - a.seen.marks.lock().unwrap()["accept in"];
    println!(
        "A17: resumed at {first} (256 pieces), sent {sent} bytes; receiver re-hash {receiver:?}, \
         sender re-hash until its first chunk arrived {sender:?}"
    );
    assert_eq!(first, 1 << 30);
    assert_eq!(sent, size - (1 << 30));
    assert_eq!(fs::read(save.join("big.bin")).unwrap().len() as u64, size);
    a.closed.close();
    b.closed.close();
    let _ = fs::remove_dir_all(&save);
    let _ = fs::remove_file(&src);
}

/// A19: while the receiver re-hashes a 2 GiB partial for a pipelined resume offer behind a file
/// that is streaming, the receiver goes on writing the streaming file and keys on the interactive
/// lane still arrive within 50 ms. Both files and the partial live in memory and the receiver
/// discards what it writes, so the test needs no disk and measures the re-hash, not a disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_keep_flowing_while_a_resume_is_re_hashed() {
    const HELD: u64 = 2 << 30;
    let key = random_bytes::<16>();
    let size = HELD + 4 * MIB + 17;
    let sink = MemSink {
        discard: true,
        held_zeros: Some((key, HELD)),
        ..MemSink::default()
    };
    let log = Arc::clone(&sink.log);
    let (a, mut b) = link(sink, &no_delay()).await;
    let streaming: Arc<dyn Source> = Arc::new(data(256 * MIB, 6));
    a.send(file_item(1, random_bytes(), "first.bin", streaming));
    a.send(file_item(2, key, "big.bin", Arc::new(Zeros(size))));

    let mut sent = Vec::new();
    let mut arrived = Vec::new();
    let mut written = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    while a.seen.state_of(2).is_none() {
        assert!(Instant::now() < deadline, "the resumed file never ended");
        written.push((Instant::now(), log.bytes.load(Ordering::SeqCst)));
        sent.push(Instant::now());
        a.hi.send(ControlFrame::KeyEvent(KeyEventFrame {
            text: "a".into(),
            virtual_key: 0,
            is_down: true,
        }))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        while let Ok(at) = b.keys.try_recv() {
            arrived.push(at);
        }
    }
    while arrived.len() < sent.len() {
        let at = tokio::time::timeout(Duration::from_secs(1), b.keys.recv())
            .await
            .unwrap()
            .unwrap();
        arrived.push(at);
    }
    assert_eq!(a.seen.wait_final(1).await, TransferState::Done);
    assert_eq!(a.seen.wait_final(2).await, TransferState::Done);
    assert_eq!(
        b.seen.first_offsets.lock().unwrap()[&2],
        HELD,
        "resumed after 2 GiB"
    );

    let (from, to) = {
        let marks = b.seen.marks.lock().unwrap();
        (marks["offer in 2"], marks["accept out 2"])
    };
    let during: Vec<Duration> = sent
        .iter()
        .zip(&arrived)
        .filter(|(at, _)| (from..to).contains(*at))
        .map(|(at, got)| *got - *at)
        .collect();
    let worst = during.iter().max().copied().unwrap_or_default();
    let written_during: Vec<u64> = written
        .iter()
        .filter(|(at, _)| (from..to).contains(at))
        .map(|&(_, bytes)| bytes)
        .collect();
    let progress = written_during.last().unwrap_or(&0) - written_during.first().unwrap_or(&0);
    println!(
        "A19: re-hash of 2 GiB took {:?}; the receiver wrote {progress} bytes of the streaming \
         file meanwhile; {} keys sent meanwhile, worst {worst:?}",
        to - from,
        during.len()
    );
    assert!(
        progress > 0,
        "the receiver stopped writing during the re-hash"
    );
    assert!(during.len() >= 5, "too few keys during the re-hash");
    assert!(worst < Duration::from_millis(50), "a key took {worst:?}");
}
