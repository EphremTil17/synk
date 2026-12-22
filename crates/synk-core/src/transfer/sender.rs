//! The sending side: one task per session that offers files ahead (up to `MAX_OFFERS_AHEAD`),
//! streams one at a time in offer order, and resumes from a verified prefix.

use std::collections::{HashMap, VecDeque};
use std::future::{pending, Future};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tracing::debug;

use super::hash::{hash_prefix, prefix_fingerprint, read_exact_at, resumable, PieceHasher};
use super::{
    piece_count, OnEvent, RateMeter, Source, TransferEvent, TransferState, CREDIT_WINDOW,
    MAX_OFFERS_AHEAD, PIECE_BYTES, PROGRESS_EVERY, STOP_PASSED,
};
use crate::protocol::{
    AskAction, ChunkData, ControlFrame, TransferGroup, TransferKind, MAX_RESULT_REASON_BYTES,
    TRANSFER_CHUNK_BYTES,
};
use crate::session::BulkItem;

/// Bytes read (and hashed) per blocking read: a whole number of chunks, dividing a piece.
const BLOCK_BYTES: usize = 64 * TRANSFER_CHUNK_BYTES;
/// Blocks kept for reuse.
const SPARE_BLOCKS: usize = 4;
/// Peer frames of each kind (answers, asks) waiting for the sender task. The task never waits on
/// the bulk lane while frames wait, so a well-behaved peer stays far below it: it owes an accept,
/// a verdict, a stop or a few credits per transfer, with 16 offered ahead, and asks only when its
/// user does.
const PEER_QUEUE: usize = 1024;
/// How long a resume or retry ask the platform has not answered (by sending the file again or
/// with `unavailable`) holds back repeats of it.
const ASK_SETTLES_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);
/// The longest name plus folder name an offer may carry (the offer frame is capped at 4 KiB).
const MAX_OFFER_TEXT: usize = 3500;

/// One file, directory or clipboard image to send.
pub struct OutgoingFile {
    /// Chosen by the platform; unique among this side's transfers.
    pub transfer_id: u64,
    pub kind: TransferKind,
    /// Ask the receiver to also put it on its clipboard (`to_clipboard`).
    pub to_clipboard: bool,
    /// Stable for this file across resumes and restarts: keep it with the job.
    pub file_key: [u8; 16],
    /// The file name, or for a folder member its `/`-separated path inside the folder.
    pub name: String,
    pub size: u64,
    /// Milliseconds since the Unix epoch; 0 when unknown.
    pub mtime_ms: u64,
    /// `None` for a directory.
    pub source: Option<Arc<dyn Source>>,
    pub group: Option<TransferGroup>,
}

impl OutgoingFile {
    /// A file or clipboard image, with its size and modified time from `source`.
    pub fn file(
        transfer_id: u64,
        kind: TransferKind,
        file_key: [u8; 16],
        name: impl Into<String>,
        source: Arc<dyn Source>,
    ) -> Self {
        Self {
            transfer_id,
            kind,
            to_clipboard: false,
            file_key,
            name: name.into(),
            size: source.size(),
            mtime_ms: source.mtime_ms(),
            source: Some(source),
            group: None,
        }
    }

    /// A directory of a folder transfer (`relpath` inside the folder; empty for the folder
    /// itself). Offer each directory after the files and directories inside it, so the
    /// receiver sets its modified time last; directories carry no data and need `in_group`.
    pub fn directory(
        transfer_id: u64,
        file_key: [u8; 16],
        relpath: impl Into<String>,
        mtime_ms: u64,
    ) -> Self {
        Self {
            transfer_id,
            kind: TransferKind::Directory,
            to_clipboard: false,
            file_key,
            name: relpath.into(),
            size: 0,
            mtime_ms,
            source: None,
            group: None,
        }
    }

    /// Mark this file as a single image shared from another app, which the receiver also puts
    /// on its clipboard. Keep the mark with the job, so every resume and retry carries it.
    #[must_use]
    pub const fn to_clipboard(mut self) -> Self {
        self.to_clipboard = true;
        self
    }

    /// Make this a member of the folder transfer `group`.
    #[must_use]
    pub fn in_group(mut self, group: TransferGroup) -> Self {
        self.group = Some(group);
        self
    }

    fn group_key(&self) -> Option<[u8; 16]> {
        self.group.as_ref().map(|g| g.key)
    }
}

enum Target {
    One(u64),
    Group([u8; 16]),
    /// Every transfer of the file with this `file_key`.
    File([u8; 16]),
}

enum Command {
    Send(OutgoingFile),
    Unavailable {
        key: [u8; 16],
        whole_group: bool,
        reason: String,
    },
    Stop {
        target: Target,
        keep: bool,
        ack: oneshot::Sender<()>,
    },
    /// The peer sent more frames than it can owe: end the task.
    Overflow,
}

/// Resolves once a stop has been carried out: any `TransferStop` is on the bulk lane, behind
/// every frame already queued for that transfer.
pub struct Stopped(oneshot::Receiver<()>);

impl Stopped {
    pub async fn wait(self) {
        let _ = self.0.await;
    }
}

/// The handle on a session's sending task. Cheap to clone.
///
/// The task ends when every handle is dropped or the session's bulk lane closes, and every
/// transfer it still had then fails with "disconnected" (or, when the peer overflowed a lane of
/// `handle`, with "the other device sent too many transfer frames"; `send` then returns false).
#[derive(Clone)]
pub struct TransferSender {
    commands: mpsc::UnboundedSender<Command>,
    /// The peer's frames, in the order they came (a stop before the ask that follows it).
    peer: mpsc::UnboundedSender<ControlFrame>,
    waiting: Arc<PeerBacklog>,
}

/// Peer frames queued for the task, counted by kind: answers about this side's transfers
/// (`TransferAccept`, `TransferResult`, `TransferStop`, `TransferCredit`) and asks, each held to
/// `PEER_QUEUE`, so a flood of asks can never crowd out an answer.
#[derive(Default)]
struct PeerBacklog {
    answers: AtomicUsize,
    asks: AtomicUsize,
}

impl PeerBacklog {
    const fn of(&self, frame: &ControlFrame) -> &AtomicUsize {
        if matches!(frame, ControlFrame::TransferAsk { .. }) {
            &self.asks
        } else {
            &self.answers
        }
    }
}

/// What the sending task receives.
struct Inbox {
    commands: mpsc::UnboundedReceiver<Command>,
    peer: mpsc::UnboundedReceiver<ControlFrame>,
    waiting: Arc<PeerBacklog>,
}

impl TransferSender {
    /// Start the sending task on the current tokio runtime, writing to the session's `bulk` lane.
    pub fn start(bulk: mpsc::Sender<BulkItem>, events: OnEvent) -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (peer, peer_rx) = mpsc::unbounded_channel();
        let waiting = Arc::<PeerBacklog>::default();
        let inbox = Inbox {
            commands: command_rx,
            peer: peer_rx,
            waiting: Arc::clone(&waiting),
        };
        tokio::spawn(run(inbox, bulk, events));
        Self {
            commands,
            peer,
            waiting,
        }
    }

    /// Queue `item`. Files go out in the order they were queued. False when the task has ended.
    pub fn send(&self, item: OutgoingFile) -> bool {
        self.commands.send(Command::Send(item)).is_ok()
    }

    /// Stop transfer `transfer_id`: a pause when `keep` (the receiver keeps its partial), else a
    /// cancel. Ends as `Paused` or `Cancelled`. A transfer whose data is all sent waits for its
    /// verdict instead.
    pub fn stop(&self, transfer_id: u64, keep: bool) -> Stopped {
        self.stop_target(Target::One(transfer_id), keep)
    }

    /// `stop` every member of the folder transfer `group_key`: streaming, offered and not yet
    /// offered. A stop the receiver sends for any member of a folder does the same.
    pub fn stop_group(&self, group_key: [u8; 16], keep: bool) -> Stopped {
        self.stop_target(Target::Group(group_key), keep)
    }

    fn stop_target(&self, target: Target, keep: bool) -> Stopped {
        let (ack, done) = oneshot::channel();
        let _ = self.commands.send(Command::Stop { target, keep, ack });
        Stopped(done)
    }

    /// Answer a receiver's request (`TransferEvent::Asked`) that this side cannot do, because it
    /// no longer holds that job: the receiver gets `TransferEvent::Unavailable` with `reason`.
    pub fn unavailable(&self, key: [u8; 16], whole_group: bool, reason: &str) {
        let _ = self.commands.send(Command::Unavailable {
            key,
            whole_group,
            reason: reason.to_owned(),
        });
    }

    /// Feed a frame from the peer that `for_sender` accepts (`TransferAccept`, `TransferResult`,
    /// `TransferStop`, `TransferCredit`, `TransferAsk`); anything else is ignored. Frames are
    /// handled in the order they come. Never blocks and never drops a frame: a well-behaved peer
    /// cannot have `PEER_QUEUE` of a kind waiting, and a peer that does has broken the protocol,
    /// so the sending task ends and every transfer it had fails ("the other device sent too many
    /// transfer frames") rather than one of them waiting forever for a lost answer.
    pub fn handle(&self, frame: ControlFrame) {
        if !super::for_sender(&frame) {
            return;
        }
        let count = self.waiting.of(&frame);
        if count.fetch_add(1, Ordering::AcqRel) >= PEER_QUEUE {
            count.fetch_sub(1, Ordering::AcqRel);
            let _ = self.commands.send(Command::Overflow);
        } else if self.peer.send(frame).is_err() {
            count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

enum StreamError {
    Closed,
    Source(io::Error),
}

type StreamFuture = Pin<Box<dyn Future<Output = Result<(), StreamError>> + Send>>;

struct Offered {
    item: OutgoingFile,
    accept: Option<(u64, [u8; 32])>,
}

/// A transfer the sender forgot, with its folder's group key.
struct Forgotten(Option<[u8; 16]>);

struct Current {
    transfer_id: u64,
    file_key: [u8; 16],
    group_key: Option<[u8; 16]>,
    stream: StreamFuture,
}

/// Transfers waiting for an answer that carries no data: id, file key and group key.
type Waiting = Vec<(u64, [u8; 16], Option<[u8; 16]>)>;

struct Engine {
    bulk: mpsc::Sender<BulkItem>,
    events: OnEvent,
    /// Frames for the bulk lane, sent as it has room while the task goes on serving the peer, in
    /// order; a stop's acknowledgement rides with its last frame.
    outbox: VecDeque<(ControlFrame, Option<oneshot::Sender<()>>)>,
    /// Not offered yet.
    queue: VecDeque<OutgoingFile>,
    /// Files offered and not streamed yet, in offer order.
    offered: VecDeque<Offered>,
    /// Directories offered, awaiting their result.
    directories: Waiting,
    current: Option<Current>,
    /// Files whose data is all sent, awaiting the verdict.
    verdicts: Waiting,
    /// Resume and retry asks raised as `TransferEvent::Asked` that the platform has not answered
    /// yet, with when they came.
    asked: VecDeque<([u8; 16], bool, Instant)>,
    /// Held by the prefix re-hash that runs, so a stopped stream's re-hash ends before the next
    /// one starts.
    rehash_turn: Arc<Mutex<()>>,
    credit: Arc<Credit>,
}

/// Why the sending task ended.
#[derive(Debug)]
enum Ended {
    SessionClosed,
    HandlesDropped,
    PeerOverflow,
}

async fn run(mut inbox: Inbox, bulk: mpsc::Sender<BulkItem>, events: OnEvent) {
    let mut engine = Engine {
        bulk,
        events,
        outbox: VecDeque::new(),
        queue: VecDeque::new(),
        offered: VecDeque::new(),
        directories: Vec::new(),
        current: None,
        verdicts: Vec::new(),
        asked: VecDeque::new(),
        rehash_turn: Arc::default(),
        credit: Arc::default(),
    };
    let ended = engine.serve(&mut inbox).await;
    debug!(?ended, "transfer sender stopped");
    engine.fail_all(match ended {
        Ended::PeerOverflow => "the other device sent too many transfer frames",
        Ended::SessionClosed | Ended::HandlesDropped => "disconnected",
    });
}

impl Engine {
    /// Run until the handles are gone or the bulk lane closes. Nothing here waits for room on
    /// the bulk lane but the outbox branch and the stream, so the peer's frames are always taken
    /// as they come.
    async fn serve(&mut self, inbox: &mut Inbox) -> Ended {
        loop {
            self.offer_ahead();
            self.start_next();
            let bulk = self.bulk.clone();
            tokio::select! {
                // Even with nothing to send, the end of the session ends every transfer still
                // waiting for its verdict.
                () = bulk.closed() => return Ended::SessionClosed,
                Some(frame) = inbox.peer.recv() => {
                    inbox.waiting.of(&frame).fetch_sub(1, Ordering::AcqRel);
                    self.peer(frame);
                }
                command = inbox.commands.recv() => match command {
                    None => return Ended::HandlesDropped,
                    Some(Command::Overflow) => return Ended::PeerOverflow,
                    Some(command) => self.command(command),
                },
                permit = bulk.reserve(), if !self.outbox.is_empty() => {
                    let Ok(permit) = permit else {
                        return Ended::SessionClosed;
                    };
                    self.flush(permit);
                    // Everything else the lane has room for goes too, not one frame per turn.
                    while !self.outbox.is_empty() {
                        let Ok(permit) = bulk.try_reserve() else {
                            break;
                        };
                        self.flush(permit);
                    }
                }
                (id, file_key, group, result) = poll_current(&mut self.current) => {
                    self.current = None;
                    match result {
                        Ok(()) => self.verdicts.push((id, file_key, group)),
                        Err(StreamError::Closed) => {
                            self.state(id, TransferState::Failed("disconnected".into()), false);
                            return Ended::SessionClosed;
                        }
                        Err(StreamError::Source(err)) => {
                            debug!(transfer_id = id, error = %err, "could not read the file being sent");
                            self.out(stop_frame(id, true));
                            self.credit.hold(id);
                            self.state(id, TransferState::Failed("could not read the file".into()), false);
                        }
                    }
                }
            }
        }
    }

    /// Send the outbox's first frame, and acknowledge a stop it ends.
    fn flush(&mut self, permit: mpsc::Permit<'_, BulkItem>) {
        if let Some((frame, ack)) = self.outbox.pop_front() {
            permit.send(BulkItem::Frame(frame));
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
    }

    fn out(&mut self, frame: ControlFrame) {
        self.outbox.push_back((frame, None));
    }

    fn state(&self, transfer_id: u64, state: TransferState, by_peer: bool) {
        if state.is_final() {
            let stopped_at = self.credit.end(transfer_id);
            if let Some((sent, size)) = stopped_at.filter(|&(sent, size)| sent < size) {
                // Where a stream stopped short; its own reports come only now and then.
                (self.events)(TransferEvent::Progress {
                    transfer_id,
                    done: sent,
                    total: size,
                    bytes_per_sec: 0,
                });
            }
        }
        (self.events)(TransferEvent::State {
            transfer_id,
            state,
            by_peer,
        });
    }

    /// Offer queued items while fewer than `MAX_OFFERS_AHEAD` await their turn.
    fn offer_ahead(&mut self) {
        while self.offered.len() + self.directories.len() < MAX_OFFERS_AHEAD {
            let Some(item) = self.queue.pop_front() else {
                return;
            };
            let offer = ControlFrame::TransferOffer {
                transfer_id: item.transfer_id,
                kind: item.kind,
                to_clipboard: item.to_clipboard,
                file_key: item.file_key,
                name: item.name.clone(),
                size: item.size,
                mtime_ms: item.mtime_ms,
                group: item.group.clone(),
            };
            self.out(offer);
            if item.kind == TransferKind::Directory {
                self.directories
                    .push((item.transfer_id, item.file_key, item.group_key()));
            } else {
                self.offered.push_back(Offered { item, accept: None });
            }
        }
    }

    /// Start streaming the first offered file once the receiver has accepted it.
    fn start_next(&mut self) {
        if self.current.is_some() || self.offered.front().is_none_or(|o| o.accept.is_none()) {
            return;
        }
        let Some(Offered {
            item,
            accept: Some(accept),
        }) = self.offered.pop_front()
        else {
            return;
        };
        let Some(source) = item.source.clone() else {
            self.state(
                item.transfer_id,
                TransferState::Failed("nothing to send".into()),
                false,
            );
            return;
        };
        self.current = Some(Current {
            transfer_id: item.transfer_id,
            file_key: item.file_key,
            group_key: item.group_key(),
            stream: Box::pin(stream(
                StreamShared {
                    bulk: self.bulk.clone(),
                    events: Arc::clone(&self.events),
                    rehash_turn: Arc::clone(&self.rehash_turn),
                    credit: Arc::clone(&self.credit),
                },
                item.transfer_id,
                source,
                item.size,
                accept,
            )),
        });
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Send(item) => {
                if item.name.len() + item.group.as_ref().map_or(0, |g| g.folder.len())
                    > MAX_OFFER_TEXT
                {
                    self.state(
                        item.transfer_id,
                        TransferState::Failed("the name is too long".into()),
                        false,
                    );
                } else if item.kind != TransferKind::Directory && item.source.is_none() {
                    self.state(
                        item.transfer_id,
                        TransferState::Failed("nothing to send".into()),
                        false,
                    );
                } else {
                    self.answered(item.file_key, false);
                    if let Some(group) = item.group_key() {
                        self.answered(group, true);
                    }
                    self.queue.push_back(item);
                }
            }
            Command::Stop { target, keep, ack } => {
                let queued = self.outbox.len();
                self.stop(&target, keep, false);
                // Acknowledged once its last frame is on the bulk lane, or now if it sent none.
                let sent_any = self.outbox.len() > queued;
                match self.outbox.back_mut() {
                    Some((_, slot)) if sent_any => *slot = Some(ack),
                    _ => {
                        let _ = ack.send(());
                    }
                }
            }
            Command::Overflow => {}
            Command::Unavailable {
                key,
                whole_group,
                reason,
            } => {
                self.answered(key, whole_group);
                let mut end = reason.len().min(MAX_RESULT_REASON_BYTES);
                while !reason.is_char_boundary(end) {
                    end -= 1;
                }
                let answer = ControlFrame::TransferAsk {
                    key,
                    whole_group,
                    action: AskAction::Unavailable,
                    reason: reason[..end].to_owned(),
                };
                self.out(answer);
            }
        }
    }

    fn peer(&mut self, frame: ControlFrame) {
        match frame {
            ControlFrame::TransferAccept {
                transfer_id,
                resume_pieces,
                prefix_fingerprint,
            } => {
                if let Some(offered) = self
                    .offered
                    .iter_mut()
                    .find(|o| o.item.transfer_id == transfer_id)
                {
                    offered.accept = Some((resume_pieces, prefix_fingerprint));
                }
            }
            ControlFrame::TransferCredit {
                transfer_id,
                written,
            } => self.credit.confirm(transfer_id, written),
            ControlFrame::TransferResult {
                transfer_id,
                ok,
                reason,
            } => {
                let state = if ok {
                    TransferState::Done
                } else {
                    TransferState::Failed(reason)
                };
                if self.remove(transfer_id).is_some() {
                    self.state(transfer_id, state, true);
                }
            }
            ControlFrame::TransferAsk {
                key,
                whole_group,
                action,
                ..
            } => {
                if matches!(action, AskAction::Resume | AskAction::Retry)
                    && !self.first_ask(key, whole_group)
                {
                    debug!(
                        whole_group,
                        "ignoring an ask for a job already offered again"
                    );
                    return;
                }
                if action == AskAction::Cancel {
                    self.answered(key, whole_group);
                    // Whatever of it this side still holds ends now; the platform ends its job.
                    let target = if whole_group {
                        Target::Group(key)
                    } else {
                        Target::File(key)
                    };
                    self.stop(&target, false, true);
                }
                (self.events)(TransferEvent::Asked {
                    key,
                    whole_group,
                    action,
                });
            }
            ControlFrame::TransferStop {
                transfer_id,
                keep_partial,
            } => {
                let state = if keep_partial {
                    TransferState::Paused
                } else {
                    TransferState::Cancelled
                };
                if let Some(Forgotten(group)) = self.remove(transfer_id) {
                    self.state(transfer_id, state, true);
                    // The receiver shows a folder as one row: stopping one member stops the
                    // folder, including the members not offered yet.
                    if let Some(key) = group {
                        self.stop(&Target::Group(key), keep_partial, true);
                    }
                }
            }
            _ => {}
        }
    }

    /// True for a resume or retry ask that should reach the platform: this side holds nothing of
    /// that file or folder (queued, offered, streaming or awaiting its verdict), and it was not
    /// asked already without the platform answering yet.
    fn first_ask(&mut self, key: [u8; 16], whole_group: bool) -> bool {
        let hit = |file: [u8; 16], group: Option<[u8; 16]>| {
            if whole_group {
                group == Some(key)
            } else {
                file == key
            }
        };
        let held = self.queue.iter().any(|i| hit(i.file_key, i.group_key()))
            || self
                .offered
                .iter()
                .any(|o| hit(o.item.file_key, o.item.group_key()))
            || self
                .current
                .as_ref()
                .is_some_and(|c| hit(c.file_key, c.group_key))
            || self
                .directories
                .iter()
                .chain(&self.verdicts)
                .any(|&(_, file, group)| hit(file, group));
        let now = Instant::now();
        self.asked
            .retain(|&(.., at)| now.duration_since(at) < ASK_SETTLES_WITHIN);
        if held
            || self
                .asked
                .iter()
                .any(|&(k, g, _)| k == key && g == whole_group)
        {
            return false;
        }
        self.asked.push_back((key, whole_group, now));
        true
    }

    /// The platform answered an ask for `key` (it offered the file or folder again, or said it
    /// cannot): asks for it count again.
    fn answered(&mut self, key: [u8; 16], whole_group: bool) {
        self.asked
            .retain(|&(k, g, _)| !(k == key && g == whole_group));
    }

    /// Forget transfer `id` wherever it is, stopping its stream. `None` when it is unknown.
    fn remove(&mut self, id: u64) -> Option<Forgotten> {
        if self.current.as_ref().is_some_and(|c| c.transfer_id == id) {
            return self.current.take().map(|c| Forgotten(c.group_key));
        }
        if let Some(pos) = self.offered.iter().position(|o| o.item.transfer_id == id) {
            return self
                .offered
                .remove(pos)
                .map(|o| Forgotten(o.item.group_key()));
        }
        for waiting in [&mut self.directories, &mut self.verdicts] {
            if let Some(pos) = waiting.iter().position(|(w, ..)| *w == id) {
                return Some(Forgotten(waiting.remove(pos).2));
            }
        }
        None
    }

    fn stop(&mut self, target: &Target, keep: bool, by_peer: bool) {
        let hit = |id: u64, group: Option<[u8; 16]>, file: Option<[u8; 16]>| match target {
            Target::One(one) => *one == id,
            Target::Group(key) => group == Some(*key),
            Target::File(key) => file == Some(*key),
        };
        let state = if keep {
            TransferState::Paused
        } else {
            TransferState::Cancelled
        };
        let mut on_wire = Vec::new();
        if self
            .current
            .as_ref()
            .is_some_and(|c| hit(c.transfer_id, c.group_key, Some(c.file_key)))
        {
            if let Some(current) = self.current.take() {
                on_wire.push(current.transfer_id);
            }
        }
        self.offered.retain(|o| {
            let stop = hit(
                o.item.transfer_id,
                o.item.group_key(),
                Some(o.item.file_key),
            );
            if stop {
                on_wire.push(o.item.transfer_id);
            }
            !stop
        });
        self.directories.retain(|&(id, _, group)| {
            let stop = hit(id, group, None);
            if stop {
                on_wire.push(id);
            }
            !stop
        });
        let mut unsent = Vec::new();
        self.queue.retain(|item| {
            let stop = hit(item.transfer_id, item.group_key(), Some(item.file_key));
            if stop {
                unsent.push(item.transfer_id);
            }
            !stop
        });
        for id in on_wire {
            self.out(stop_frame(id, keep));
            // Its chunks still wait at the receiver, ahead of the stop: they count until the
            // receiver answers the stop.
            self.credit.hold(id);
            self.state(id, state.clone(), by_peer);
        }
        for id in unsent {
            self.state(id, state.clone(), by_peer);
        }
    }

    /// The task is ending: everything it still had fails with `reason`.
    fn fail_all(&mut self, reason: &str) {
        let ids: Vec<u64> = self
            .current
            .take()
            .map(|c| c.transfer_id)
            .into_iter()
            .chain(self.offered.drain(..).map(|o| o.item.transfer_id))
            .chain(self.directories.drain(..).map(|(id, ..)| id))
            .chain(self.verdicts.drain(..).map(|(id, ..)| id))
            .chain(self.queue.drain(..).map(|item| item.transfer_id))
            .collect();
        for id in ids {
            self.state(id, TransferState::Failed(reason.into()), false);
        }
    }
}

const fn stop_frame(transfer_id: u64, keep: bool) -> ControlFrame {
    ControlFrame::TransferStop {
        transfer_id,
        keep_partial: keep,
    }
}

/// Drive the stream in progress; never resolves when there is none.
async fn poll_current(
    current: &mut Option<Current>,
) -> (u64, [u8; 16], Option<[u8; 16]>, Result<(), StreamError>) {
    match current {
        Some(current) => (
            current.transfer_id,
            current.file_key,
            current.group_key,
            current.stream.as_mut().await,
        ),
        None => pending().await,
    }
}

/// Blocks of a file being read, reused once the writer has sent every chunk of them.
#[derive(Default)]
struct Blocks(Vec<Arc<Vec<u8>>>);

impl Blocks {
    fn take(&mut self) -> Vec<u8> {
        if let Some(pos) = self.0.iter().position(|b| Arc::strong_count(b) == 1) {
            if let Ok(block) = Arc::try_unwrap(self.0.swap_remove(pos)) {
                return block;
            }
        }
        vec![0; BLOCK_BYTES]
    }

    fn give(&mut self, block: Arc<Vec<u8>>) {
        if self.0.len() < SPARE_BLOCKS {
            self.0.push(block);
        }
    }
}

type ReadResult = io::Result<(Vec<u8>, usize, PieceHasher)>;

/// Read and hash `len` bytes at `offset` into `block` on a blocking thread.
fn read_block(
    source: &Arc<dyn Source>,
    offset: u64,
    len: usize,
    mut block: Vec<u8>,
    mut hasher: PieceHasher,
) -> JoinHandle<ReadResult> {
    let source = Arc::clone(source);
    tokio::task::spawn_blocking(move || {
        read_exact_at(&*source, offset, &mut block[..len])?;
        hasher.update(&block[..len]);
        Ok((block, len, hasher))
    })
}

fn joined(
    result: Result<ReadResult, tokio::task::JoinError>,
) -> Result<(Vec<u8>, usize, PieceHasher), StreamError> {
    result
        .map_err(|err| StreamError::Source(io::Error::other(err.to_string())))?
        .map_err(StreamError::Source)
}

/// File bytes sent and not yet reported written by the receiver, across the session: streams
/// wait while `CREDIT_WINDOW` of them are out.
#[derive(Default)]
struct Credit {
    state: Mutex<CreditState>,
    freed: Notify,
}

#[derive(Default)]
struct CreditState {
    /// Bytes out in all.
    out: u64,
    transfers: HashMap<u64, Streamed>,
}

/// One transfer's bytes on their way.
struct Streamed {
    /// The offset reported written.
    done: u64,
    /// The offset sent up to.
    sent: u64,
    size: u64,
    /// This side stopped it: its bytes count until the receiver answers the stop.
    stopping: bool,
}

impl Credit {
    fn lock(&self) -> std::sync::MutexGuard<'_, CreditState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A transfer of `size` bytes starts streaming at `offset`.
    fn open(&self, transfer_id: u64, offset: u64, size: u64) {
        let streamed = Streamed {
            done: offset,
            sent: offset,
            size,
            stopping: false,
        };
        self.lock().transfers.insert(transfer_id, streamed);
    }

    /// Wait until `len` more bytes of `transfer_id` fit in the window, then count them out.
    async fn take(&self, transfer_id: u64, len: u64) {
        if self.try_take(transfer_id, len) {
            return;
        }
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if self.try_take(transfer_id, len) {
                return;
            }
            freed.await;
        }
    }

    fn try_take(&self, transfer_id: u64, len: u64) -> bool {
        let mut credit = self.lock();
        if credit.out != 0 && credit.out + len > CREDIT_WINDOW {
            return false;
        }
        credit.out += len;
        if let Some(streamed) = credit.transfers.get_mut(&transfer_id) {
            streamed.sent += len;
        }
        drop(credit);
        true
    }

    /// The receiver has written `transfer_id` up to `written`, or (`STOP_PASSED`) has passed
    /// everything of a transfer this side stopped.
    fn confirm(&self, transfer_id: u64, written: u64) {
        let mut credit = self.lock();
        let Some(streamed) = credit.transfers.get_mut(&transfer_id) else {
            return;
        };
        if written == STOP_PASSED && !streamed.stopping {
            return;
        }
        let written = written.min(streamed.sent);
        let freed = written.saturating_sub(streamed.done);
        streamed.done = streamed.done.max(written);
        if streamed.stopping && streamed.done == streamed.sent {
            credit.transfers.remove(&transfer_id);
        }
        credit.out -= freed;
        drop(credit);
        if freed > 0 {
            self.freed.notify_waiters();
        }
    }

    /// This side stopped `transfer_id` while its chunks may still wait at the receiver.
    fn hold(&self, transfer_id: u64) {
        if let Some(streamed) = self.lock().transfers.get_mut(&transfer_id) {
            streamed.stopping = true;
        }
    }

    /// `transfer_id` ended: its bytes no longer count, unless this side stopped it (they count
    /// until the receiver answers the stop). Gives how far it was sent, and its size, if it had
    /// started streaming.
    fn end(&self, transfer_id: u64) -> Option<(u64, u64)> {
        let mut credit = self.lock();
        let streamed = credit.transfers.get(&transfer_id)?;
        let at = (streamed.sent, streamed.size);
        if !streamed.stopping {
            let unconfirmed = streamed.sent - streamed.done;
            credit.transfers.remove(&transfer_id);
            credit.out -= unconfirmed;
            drop(credit);
            self.freed.notify_waiters();
        }
        Some(at)
    }
}

/// Set when dropped: tells a blocking re-hash that its stream is gone.
#[derive(Default)]
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// What the streams of one session share.
struct StreamShared {
    bulk: mpsc::Sender<BulkItem>,
    events: OnEvent,
    rehash_turn: Arc<Mutex<()>>,
    credit: Arc<Credit>,
}

/// Stream one accepted file: check the receiver's prefix, then send the rest and `Complete`.
async fn stream(
    shared: StreamShared,
    transfer_id: u64,
    source: Arc<dyn Source>,
    size: u64,
    (resume_pieces, fingerprint): (u64, [u8; 32]),
) -> Result<(), StreamError> {
    let StreamShared {
        bulk,
        events,
        rehash_turn,
        credit,
    } = shared;
    let mut prefix = Vec::new();
    if resume_pieces > 0 && resumable(size) && resume_pieces <= piece_count(size) {
        let src = Arc::clone(&source);
        let started = Instant::now();
        // Dropping this stream (a stop) stops its re-hash within one piece.
        let stopped = StopOnDrop::default();
        let stop = Arc::clone(&stopped.0);
        let cvs = tokio::task::spawn_blocking(move || {
            let _turn = rehash_turn.lock().unwrap_or_else(PoisonError::into_inner);
            hash_prefix(&*src, size, resume_pieces, &stop)
        })
        .await
        .map_err(|err| StreamError::Source(io::Error::other(err.to_string())))?
        .map_err(StreamError::Source)?;
        let matched = prefix_fingerprint(&cvs) == fingerprint;
        debug!(transfer_id, pieces = resume_pieces, matched, took = ?started.elapsed(), "re-hashed the source prefix");
        if matched {
            prefix = cvs;
        }
    }
    let mut offset = (prefix.len() as u64 * PIECE_BYTES).min(size);
    credit.open(transfer_id, offset, size);
    events(TransferEvent::State {
        transfer_id,
        state: TransferState::Active,
        by_peer: false,
    });
    let mut meter = RateMeter::new();
    let mut last_progress = Instant::now();
    meter.update(offset, last_progress);
    events(TransferEvent::Progress {
        transfer_id,
        done: offset,
        total: size,
        bytes_per_sec: 0,
    });

    let block_len =
        |at: u64| usize::try_from((size - at).min(BLOCK_BYTES as u64)).unwrap_or(BLOCK_BYTES);
    let mut blocks = Blocks::default();
    let mut hasher = Some(PieceHasher::new(size, prefix));
    let mut reading = None;
    if offset < size {
        if let Some(h) = hasher.take() {
            reading = Some(read_block(
                &source,
                offset,
                block_len(offset),
                blocks.take(),
                h,
            ));
        }
    }
    while let Some(read) = reading.take() {
        let (block, len, h) = joined(read.await)?;
        let block_at = offset;
        offset += len as u64;
        // Read the next block while this one goes out.
        if offset < size {
            reading = Some(read_block(
                &source,
                offset,
                block_len(offset),
                blocks.take(),
                h,
            ));
        } else {
            hasher = Some(h);
        }
        let block = Arc::new(block);
        let mut start = 0;
        while start < len {
            let end = (start + TRANSFER_CHUNK_BYTES).min(len);
            credit.take(transfer_id, (end - start) as u64).await;
            let chunk = BulkItem::Chunk {
                transfer_id,
                offset: block_at + start as u64,
                data: ChunkData::shared(Arc::clone(&block), start..end),
            };
            bulk.send(chunk).await.map_err(|_| StreamError::Closed)?;
            start = end;
        }
        blocks.give(block);
        let now = Instant::now();
        meter.update(offset, now);
        if now - last_progress >= PROGRESS_EVERY || offset == size {
            last_progress = now;
            events(TransferEvent::Progress {
                transfer_id,
                done: offset,
                total: size,
                bytes_per_sec: meter.bytes_per_sec(),
            });
        }
    }
    let root = hasher
        .ok_or_else(|| StreamError::Source(io::Error::other("the hasher was lost")))?
        .finish();
    bulk.send(BulkItem::Frame(ControlFrame::TransferComplete {
        transfer_id,
        root,
    }))
    .await
    .map_err(|_| StreamError::Closed)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    /// A sender writing into a bulk lane nobody answers, and what it reported.
    fn sender() -> (
        TransferSender,
        mpsc::Receiver<BulkItem>,
        Arc<Mutex<Vec<TransferEvent>>>,
    ) {
        let (bulk, wire) = mpsc::channel(256);
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&events);
        let sender = TransferSender::start(bulk, Arc::new(move |e| log.lock().unwrap().push(e)));
        (sender, wire, events)
    }

    async fn frames(wire: &mut mpsc::Receiver<BulkItem>) -> Vec<ControlFrame> {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut out = Vec::new();
        while let Ok(item) = wire.try_recv() {
            if let BulkItem::Frame(frame) = item {
                out.push(frame);
            }
        }
        out
    }

    /// Decision 24: a file marked for the clipboard is offered with the mark; others are not.
    #[tokio::test]
    async fn a_marked_file_is_offered_with_its_mark() {
        let (sender, mut wire, _) = sender();
        let file = |id: u8| {
            let source: Arc<dyn Source> = Arc::new(vec![id]);
            OutgoingFile::file(u64::from(id), TransferKind::File, [id; 16], "a.jpg", source)
        };
        sender.send(file(1).to_clipboard());
        sender.send(file(2));
        let marks: Vec<(u64, bool)> = frames(&mut wire)
            .await
            .into_iter()
            .filter_map(|frame| match frame {
                ControlFrame::TransferOffer {
                    transfer_id,
                    to_clipboard,
                    ..
                } => Some((transfer_id, to_clipboard)),
                _ => None,
            })
            .collect();
        assert_eq!(marks, [(1, true), (2, false)]);
    }

    #[tokio::test]
    async fn directories_count_toward_the_offers_sent_ahead() {
        let (sender, mut wire, _) = sender();
        for id in 1..=20u8 {
            sender.send(OutgoingFile::directory(
                u64::from(id),
                [id; 16],
                format!("d{id}"),
                0,
            ));
        }
        assert_eq!(frames(&mut wire).await.len(), MAX_OFFERS_AHEAD);
        sender.handle(ControlFrame::transfer_result(1, true, ""));
        let more = frames(&mut wire).await;
        assert!(matches!(
            more[..],
            [ControlFrame::TransferOffer {
                transfer_id: 17,
                ..
            }]
        ));
    }

    #[tokio::test]
    async fn stopping_an_offered_file_tells_the_receiver_and_a_folder_stop_reaches_unsent_members()
    {
        let (sender, mut wire, events) = sender();
        let group = TransferGroup {
            key: [7; 16],
            folder: "F".into(),
            files: 30,
            bytes: 30,
        };
        let file = |id: u64| {
            let source: Arc<dyn Source> = Arc::new(vec![1u8]);
            OutgoingFile::file(id, TransferKind::File, [0; 16], format!("f{id}"), source)
        };
        sender.send(file(1));
        sender.send(file(2));
        for id in 10..40 {
            sender.send(file(id).in_group(group.clone()));
        }
        assert_eq!(frames(&mut wire).await.len(), MAX_OFFERS_AHEAD);
        sender.stop(2, true).wait().await;
        let after = frames(&mut wire).await;
        assert!(after.contains(&ControlFrame::TransferStop {
            transfer_id: 2,
            keep_partial: true
        }));

        // The receiver stops one member: every member stops, offered or not, and none is
        // offered afterwards.
        sender.handle(ControlFrame::TransferStop {
            transfer_id: 10,
            keep_partial: true,
        });
        let after = frames(&mut wire).await;
        assert!(after.iter().all(|f| matches!(
            f,
            ControlFrame::TransferStop { .. } | ControlFrame::TransferOffer { transfer_id: 1, .. }
        )));
        let paused: Vec<u64> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                TransferEvent::State {
                    transfer_id,
                    state: TransferState::Paused,
                    by_peer: true,
                } => Some(*transfer_id),
                _ => None,
            })
            .collect();
        assert_eq!(paused.len(), 30, "{paused:?}");
    }

    fn ask(key: [u8; 16], whole_group: bool, action: AskAction) -> ControlFrame {
        ControlFrame::TransferAsk {
            key,
            whole_group,
            action,
            reason: String::new(),
        }
    }

    /// Decision 19: a resume or retry ask reaches the platform once: not while this side still
    /// holds the file or folder, and not again until the platform answered the first.
    #[tokio::test]
    async fn a_repeated_or_needless_resume_ask_is_raised_once() {
        let (sender, _wire, events) = sender();
        let asked = || {
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, TransferEvent::Asked { .. }))
                .count()
        };
        let settle = || tokio::time::sleep(Duration::from_millis(50));
        let file = |id: u64, key: [u8; 16]| {
            let source: Arc<dyn Source> = Arc::new(vec![1u8; 10]);
            OutgoingFile::file(id, TransferKind::File, key, "f", source)
        };
        let group = TransferGroup {
            key: [9; 16],
            folder: "F".into(),
            files: 1,
            bytes: 10,
        };
        // Held: offered and waiting, alone or as a folder member.
        sender.send(file(1, [1; 16]));
        sender.send(file(2, [2; 16]).in_group(group));
        settle().await;
        sender.handle(ask([1; 16], false, AskAction::Resume));
        sender.handle(ask([9; 16], true, AskAction::Retry));
        settle().await;
        assert_eq!(asked(), 0, "asked about what is already offered");

        // Not held: raised once, again only after the platform answered.
        sender.handle(ask([5; 16], false, AskAction::Resume));
        sender.handle(ask([5; 16], false, AskAction::Resume));
        settle().await;
        assert_eq!(asked(), 1);
        sender.unavailable([5; 16], false, "gone");
        settle().await;
        sender.handle(ask([5; 16], false, AskAction::Retry));
        settle().await;
        assert_eq!(asked(), 2, "an answered ask counts again");
        // Offering it again answers the ask; the file is then held.
        sender.send(file(3, [5; 16]));
        settle().await;
        sender.handle(ask([5; 16], false, AskAction::Resume));
        settle().await;
        assert_eq!(asked(), 2);
        // A cancel always reaches the platform.
        sender.handle(ask([5; 16], false, AskAction::Cancel));
        settle().await;
        assert_eq!(asked(), 3);
    }

    fn final_states(events: &Mutex<Vec<TransferEvent>>) -> Vec<(u64, TransferState)> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                TransferEvent::State {
                    transfer_id, state, ..
                } if state.is_final() => Some((*transfer_id, state.clone())),
                _ => None,
            })
            .collect()
    }

    /// A28 (Decision 20): with `PEER_QUEUE` of the peer's asks waiting, its accepts and verdicts
    /// still arrive and every file completes.
    #[tokio::test]
    async fn answers_get_through_while_the_asks_waiting_are_at_the_limit() {
        let (sender, mut wire, events) = sender();
        for id in 1..=3u8 {
            let source: Arc<dyn Source> = Arc::new(vec![id; 10]);
            let file = OutgoingFile::file(u64::from(id), TransferKind::File, [id; 16], "f", source);
            sender.send(file);
        }
        assert_eq!(frames(&mut wire).await.len(), 3, "three offers");
        // The task cannot run between these calls: the asks waiting reach the limit.
        for _ in 0..PEER_QUEUE {
            sender.handle(ask([0xEE; 16], false, AskAction::Cancel));
        }
        for id in 1..=3 {
            sender.handle(ControlFrame::TransferAccept {
                transfer_id: id,
                resume_pieces: 0,
                prefix_fingerprint: prefix_fingerprint(&[]),
            });
        }
        let mut completes = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        while completes < 3 && Instant::now() < deadline {
            completes += frames(&mut wire)
                .await
                .into_iter()
                .filter(|f| matches!(f, ControlFrame::TransferComplete { .. }))
                .count();
        }
        assert_eq!(completes, 3, "every accepted file streamed");
        for id in 1..=3 {
            sender.handle(ControlFrame::transfer_result(id, true, ""));
        }
        while final_states(&events).len() < 3 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            final_states(&events),
            [
                (1, TransferState::Done),
                (2, TransferState::Done),
                (3, TransferState::Done)
            ]
        );
    }

    /// Decision 20: a peer with more than `PEER_QUEUE` frames of a kind waiting has broken the
    /// protocol: the sender ends and every transfer fails with a reason, rather than one waiting
    /// for a lost answer.
    #[tokio::test]
    async fn a_peer_overflowing_its_frames_ends_the_sender_and_fails_its_transfers() {
        let (sender, mut wire, events) = sender();
        let source: Arc<dyn Source> = Arc::new(vec![1u8; 10]);
        sender.send(OutgoingFile::file(
            1,
            TransferKind::File,
            [1; 16],
            "f",
            source,
        ));
        assert_eq!(frames(&mut wire).await.len(), 1);
        for _ in 0..=PEER_QUEUE {
            sender.handle(ask([0xEE; 16], false, AskAction::Cancel));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            final_states(&events),
            [(
                1,
                TransferState::Failed("the other device sent too many transfer frames".into())
            )]
        );
        let source: Arc<dyn Source> = Arc::new(vec![1u8; 10]);
        assert!(!sender.send(OutgoingFile::file(
            2,
            TransferKind::File,
            [2; 16],
            "f",
            source
        )));
    }

    /// Decision 19 with Decision 20: the peer's stop of a file and its resume ask right after are
    /// handled in that order, so each ask reaches the platform (the file is no longer held)
    /// instead of being taken for a repeat. 160 pairs, as handling them out of order loses only
    /// a few.
    #[tokio::test]
    async fn a_stop_and_the_resume_ask_after_it_are_handled_in_order() {
        for _ in 0..10 {
            let (sender, mut wire, events) = sender();
            for id in 1..=16u8 {
                let source: Arc<dyn Source> = Arc::new(vec![id; 10]);
                let file =
                    OutgoingFile::file(u64::from(id), TransferKind::File, [id; 16], "f", source);
                sender.send(file);
            }
            assert_eq!(frames(&mut wire).await.len(), 16, "sixteen offers");
            for id in 1..=16u8 {
                // Both before the task runs: the stop first, as the receiver sent them.
                sender.handle(ControlFrame::TransferStop {
                    transfer_id: u64::from(id),
                    keep_partial: true,
                });
                sender.handle(ask([id; 16], false, AskAction::Resume));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let asked = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, TransferEvent::Asked { .. }))
                .count();
            assert_eq!(asked, 16, "a resume ask was taken for a repeat");
        }
    }

    /// A file paused mid-stream reports how far it was sent just before its final state, so a
    /// platform shows where it stopped rather than its last periodic progress.
    #[tokio::test]
    async fn a_stopped_stream_reports_how_far_it_was_sent() {
        let (sender, mut wire, events) = sender();
        let source: Arc<dyn Source> = Arc::new(vec![3u8; 64 << 20]);
        sender.send(OutgoingFile::file(
            1,
            TransferKind::File,
            [1; 16],
            "f",
            source,
        ));
        assert_eq!(frames(&mut wire).await.len(), 1);
        sender.handle(ControlFrame::TransferAccept {
            transfer_id: 1,
            resume_pieces: 0,
            prefix_fingerprint: prefix_fingerprint(&[]),
        });
        // Stop once the first chunk is out, with no credit reported.
        let mut on_wire = 0;
        while on_wire == 0 {
            let item = tokio::time::timeout(Duration::from_secs(20), wire.recv())
                .await
                .unwrap()
                .unwrap();
            if let BulkItem::Chunk { data, .. } = item {
                on_wire += data.len() as u64;
            }
        }
        let stopped = sender.stop(1, true);
        loop {
            let item = tokio::time::timeout(Duration::from_secs(20), wire.recv())
                .await
                .unwrap()
                .unwrap();
            match item {
                BulkItem::Chunk { data, .. } => on_wire += data.len() as u64,
                BulkItem::Frame(ControlFrame::TransferStop { .. }) => break,
                BulkItem::Frame(_) => {}
            }
        }
        stopped.wait().await;
        let (last_progress, last) = {
            let events = events.lock().unwrap();
            let progress = events.iter().rev().find_map(|e| match e {
                TransferEvent::Progress { done, total, .. } => Some((*done, *total)),
                _ => None,
            });
            (progress, events.last().cloned())
        };
        let Some((done, total)) = last_progress else {
            panic!("no progress")
        };
        assert_eq!(total, 64 << 20);
        assert!(
            done >= on_wire && done <= on_wire + TRANSFER_CHUNK_BYTES as u64 && done > 0,
            "reported {done}, sent {on_wire}"
        );
        assert!(matches!(
            last,
            Some(TransferEvent::State {
                state: TransferState::Paused,
                ..
            })
        ));
    }

    /// Final review, finding 1: a file this side stopped keeps its unconfirmed bytes in the window
    /// until the receiver answers the stop, so the next file cannot add a window on top of chunks
    /// still waiting at the receiver; an answer for a transfer that is not stopping frees nothing.
    #[tokio::test]
    async fn a_stopped_files_bytes_count_until_the_receiver_answers_the_stop() {
        let (sender, mut wire, _) = sender();
        for id in 1..=2u8 {
            let source: Arc<dyn Source> = Arc::new(vec![id; 32 << 20]);
            sender.send(OutgoingFile::file(
                u64::from(id),
                TransferKind::File,
                [id; 16],
                "f",
                source,
            ));
        }
        assert_eq!(frames(&mut wire).await.len(), 2, "two offers");
        for id in 1..=2 {
            sender.handle(ControlFrame::TransferAccept {
                transfer_id: id,
                resume_pieces: 0,
                prefix_fingerprint: prefix_fingerprint(&[]),
            });
        }
        // Count the chunks of each transfer that reach the wire (nobody reports credit).
        let bytes = Arc::new(Mutex::new(HashMap::<u64, u64>::new()));
        let counted = Arc::clone(&bytes);
        tokio::spawn(async move {
            while let Some(item) = wire.recv().await {
                if let BulkItem::Chunk {
                    transfer_id, data, ..
                } = item
                {
                    *counted.lock().unwrap().entry(transfer_id).or_insert(0) += data.len() as u64;
                }
            }
        });
        let sent = |id: u64| bytes.lock().unwrap().get(&id).copied();
        // As many whole chunks as fit in the window.
        let window = Some(CREDIT_WINDOW - CREDIT_WINDOW % TRANSFER_CHUNK_BYTES as u64);
        // Enough for anything that should not happen to show; what should happen is awaited, as a
        // busy machine may take longer.
        let settle = || tokio::time::sleep(Duration::from_millis(200));
        let reach = |id: u64| async move {
            let deadline = Instant::now() + Duration::from_secs(20);
            while sent(id) != window {
                assert!(Instant::now() < deadline, "file {id} sent {:?}", sent(id));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        reach(1).await;
        settle().await;
        assert_eq!(sent(1), window, "file 1 sent past its window");
        sender.stop(1, true).wait().await;
        settle().await;
        assert_eq!(sent(2), None, "file 2 streamed over file 1's window");
        // A stray answer about the live transfer frees nothing; the answer about the stop does.
        sender.handle(ControlFrame::TransferCredit {
            transfer_id: 2,
            written: STOP_PASSED,
        });
        settle().await;
        assert_eq!(sent(2), None);
        sender.handle(ControlFrame::TransferCredit {
            transfer_id: 1,
            written: STOP_PASSED,
        });
        reach(2).await;
        sender.handle(ControlFrame::TransferCredit {
            transfer_id: 2,
            written: STOP_PASSED,
        });
        settle().await;
        assert_eq!(sent(2), window, "a stray answer freed a live window");
    }

    /// A source of zeros whose piece-sized reads (the prefix re-hash's) take 2 ms and are counted.
    struct Slow {
        size: u64,
        pieces: Arc<AtomicUsize>,
        /// Which source this is in `reading`.
        index: usize,
        /// Reads running now, per source.
        reading: Arc<Mutex<[usize; 2]>>,
        /// Whether both sources were ever read at once.
        overlapped: Arc<AtomicBool>,
    }

    impl Source for Slow {
        fn size(&self) -> u64 {
            self.size
        }
        fn mtime_ms(&self) -> u64 {
            0
        }
        fn read_at(&self, _offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(0);
            if buf.len() as u64 == PIECE_BYTES {
                {
                    let mut reading = self.reading.lock().unwrap();
                    reading[self.index] += 1;
                    if reading.iter().all(|&reads| reads > 0) {
                        self.overlapped.store(true, Ordering::SeqCst);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
                self.pieces.fetch_add(1, Ordering::SeqCst);
                self.reading.lock().unwrap()[self.index] -= 1;
            }
            Ok(buf.len())
        }
    }

    /// Decision 18: stopping a file while its source prefix is re-hashed ends that re-hash within
    /// one piece per hash thread, and the next file's re-hash waits for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_files_prefix_rehash_stops_and_the_next_waits_its_turn() {
        use AtomicUsize;
        const PIECES: u64 = 64;
        let (sender, mut wire, _) = sender();
        let reading = Arc::new(Mutex::new([0; 2]));
        let overlapped = Arc::new(AtomicBool::new(false));
        let counts: Vec<Arc<AtomicUsize>> = (0..2).map(|_| Arc::default()).collect();
        for ((index, pieces), id) in counts.iter().enumerate().zip(1..) {
            let source: Arc<dyn Source> = Arc::new(Slow {
                size: PIECES * PIECE_BYTES + 1,
                pieces: Arc::clone(pieces),
                index,
                reading: Arc::clone(&reading),
                overlapped: Arc::clone(&overlapped),
            });
            sender.send(OutgoingFile::file(
                id,
                TransferKind::File,
                [u8::try_from(id).unwrap(); 16],
                "f",
                source,
            ));
        }
        assert_eq!(frames(&mut wire).await.len(), 2, "both offered");
        for id in 1..=2 {
            // A fingerprint that never matches: each re-hash reads its whole prefix unless stopped.
            sender.handle(ControlFrame::TransferAccept {
                transfer_id: id,
                resume_pieces: PIECES,
                prefix_fingerprint: [0; 32],
            });
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while counts[0].load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the first re-hash never started");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        sender.stop(1, true).wait().await;
        let at_stop = counts[0].load(Ordering::SeqCst);
        while counts[1].load(Ordering::SeqCst) < usize::try_from(PIECES).unwrap() {
            assert!(
                Instant::now() < deadline,
                "the second re-hash never finished: {} and {} pieces",
                counts[0].load(Ordering::SeqCst),
                counts[1].load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let after_stop = counts[0].load(Ordering::SeqCst) - at_stop;
        // Each hash thread (at most 4) finishes the piece it is on and starts no other.
        assert!(
            after_stop <= 4,
            "the stopped re-hash read {after_stop} more pieces"
        );
        assert!(
            !overlapped.load(Ordering::SeqCst),
            "two re-hashes read at once"
        );
    }
}
