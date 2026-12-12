//! The receiving side: validates every frame the peer sends and drives the platform's sink.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

use tracing::debug;

use super::hash::{hash_prefix, prefix_fingerprint, resumable, PieceHasher};
use super::{
    piece_count, reason_of, Cv, OnEvent, Placement, PlacementPolicy, RateMeter, Replies, Source,
    TransferEvent, TransferState, CREDIT_EVERY, MAX_COMMITS_IN_FLIGHT, PIECE_BYTES, PROGRESS_EVERY,
    STOP_PASSED,
};
use crate::error::{SynkError, SynkResult};
use crate::protocol::{AskAction, ControlFrame, TransferGroup, TransferKind};
use crate::sanitize::sanitize_name;

/// Accepted transfers whose data has not finished arriving; more offers than this are refused.
const MAX_OPEN: usize = 64;

/// Size limits per kind: a clipboard image has the one set here, and a directory carries no data.
/// A file has none: the sink refuses one that would not leave `FREE_MARGIN` free.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_image_bytes: u64,
}

/// An offered file, image or directory as the sink sees it.
#[derive(Debug)]
pub struct IncomingFile<'a> {
    pub transfer_id: u64,
    pub kind: TransferKind,
    /// The sender marked it as a single image shared from another app: also put it on the
    /// clipboard once it is saved.
    pub to_clipboard: bool,
    pub file_key: [u8; 16],
    /// Where it goes relative to the save root, computed by core and already sanitized.
    pub placement: &'a Placement,
    pub size: u64,
    /// Milliseconds since the Unix epoch; 0 when unknown.
    pub mtime_ms: u64,
    pub group: Option<&'a TransferGroup>,
}

/// The data a kept partial already holds, as a reader (its `size()` is the data's length).
pub type Held = Box<dyn Source>;

/// Where incoming bytes go: implemented by each platform. Called on the thread that drives the
/// `TransferReceiver`, so blocking I/O is fine.
///
/// What a sink persists across restarts: a `ResumeRecord` per kept partial, and its own map from
/// a folder transfer's group key to the folder it chose (see `group_folder`). Resume records exist
/// only for unfinished files of more than one piece, so they cannot carry the folder of a folder
/// transfer dropped between members; the group map can.
pub trait FileSink {
    /// The platform's handle on one partial file (or image buffer).
    type Partial;

    /// Open the partial for an offered file or clipboard image. When the platform kept a partial of
    /// this very file (its `ResumeRecord::is_for` the offer), also return a reader over that data
    /// (`None`: the partial is empty). Its `size()` is the data's actual length: core trusts
    /// nothing else, and re-hashes the whole 4 MiB pieces it holds before offering them for resume.
    /// The re-hash runs on another thread, after any earlier one of this session, and may read the
    /// reader for up to one more piece after `abort` or `discard` of this transfer.
    /// An error refuses the offer (receiving off, no space, ...): its message reaches the other
    /// device verbatim, so `SynkError::Refused("Phone storage is full")` is shown there as exactly
    /// that (I/O errors become "disk full" or "i/o error"). Where a new partial and its
    /// `ResumeRecord` live is the platform's choice.
    fn begin(&mut self, file: &IncomingFile<'_>) -> SynkResult<(Self::Partial, Option<Held>)>;

    /// Create an offered directory (and set its modified time where possible). Directories are
    /// only offered as part of a folder transfer; a sender offers each one after the members
    /// inside it (the folder itself, with an empty path, last), so this runs after those members
    /// were offered. Their commits may still finish afterwards and touch the directory's time: a
    /// platform that commits asynchronously sets it again once they are done.
    fn make_dir(&mut self, dir: &IncomingFile<'_>) -> SynkResult<()>;

    /// The folder (under `Folders`) for the folder transfer `group_key`, whose sanitized name is
    /// `folder`. The sink owns this choice across restarts, so a folder resumed or retried after
    /// a restart lands where it started: look the key up in the stored resume records
    /// (`ResumeRecord::group`), then in the sink's own persisted group map; otherwise pick a name
    /// not in use yet (`free_folder_name`) and persist it in that map before answering. Keep a
    /// map entry until the folder's job is over (every member final, `discard` of the whole group,
    /// or an age limit). Called once per group per receiver.
    fn group_folder(&mut self, group_key: &[u8; 16], folder: &str) -> SynkResult<String>;

    /// Cut the data to exactly `len` bytes: the verified prefix before the first write (0 when
    /// the sender starts over), or the file's size when the partial already held every piece, so
    /// a commit never carries bytes past the end. Called once per transfer, and only when `begin`
    /// returned a reader.
    fn truncate(&mut self, partial: &mut Self::Partial, len: u64) -> SynkResult<()>;

    /// Write `data` at `offset`. Offsets only ever grow, without gaps.
    fn write_at(&mut self, partial: &mut Self::Partial, offset: u64, data: &[u8])
        -> SynkResult<()>;

    /// Every byte arrived and the hash matched: make the file durable, set `mtime_ms` (when not 0)
    /// and publish it, remember its `file_key` and size for `already_received`, then call
    /// `done.finish(..)`, here or later from any other thread (see
    /// `Commit` for the one thread it must not wait for). The receiver goes on with the next file
    /// meanwhile (at most `MAX_COMMITS_IN_FLIGHT` commits run at once); the peer hears the verdict
    /// when `finish` is called. On failure the sink cleans up itself.
    fn commit(&mut self, partial: Self::Partial, mtime_ms: u64, done: Commit);

    /// The transfer ended without a commit: keep the partial and its record for a later resume
    /// (`keep`), or delete both.
    fn abort(&mut self, partial: Self::Partial, keep: bool);

    /// True when this sink already committed this very file (same `file_key` and size) and still
    /// remembers it. The receiver then answers the offer as already received (ok, "already
    /// received") with no transfer, so a file whose result was lost to a disconnect is not
    /// received a second time when the sender offers it again. Like the group map, the sink owns
    /// this memory: it records the file when its commit lands, persists it and keeps it 7 days.
    /// Asked before `begin` for files (not images or directories); the default remembers nothing.
    fn already_received(&mut self, file: &IncomingFile<'_>) -> bool {
        let _ = file;
        false
    }

    /// Delete the kept partial and record of the file `key` (with `whole_group`: of every member
    /// of the folder transfer `key`, and its entry in the group map), if any. Called when this
    /// side cancels a paused or failed transfer (`TransferReceiver::ask` with `AskAction::Cancel`).
    fn discard(&mut self, key: &[u8; 16], whole_group: bool);
}

/// Commits in flight, shared with every `Commit` handle.
struct CommitSlots {
    replies: Replies,
    events: OnEvent,
    running: Mutex<usize>,
    freed: Condvar,
}

impl CommitSlots {
    fn acquire(&self) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        while *running >= MAX_COMMITS_IN_FLIGHT {
            running = self
                .freed
                .wait(running)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *running += 1;
    }

    fn finish(&self, transfer_id: u64, result: SynkResult<()>) {
        let state = match result {
            Ok(()) => {
                (self.replies)(ControlFrame::transfer_result(transfer_id, true, ""));
                TransferState::Done
            }
            Err(err) => {
                let reason = reason_of(&err);
                (self.replies)(ControlFrame::transfer_result(transfer_id, false, &reason));
                TransferState::Failed(reason)
            }
        };
        (self.events)(TransferEvent::State {
            transfer_id,
            state,
            by_peer: false,
        });
        *self.running.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.freed.notify_all();
    }
}

/// One file's pending commit. `finish` sends the peer its `TransferResult` (through `Replies`) and
/// reports the final state; dropping it unfinished counts as a failed commit, so a slot is never
/// leaked.
///
/// Threading: call `finish` from any thread, now (inside `FileSink::commit`) or later (a worker
/// pool). Never make it wait for the thread that calls `TransferReceiver::handle`: `handle` blocks
/// while `MAX_COMMITS_IN_FLIGHT` commits are unfinished, so a platform that queues completions back
/// to that thread deadlocks at the ninth file.
pub struct Commit {
    transfer_id: u64,
    slots: Arc<CommitSlots>,
    finished: bool,
}

impl Commit {
    pub const fn transfer_id(&self) -> u64 {
        self.transfer_id
    }

    pub fn finish(mut self, result: SynkResult<()>) {
        self.finished = true;
        self.slots.finish(self.transfer_id, result);
    }
}

impl Drop for Commit {
    fn drop(&mut self) {
        if !self.finished {
            let err = SynkError::Refused("the file was not saved".into());
            self.slots.finish(self.transfer_id, Err(err));
        }
    }
}

struct Streaming {
    /// The next offset expected.
    next: u64,
    /// The offset last reported written to the sender (`TransferCredit`).
    reported: u64,
    hasher: PieceHasher,
}

/// The CVs of a kept partial's whole pieces. A resume re-hashes them on a thread of its own, so
/// the receiver keeps handling frames meanwhile; that thread fills `cvs` and then sends the
/// `TransferAccept`, so they are always here before the sender streams.
struct HeldPrefix {
    cvs: Mutex<Option<Vec<Cv>>>,
    /// The transfer ended before its re-hash did: send no answer.
    abandoned: AtomicBool,
}

impl HeldPrefix {
    fn new(cvs: Option<Vec<Cv>>) -> Arc<Self> {
        Arc::new(Self {
            cvs: Mutex::new(cvs),
            abandoned: AtomicBool::new(false),
        })
    }

    fn take(&self) -> Option<Vec<Cv>> {
        self.cvs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn abandon(&self) {
        self.abandoned.store(true, Ordering::Release);
    }
}

/// One resume's re-hash, waiting for its turn.
struct RehashJob {
    transfer_id: u64,
    data: Held,
    size: u64,
    pieces: u64,
    held: Arc<HeldPrefix>,
}

impl RehashJob {
    /// Fill the CVs, then answer the offer unless its transfer ended meanwhile; a transfer that
    /// ends mid-way stops the hash within one piece.
    fn run(self, replies: &Replies) {
        let cvs = held_pieces(&*self.data, self.size, self.pieces, &self.held.abandoned);
        let answer = accept(self.transfer_id, &cvs);
        *self.held.cvs.lock().unwrap_or_else(PoisonError::into_inner) = Some(cvs);
        if !self.held.abandoned.load(Ordering::Acquire) {
            replies(answer);
        }
    }
}

/// A session's re-hashes run one at a time, in offer order, on one thread that lives while there
/// is work; the others wait their turn, and a waiting one whose transfer ends is dropped at once.
struct Rehashes {
    replies: Replies,
    queue: Mutex<RehashQueue>,
}

#[derive(Default)]
struct RehashQueue {
    jobs: VecDeque<RehashJob>,
    /// The thread is running; when it is not, `jobs` is empty.
    running: bool,
}

impl Rehashes {
    fn lock(&self) -> std::sync::MutexGuard<'_, RehashQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `job`, starting the thread if it is not running. Gives the job back when no thread
    /// could be started.
    fn push(self: &Arc<Self>, job: RehashJob) -> Result<(), RehashJob> {
        let mut queue = self.lock();
        queue.jobs.push_back(job);
        if queue.running {
            return Ok(());
        }
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("synk-rehash".into())
            .spawn(move || this.work());
        match spawned {
            Ok(_) => {
                queue.running = true;
                Ok(())
            }
            Err(err) => {
                debug!(error = %err, "could not start a re-hash; starting over");
                queue.jobs.pop_back().map_or(Ok(()), Err)
            }
        }
    }

    fn work(&self) {
        loop {
            let mut queue = self.lock();
            let next = queue.jobs.pop_front();
            if next.is_none() {
                queue.running = false;
            }
            drop(queue);
            let Some(job) = next else {
                return;
            };
            if !job.held.abandoned.load(Ordering::Acquire) {
                job.run(&self.replies);
            }
        }
    }

    /// Drop the waiting re-hash of `transfer_id`, if any, and with it the reader on its partial.
    fn forget(&self, transfer_id: u64) {
        let dropped: VecDeque<RehashJob> = {
            let mut queue = self.lock();
            let (gone, kept) = std::mem::take(&mut queue.jobs)
                .into_iter()
                .partition(|job| job.transfer_id == transfer_id);
            queue.jobs = kept;
            gone
        };
        drop(dropped);
    }
}

struct Open<P> {
    transfer_id: u64,
    file_key: [u8; 16],
    group_key: Option<[u8; 16]>,
    size: u64,
    mtime_ms: u64,
    partial: P,
    /// `begin` returned a reader, so the partial may hold data to cut.
    had_resume: bool,
    /// CVs of the pieces offered for resume, once they are known.
    held: Arc<HeldPrefix>,
    /// Set by the first chunk.
    data: Option<Streaming>,
    meter: RateMeter,
    last_progress: Option<Instant>,
}

/// Validates incoming transfers and answers every offer: `TransferAccept` then one
/// `TransferResult` (after the commit), a refusing `TransferResult`, or nothing once either side
/// sent `TransferStop`.
///
/// It enforces: data only for accepted offers, a first offset of 0 or the resume point, in-order
/// offsets, never more than the declared size, the kind's size limit, and the BLAKE3 hash on
/// `TransferComplete`. Several offers may be open at once (the sender pipelines them); data for
/// each must be in order. Frames for unknown ids are ignored, and no failure ends the session.
pub struct TransferReceiver<S: FileSink> {
    sink: S,
    limits: Limits,
    replies: Replies,
    events: OnEvent,
    open: Vec<Open<S::Partial>>,
    groups: HashMap<[u8; 16], String>,
    commits: Arc<CommitSlots>,
    rehashes: Arc<Rehashes>,
    policy: PlacementPolicy,
}

impl<S: FileSink> TransferReceiver<S> {
    pub fn new(sink: S, limits: Limits, replies: Replies, events: OnEvent) -> Self {
        let commits = Arc::new(CommitSlots {
            replies: Arc::clone(&replies),
            events: Arc::clone(&events),
            running: Mutex::new(0),
            freed: Condvar::new(),
        });
        let rehashes = Arc::new(Rehashes {
            replies: Arc::clone(&replies),
            queue: Mutex::default(),
        });
        Self {
            sink,
            limits,
            replies,
            events,
            open: Vec::new(),
            groups: HashMap::new(),
            commits,
            rehashes,
            policy: PlacementPolicy::ByCategory,
        }
    }

    /// Place single files by `policy` (`ByCategory` unless set): the phone uses `Flat`.
    #[must_use]
    pub const fn with_placement(mut self, policy: PlacementPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Ids of the transfers accepted and not yet complete, in offer order.
    pub fn open_ids(&self) -> Vec<u64> {
        self.open.iter().map(|o| o.transfer_id).collect()
    }

    /// Feed one frame from the peer. Answers go out through `replies`; frames that are not for a
    /// receiver are ignored. May block while `MAX_COMMITS_IN_FLIGHT` commits are running.
    pub fn handle(&mut self, frame: &ControlFrame) {
        match frame {
            ControlFrame::TransferOffer {
                transfer_id,
                kind,
                to_clipboard,
                file_key,
                name,
                size,
                mtime_ms,
                group,
            } => self.offer(
                *transfer_id,
                *kind,
                *to_clipboard,
                *file_key,
                name,
                *size,
                *mtime_ms,
                group.as_ref(),
            ),
            ControlFrame::TransferChunk {
                transfer_id,
                offset,
                data,
            } => self.chunk(*transfer_id, *offset, data),
            ControlFrame::TransferComplete { transfer_id, root } => {
                self.complete(*transfer_id, root);
            }
            ControlFrame::TransferStop {
                transfer_id,
                keep_partial,
            } => {
                if let Some(pos) = self.position(*transfer_id) {
                    self.end(pos, *keep_partial, true);
                }
                // Every chunk of it sent before the stop has now passed: the sender may let the
                // next file's bytes take their place. Answered for any id, as the transfer may
                // have ended here first.
                (self.replies)(ControlFrame::TransferCredit {
                    transfer_id: *transfer_id,
                    written: STOP_PASSED,
                });
            }
            ControlFrame::TransferAsk {
                key,
                whole_group,
                action: AskAction::Unavailable,
                reason,
            } => self.event(TransferEvent::Unavailable {
                key: *key,
                whole_group: *whole_group,
                reason: reason.clone(),
            }),
            _ => {}
        }
    }

    /// Stop an incoming transfer from this side: keep its partial for a resume (`keep`, a pause)
    /// or discard it (a cancel), and tell the sender. False when it is not open.
    pub fn stop(&mut self, transfer_id: u64, keep: bool) -> bool {
        let Some(pos) = self.position(transfer_id) else {
            return false;
        };
        self.end(pos, keep, false);
        (self.replies)(ControlFrame::TransferStop {
            transfer_id,
            keep_partial: keep,
        });
        true
    }

    /// Ask the sender about a file (or with `whole_group`, a folder) this side is no longer
    /// receiving: offer it again (`Resume`, `Retry`) or end its job (`Cancel`). A cancel also
    /// stops it here if it is open, and deletes what the sink kept of it at once. When the sender
    /// cannot do it, `TransferEvent::Unavailable` follows with its reason. A resume or retry of
    /// something this side is receiving right now does nothing.
    pub fn ask(&mut self, key: [u8; 16], whole_group: bool, action: AskAction) {
        let open: Vec<u64> = self
            .open
            .iter()
            .filter(|o| {
                if whole_group {
                    o.group_key == Some(key)
                } else {
                    o.file_key == key
                }
            })
            .map(|o| o.transfer_id)
            .collect();
        match action {
            AskAction::Unavailable => return,
            AskAction::Resume | AskAction::Retry if !open.is_empty() => return,
            _ => {}
        }
        if action == AskAction::Cancel {
            for id in open {
                self.stop(id, false);
            }
            self.sink.discard(&key, whole_group);
        }
        (self.replies)(ControlFrame::TransferAsk {
            key,
            whole_group,
            action,
            reason: String::new(),
        });
    }

    /// `stop` every open member of the folder transfer `group_key`. The sender then stops the
    /// rest of the folder too, members it has not offered yet included. When no member is open
    /// (between members, or while only directories remain) nothing is sent and the folder goes
    /// on.
    pub fn stop_group(&mut self, group_key: &[u8; 16], keep: bool) {
        let ids: Vec<u64> = self
            .open
            .iter()
            .filter(|o| o.group_key.as_ref() == Some(group_key))
            .map(|o| o.transfer_id)
            .collect();
        for id in ids {
            self.stop(id, keep);
        }
    }

    fn position(&self, transfer_id: u64) -> Option<usize> {
        self.open.iter().position(|o| o.transfer_id == transfer_id)
    }

    fn event(&self, event: TransferEvent) {
        (self.events)(event);
    }

    fn state(&self, transfer_id: u64, state: TransferState, by_peer: bool) {
        self.event(TransferEvent::State {
            transfer_id,
            state,
            by_peer,
        });
    }

    fn refuse(&self, transfer_id: u64, reason: &str) {
        (self.replies)(ControlFrame::transfer_result(transfer_id, false, reason));
    }

    /// End open transfer `pos` by a stop.
    fn end(&mut self, pos: usize, keep: bool, by_peer: bool) {
        let open = self.open.remove(pos);
        let id = open.transfer_id;
        self.abandon(&open);
        self.sink.abort(open.partial, keep);
        let state = if keep {
            TransferState::Paused
        } else {
            TransferState::Cancelled
        };
        self.state(id, state, by_peer);
    }

    /// Stop the re-hash of an ending transfer: a waiting one is dropped, a running one ends within
    /// one piece and sends no answer.
    fn abandon(&self, open: &Open<S::Partial>) {
        open.held.abandon();
        self.rehashes.forget(open.transfer_id);
    }

    /// Fail open transfer `pos`: discard its partial and tell the peer why.
    fn fail(&mut self, pos: usize, reason: &str) {
        let open = self.open.remove(pos);
        self.fail_open(open, reason);
    }

    fn fail_open(&mut self, open: Open<S::Partial>, reason: &str) {
        let id = open.transfer_id;
        self.abandon(&open);
        self.sink.abort(open.partial, false);
        self.refuse(id, reason);
        self.state(id, TransferState::Failed(reason.to_owned()), false);
    }

    #[expect(clippy::too_many_arguments, reason = "the fields of one offer frame")]
    fn offer(
        &mut self,
        id: u64,
        kind: TransferKind,
        to_clipboard: bool,
        file_key: [u8; 16],
        name: &str,
        size: u64,
        mtime_ms: u64,
        group: Option<&TransferGroup>,
    ) {
        if let Some(pos) = self.position(id) {
            // A second offer for an open id would otherwise earn that id two results.
            return self.fail(pos, "duplicate offer");
        }
        if self.open.len() >= MAX_OPEN {
            return self.refuse(id, "too many offers at once");
        }
        if self.open.iter().any(|o| o.file_key == file_key) {
            // Both would write the same partial, and each root check covers only its own bytes.
            return self.refuse(id, "already receiving this file");
        }
        let limit = match kind {
            TransferKind::File => u64::MAX,
            TransferKind::ClipboardImage => self.limits.max_image_bytes,
            TransferKind::Directory => 0,
        };
        if size > limit {
            return self.refuse(id, "size over limit");
        }
        if kind == TransferKind::Directory && group.is_none() {
            return self.refuse(id, "a directory must be part of a folder");
        }
        let placement = match group {
            None => Placement::single(name, self.policy),
            Some(group) => match self.folder_for(group) {
                Ok(folder) => Placement::in_folder(&folder, name),
                Err(err) => return self.refuse(id, &reason_of(&err)),
            },
        };
        let file = IncomingFile {
            transfer_id: id,
            kind,
            to_clipboard,
            file_key,
            placement: &placement,
            size,
            mtime_ms,
            group,
        };
        if kind == TransferKind::File && self.sink.already_received(&file) {
            self.event(TransferEvent::Incoming {
                transfer_id: id,
                kind,
                placement: placement.clone(),
                size,
                resumable_bytes: size,
                group: group.cloned(),
            });
            (self.replies)(ControlFrame::transfer_result(id, true, "already received"));
            return self.state(id, TransferState::Done, false);
        }
        let begun = if kind == TransferKind::Directory {
            self.sink.make_dir(&file).map(|()| None)
        } else {
            self.sink.begin(&file).map(Some)
        };
        // Whole pieces a kept partial may hold; re-hashed off this thread before the answer.
        let candidate = match &begun {
            Ok(Some((_, Some(data)))) if kind == TransferKind::File && resumable(size) => {
                (data.size() / PIECE_BYTES).min(piece_count(size))
            }
            _ => 0,
        };
        self.event(TransferEvent::Incoming {
            transfer_id: id,
            kind,
            placement: placement.clone(),
            size,
            resumable_bytes: (candidate * PIECE_BYTES).min(size),
            group: group.cloned(),
        });
        match begun {
            Err(err) => {
                let reason = reason_of(&err);
                self.refuse(id, &reason);
                self.state(id, TransferState::Failed(reason), false);
            }
            Ok(None) => {
                (self.replies)(ControlFrame::transfer_result(id, true, ""));
                self.state(id, TransferState::Done, false);
            }
            Ok(Some((partial, kept))) => {
                let had_resume = kept.is_some();
                let held = if let Some(data) = kept.filter(|_| candidate > 0) {
                    self.rehash(RehashJob {
                        transfer_id: id,
                        data,
                        size,
                        pieces: candidate,
                        held: HeldPrefix::new(None),
                    })
                } else {
                    (self.replies)(accept(id, &[]));
                    HeldPrefix::new(Some(Vec::new()))
                };
                self.open.push(Open {
                    transfer_id: id,
                    file_key,
                    group_key: group.map(|g| g.key),
                    size,
                    mtime_ms,
                    partial,
                    had_resume,
                    held,
                    data: None,
                    meter: RateMeter::new(),
                    last_progress: None,
                });
            }
        }
    }

    /// Re-hash a kept partial's whole pieces off this thread (after any earlier re-hash of this
    /// session), then answer the offer. The receiver goes on handling frames meanwhile (keys above
    /// all).
    fn rehash(&self, job: RehashJob) -> Arc<HeldPrefix> {
        let held = Arc::clone(&job.held);
        if let Err(job) = self.rehashes.push(job) {
            *held.cvs.lock().unwrap_or_else(PoisonError::into_inner) = Some(Vec::new());
            (self.replies)(accept(job.transfer_id, &[]));
        }
        held
    }

    fn folder_for(&mut self, group: &TransferGroup) -> SynkResult<String> {
        if let Some(folder) = self.groups.get(&group.key) {
            return Ok(folder.clone());
        }
        let folder = self
            .sink
            .group_folder(&group.key, &sanitize_name(&group.folder))?;
        self.groups.insert(group.key, folder.clone());
        Ok(folder)
    }

    fn chunk(&mut self, id: u64, offset: u64, data: &[u8]) {
        let Some(pos) = self.position(id) else {
            debug!("ignoring chunk for unknown transfer {id}");
            return;
        };
        let open = &mut self.open[pos];
        if open.data.is_none() {
            let Some(mut prefix) = open.held.take() else {
                return self.fail(pos, "data before the transfer was accepted");
            };
            let held = prefix.len() as u64;
            let keep = if offset == 0 {
                0
            } else if held > 0 && offset == (held * PIECE_BYTES).min(open.size) {
                held
            } else {
                return self.fail(pos, "chunk at an unexpected offset");
            };
            if open.had_resume {
                let len = (keep * PIECE_BYTES).min(open.size);
                if let Err(err) = self.sink.truncate(&mut open.partial, len) {
                    return self.fail(pos, &reason_of(&err));
                }
            }
            prefix.truncate(usize::try_from(keep).unwrap_or(usize::MAX));
            open.data = Some(Streaming {
                next: offset,
                reported: offset,
                hasher: PieceHasher::new(open.size, prefix),
            });
        }
        let Open {
            partial,
            data: Some(stream),
            size,
            ..
        } = open
        else {
            return;
        };
        if offset != stream.next {
            return self.fail(pos, "out-of-order chunk");
        }
        if data.len() as u64 > *size - stream.next {
            return self.fail(pos, "data exceeds declared size");
        }
        if let Err(err) = self.sink.write_at(partial, offset, data) {
            return self.fail(pos, &reason_of(&err));
        }
        stream.hasher.update(data);
        stream.next += data.len() as u64;
        let done = stream.next;
        let unreported = done - stream.reported;
        if unreported >= CREDIT_EVERY || (done == *size && unreported > 0 && *size > CREDIT_EVERY) {
            stream.reported = done;
            (self.replies)(ControlFrame::TransferCredit {
                transfer_id: id,
                written: done,
            });
        }
        self.progress(pos, done);
    }

    fn progress(&mut self, pos: usize, done: u64) {
        let open = &mut self.open[pos];
        let now = Instant::now();
        open.meter.update(done, now);
        if open
            .last_progress
            .is_none_or(|at| now - at >= PROGRESS_EVERY)
        {
            open.last_progress = Some(now);
            let event = TransferEvent::Progress {
                transfer_id: open.transfer_id,
                done,
                total: open.size,
                bytes_per_sec: open.meter.bytes_per_sec(),
            };
            self.event(event);
        }
    }

    fn complete(&mut self, id: u64, root: &[u8; 32]) {
        let Some(pos) = self.position(id) else {
            debug!("ignoring completion of unknown transfer {id}");
            return;
        };
        let size = self.open[pos].size;
        let mut open = self.open.remove(pos);
        let resumed_whole = open.data.is_none();
        let held = if resumed_whole {
            open.held.take()
        } else {
            None
        };
        let hasher = match (open.data.take(), held) {
            (Some(stream), _) if stream.next == size => stream.hasher,
            // No data: an empty file, or a resume that already holds every piece.
            (None, Some(_)) if size == 0 => PieceHasher::new(0, Vec::new()),
            (None, Some(prefix))
                if !prefix.is_empty() && prefix.len() as u64 == piece_count(size) =>
            {
                PieceHasher::new(size, prefix)
            }
            _ => return self.fail_open(open, "incomplete transfer"),
        };
        if resumed_whole && open.had_resume {
            // The partial held every piece and maybe more: cut whatever lies past the end.
            if let Err(err) = self.sink.truncate(&mut open.partial, size) {
                return self.fail_open(open, &reason_of(&err));
            }
        }
        if hasher.finish() != *root {
            return self.fail_open(open, "hash mismatch");
        }
        // Only a verified file shows 100 %.
        open.meter.update(size, Instant::now());
        self.event(TransferEvent::Progress {
            transfer_id: id,
            done: size,
            total: size,
            bytes_per_sec: open.meter.bytes_per_sec(),
        });
        self.commits.acquire();
        let done = Commit {
            transfer_id: id,
            slots: Arc::clone(&self.commits),
            finished: false,
        };
        self.sink.commit(open.partial, open.mtime_ms, done);
    }
}

/// The CVs of the first `pieces` whole 4 MiB pieces of `data`, hashed now from the data itself
/// (positioned reads, on several threads). Nothing when the data cannot be read or `stop` is set.
fn held_pieces(data: &dyn Source, size: u64, pieces: u64, stop: &AtomicBool) -> Vec<Cv> {
    let started = Instant::now();
    match hash_prefix(data, size, pieces, stop) {
        Ok(cvs) => {
            debug!(pieces, took = ?started.elapsed(), "re-hashed the partial for a resume");
            cvs
        }
        Err(err) => {
            debug!(error = %err, "could not read the partial; starting over");
            Vec::new()
        }
    }
}

/// The answer to an offer: resume after `cvs` (none: start fresh).
fn accept(transfer_id: u64, cvs: &[Cv]) -> ControlFrame {
    ControlFrame::TransferAccept {
        transfer_id,
        resume_pieces: cvs.len() as u64,
        prefix_fingerprint: prefix_fingerprint(cvs),
    }
}

/// The session ended: keep every partial that holds something for a resume (an offer that never
/// received a byte keeps nothing), and say why the transfers stopped.
impl<S: FileSink> Drop for TransferReceiver<S> {
    fn drop(&mut self) {
        for open in std::mem::take(&mut self.open) {
            let id = open.transfer_id;
            self.abandon(&open);
            let keep = open.had_resume || open.data.is_some();
            self.sink.abort(open.partial, keep);
            self.state(id, TransferState::Failed("disconnected".into()), false);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::significant_drop_tightening,
    clippy::print_stderr,
    reason = "small test ids become key bytes, the mock's log guard lives for each short method, \
              and A26 prints its measurements"
)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Begin(String, u64),
        Truncate(u64),
        Discard(u8, bool),
        Write(u64, usize),
        Commit(Vec<u8>),
        Abort(Vec<u8>, bool),
        Dir(String),
    }

    #[derive(Default)]
    struct Log {
        calls: Vec<Call>,
        replies: Vec<ControlFrame>,
        events: Vec<TransferEvent>,
        refuse_begin: bool,
        fail_writes: bool,
        /// What `begin` reports the partial already holds.
        held: Option<Vec<u8>>,
        /// The clipboard mark of every file `begin` saw.
        marks: Vec<bool>,
    }

    #[derive(Clone, Default)]
    struct Mock(Arc<Mutex<Log>>);

    impl Mock {
        fn log(&self) -> std::sync::MutexGuard<'_, Log> {
            self.0.lock().unwrap()
        }
        /// The answers sent since the last call, without the credit reports.
        fn replies(&self) -> Vec<ControlFrame> {
            let mut replies = std::mem::take(&mut self.log().replies);
            replies.retain(|f| !matches!(f, ControlFrame::TransferCredit { .. }));
            replies
        }
        fn calls(&self) -> Vec<Call> {
            std::mem::take(&mut self.log().calls)
        }
    }

    impl FileSink for Mock {
        type Partial = Vec<u8>;

        fn begin(&mut self, file: &IncomingFile<'_>) -> SynkResult<(Vec<u8>, Option<Held>)> {
            let mut log = self.log();
            if log.refuse_begin {
                return Err(SynkError::Config("receive disabled".into()));
            }
            log.calls.push(Call::Begin(
                file.placement.relative_path().display().to_string(),
                file.size,
            ));
            log.marks.push(file.to_clipboard);
            let held = log.held.take().map(|data| Box::new(data) as Held);
            Ok((Vec::new(), held))
        }
        fn make_dir(&mut self, dir: &IncomingFile<'_>) -> SynkResult<()> {
            let path = dir.placement.relative_path().display().to_string();
            self.log().calls.push(Call::Dir(path));
            Ok(())
        }
        fn group_folder(&mut self, _key: &[u8; 16], folder: &str) -> SynkResult<String> {
            Ok(folder.to_owned())
        }
        fn truncate(&mut self, _partial: &mut Vec<u8>, len: u64) -> SynkResult<()> {
            self.log().calls.push(Call::Truncate(len));
            Ok(())
        }
        fn write_at(&mut self, partial: &mut Vec<u8>, offset: u64, data: &[u8]) -> SynkResult<()> {
            let mut log = self.log();
            if log.fail_writes {
                return Err(SynkError::Io(std::io::ErrorKind::StorageFull.into()));
            }
            log.calls.push(Call::Write(offset, data.len()));
            partial.extend_from_slice(data);
            Ok(())
        }
        fn commit(&mut self, partial: Vec<u8>, _mtime_ms: u64, done: Commit) {
            let lose = partial == b"lose";
            self.log().calls.push(Call::Commit(partial));
            if lose {
                drop(done);
            } else {
                done.finish(Ok(()));
            }
        }
        fn discard(&mut self, key: &[u8; 16], whole_group: bool) {
            self.log().calls.push(Call::Discard(key[0], whole_group));
        }
        fn abort(&mut self, partial: Vec<u8>, keep: bool) {
            self.log().calls.push(Call::Abort(partial, keep));
        }
    }

    const MB: u64 = 1 << 20;

    fn receiver() -> (TransferReceiver<Mock>, Mock) {
        let sink = Mock::default();
        let (replies, events) = (sink.clone(), sink.clone());
        let receiver = TransferReceiver::new(
            sink.clone(),
            Limits {
                max_image_bytes: 8 * MB,
            },
            Arc::new(move |frame| replies.log().replies.push(frame)),
            Arc::new(move |event| events.log().events.push(event)),
        );
        (receiver, sink)
    }

    fn offer(id: u64, size: u64) -> ControlFrame {
        ControlFrame::TransferOffer {
            transfer_id: id,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: [id as u8; 16],
            name: "a.bin".into(),
            size,
            mtime_ms: 0,
            group: None,
        }
    }

    fn chunk(id: u64, offset: u64, data: &[u8]) -> ControlFrame {
        ControlFrame::TransferChunk {
            transfer_id: id,
            offset,
            data: data.to_vec().into(),
        }
    }

    fn complete(id: u64, all: &[u8]) -> ControlFrame {
        ControlFrame::TransferComplete {
            transfer_id: id,
            root: *blake3::hash(all).as_bytes(),
        }
    }

    fn accept(id: u64, pieces: u64) -> ControlFrame {
        assert_eq!(pieces, 0, "use accept_from for a resume");
        ControlFrame::TransferAccept {
            transfer_id: id,
            resume_pieces: 0,
            prefix_fingerprint: prefix_fingerprint(&[]),
        }
    }

    /// The answer to a resume of a `size`-byte file whose partial holds `held`.
    fn accept_from(id: u64, held: &[u8], size: u64, pieces: u64) -> ControlFrame {
        let cvs = hash_prefix(&held.to_vec(), size, pieces, &AtomicBool::new(false)).unwrap();
        ControlFrame::TransferAccept {
            transfer_id: id,
            resume_pieces: pieces,
            prefix_fingerprint: prefix_fingerprint(&cvs),
        }
    }

    /// Wait until `n` answers went out: a resume's answer comes from the re-hash thread.
    fn wait_replies(sink: &Mock, n: usize) {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while sink.log().replies.len() < n {
            assert!(Instant::now() < deadline, "no answer from the re-hash");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn bytes(len: u64, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31) ^ seed)
            .collect()
    }

    fn result(id: u64, ok: bool, reason: &str) -> ControlFrame {
        ControlFrame::transfer_result(id, ok, reason)
    }

    #[test]
    fn a_file_in_two_chunks_is_accepted_written_verified_and_committed_once() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 6));
        rx.handle(&chunk(1, 0, b"abc"));
        rx.handle(&chunk(1, 3, b"def"));
        rx.handle(&complete(1, b"abcdef"));
        assert_eq!(sink.replies(), [accept(1, 0), result(1, true, "")]);
        assert_eq!(
            sink.calls(),
            [
                Call::Begin("a.bin".into(), 6),
                Call::Write(0, 3),
                Call::Write(3, 3),
                Call::Commit(b"abcdef".to_vec())
            ]
        );
        assert_eq!(rx.open_ids(), []);
    }

    /// A sink that drops its `Commit` unfinished still produces exactly one failing result, and
    /// the slot comes back: ten such drops in a row never block the receiver.
    #[test]
    fn a_dropped_commit_fails_once_and_frees_its_slot() {
        let (mut rx, sink) = receiver();
        for id in 1..=10 {
            rx.handle(&offer(id, 4));
            rx.handle(&chunk(id, 0, b"lose"));
            rx.handle(&complete(id, b"lose"));
        }
        let results: Vec<ControlFrame> = sink
            .replies()
            .into_iter()
            .filter(|r| matches!(r, ControlFrame::TransferResult { .. }))
            .collect();
        let expected: Vec<ControlFrame> = (1..=10)
            .map(|id| result(id, false, "the file was not saved"))
            .collect();
        assert_eq!(results, expected);
        rx.handle(&offer(11, 2));
        rx.handle(&chunk(11, 0, b"ok"));
        rx.handle(&complete(11, b"ok"));
        assert_eq!(sink.replies().last(), Some(&result(11, true, "")));
    }

    #[test]
    fn a_hash_mismatch_fails_and_discards_the_partial() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 4));
        rx.handle(&chunk(1, 0, b"abcd"));
        rx.handle(&complete(1, b"abcX"));
        assert_eq!(
            sink.replies(),
            [accept(1, 0), result(1, false, "hash mismatch")]
        );
        assert_eq!(
            sink.calls().last(),
            Some(&Call::Abort(b"abcd".to_vec(), false))
        );
    }

    #[test]
    fn out_of_order_overflowing_and_early_completes_fail_with_one_result_each() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 8));
        rx.handle(&chunk(1, 0, b"ab"));
        rx.handle(&chunk(1, 0, b"ab"));
        rx.handle(&chunk(1, 2, b"cd"));
        rx.handle(&complete(1, b"abcd"));

        rx.handle(&offer(2, 4));
        rx.handle(&chunk(2, 0, b"123456"));

        rx.handle(&offer(3, 10));
        rx.handle(&chunk(3, 0, b"12345"));
        rx.handle(&complete(3, b"12345"));
        assert_eq!(
            sink.replies(),
            [
                accept(1, 0),
                result(1, false, "out-of-order chunk"),
                accept(2, 0),
                result(2, false, "data exceeds declared size"),
                accept(3, 0),
                result(3, false, "incomplete transfer"),
            ]
        );
        assert!(
            !sink.log().events.iter().any(|e| matches!(
                e,
                TransferEvent::Progress {
                    transfer_id: 3,
                    done: 10,
                    ..
                }
            )),
            "an early Complete never shows 100 %"
        );
        assert!(
            !sink.calls().contains(&Call::Write(0, 6)),
            "overflow never reaches the sink"
        );
    }

    #[test]
    fn frames_for_unknown_transfers_are_ignored_and_the_receiver_keeps_working() {
        let (mut rx, sink) = receiver();
        rx.handle(&chunk(99, 0, b"zz"));
        rx.handle(&complete(99, b"zz"));
        rx.handle(&ControlFrame::TransferStop {
            transfer_id: 99,
            keep_partial: true,
        });
        rx.handle(&ControlFrame::Ping { timestamp_us: 1 });
        rx.handle(&ControlFrame::TransferResult {
            transfer_id: 99,
            ok: true,
            reason: String::new(),
        });
        assert!(sink.replies().is_empty() && sink.calls().is_empty());
        rx.handle(&offer(1, 2));
        rx.handle(&chunk(1, 0, b"ab"));
        rx.handle(&complete(1, b"ab"));
        assert_eq!(sink.replies(), [accept(1, 0), result(1, true, "")]);
    }

    #[test]
    fn offers_are_pipelined_and_each_keeps_its_own_order() {
        let (mut rx, sink) = receiver();
        for id in 1..=3 {
            rx.handle(&offer(id, 2));
        }
        assert_eq!(rx.open_ids(), [1, 2, 3]);
        for id in 1..=3 {
            rx.handle(&chunk(id, 0, b"xy"));
            rx.handle(&complete(id, b"xy"));
        }
        let replies = sink.replies();
        assert_eq!(replies.len(), 6);
        assert!(replies[3..]
            .iter()
            .all(|r| matches!(r, ControlFrame::TransferResult { ok: true, .. })));
    }

    #[test]
    fn a_repeated_offer_for_an_open_id_fails_it_once() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 4));
        rx.handle(&offer(1, 4));
        rx.handle(&complete(1, b""));
        assert_eq!(
            sink.replies(),
            [accept(1, 0), result(1, false, "duplicate offer")]
        );
    }

    #[test]
    fn a_directory_outside_a_folder_is_refused_and_the_folder_root_is_the_folder() {
        let (mut rx, sink) = receiver();
        let dir = |group| ControlFrame::TransferOffer {
            transfer_id: 1,
            kind: TransferKind::Directory,
            to_clipboard: false,
            file_key: [1; 16],
            name: String::new(),
            size: 0,
            mtime_ms: 9,
            group,
        };
        rx.handle(&dir(None));
        assert_eq!(
            sink.replies(),
            [result(1, false, "a directory must be part of a folder")]
        );
        rx.handle(&dir(Some(TransferGroup {
            key: [2; 16],
            folder: "Trip".into(),
            files: 0,
            bytes: 0,
        })));
        let root = std::path::Path::new("Folders").join("Trip");
        assert_eq!(sink.calls(), [Call::Dir(root.display().to_string())]);
        assert_eq!(sink.replies(), [result(1, true, "")]);
    }

    #[test]
    fn a_cancel_request_stops_an_open_transfer_discards_and_asks_and_an_answer_is_an_event() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.ask([1; 16], false, AskAction::Cancel);
        assert_eq!(
            sink.replies(),
            [
                accept(1, 0),
                ControlFrame::TransferStop {
                    transfer_id: 1,
                    keep_partial: false
                },
                ControlFrame::TransferAsk {
                    key: [1; 16],
                    whole_group: false,
                    action: AskAction::Cancel,
                    reason: String::new()
                }
            ]
        );
        assert_eq!(
            &sink.calls()[1..],
            [Call::Abort(Vec::new(), false), Call::Discard(1, false)]
        );
        rx.handle(&ControlFrame::TransferAsk {
            key: [5; 16],
            whole_group: true,
            action: AskAction::Unavailable,
            reason: "gone".into(),
        });
        assert_eq!(
            sink.log().events.last(),
            Some(&TransferEvent::Unavailable {
                key: [5; 16],
                whole_group: true,
                reason: "gone".into()
            })
        );
    }

    /// Decision 19: asking to resume or retry what this side is receiving right now sends nothing.
    #[test]
    fn a_resume_ask_for_an_open_file_or_folder_sends_nothing() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.handle(&ControlFrame::TransferOffer {
            transfer_id: 2,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: [2; 16],
            name: "m.bin".into(),
            size: 10,
            mtime_ms: 0,
            group: Some(TransferGroup {
                key: [8; 16],
                folder: "F".into(),
                files: 1,
                bytes: 10,
            }),
        });
        sink.replies();
        rx.ask([1; 16], false, AskAction::Resume);
        rx.ask([8; 16], true, AskAction::Retry);
        assert_eq!(sink.replies(), []);
        rx.ask([3; 16], false, AskAction::Resume);
        assert_eq!(
            sink.replies(),
            [ControlFrame::TransferAsk {
                key: [3; 16],
                whole_group: false,
                action: AskAction::Resume,
                reason: String::new()
            }]
        );
    }

    /// Decision 21: the receiver reports what its sink has written at least every
    /// `CREDIT_EVERY` bytes and at the end of a larger file, counted from the start of the file;
    /// a smaller file is left to its verdict.
    #[test]
    fn written_bytes_are_reported_every_credit_interval_and_at_the_end_of_a_larger_file() {
        let credits = |size: u64| {
            let (mut rx, sink) = receiver();
            rx.handle(&offer(1, size));
            let block = vec![1u8; 16_000];
            let mut at = 0;
            while at < size {
                let len = (size - at).min(block.len() as u64);
                rx.handle(&chunk(1, at, &block[..usize::try_from(len).unwrap()]));
                at += len;
            }
            let credits: Vec<u64> = std::mem::take(&mut sink.log().replies)
                .into_iter()
                .filter_map(|f| match f {
                    ControlFrame::TransferCredit {
                        transfer_id: 1,
                        written,
                    } => Some(written),
                    _ => None,
                })
                .collect();
            credits
        };
        let size = 3 * MB + 5;
        let reported = credits(size);
        assert_eq!(reported.last(), Some(&size));
        let mut last = 0;
        for &at in &reported[..reported.len() - 1] {
            // The first 16,000-byte chunk end at least `CREDIT_EVERY` past the last report.
            assert!(
                at - last >= CREDIT_EVERY && at - last < CREDIT_EVERY + 16_000,
                "{reported:?}"
            );
            last = at;
        }
        assert!(size - last <= CREDIT_EVERY + 16_000, "{reported:?}");
        assert_eq!(
            credits(CREDIT_EVERY - 1),
            [],
            "a small file is left to its verdict"
        );
    }

    /// Final review, finding 1: every stop from the sender is answered, open or not, once the
    /// frames before it have been handled, so the sender knows its stopped chunks have passed.
    #[test]
    fn every_stop_from_the_sender_is_answered_with_a_passed_credit() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.handle(&chunk(1, 0, b"12345"));
        rx.handle(&ControlFrame::TransferStop {
            transfer_id: 1,
            keep_partial: true,
        });
        rx.handle(&ControlFrame::TransferStop {
            transfer_id: 9,
            keep_partial: false,
        });
        let echoes: Vec<ControlFrame> = std::mem::take(&mut sink.log().replies)
            .into_iter()
            .filter(|f| matches!(f, ControlFrame::TransferCredit { .. }))
            .collect();
        let echo = |transfer_id| ControlFrame::TransferCredit {
            transfer_id,
            written: STOP_PASSED,
        };
        assert_eq!(echoes, [echo(1), echo(9)]);
    }

    /// Decision 24: the sink sees each offer's clipboard mark.
    #[test]
    fn the_sink_sees_the_clipboard_mark_of_each_offer() {
        let (mut rx, sink) = receiver();
        let mut marked = offer(1, 4);
        if let ControlFrame::TransferOffer { to_clipboard, .. } = &mut marked {
            *to_clipboard = true;
        }
        rx.handle(&marked);
        rx.handle(&offer(2, 4));
        assert_eq!(sink.log().marks, [true, false]);
    }

    /// A22: a second open offer for a file that is already open is refused, and the first one
    /// is unharmed.
    #[test]
    fn a_second_offer_for_a_file_already_open_is_refused() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 4));
        let mut again = offer(2, 4);
        if let ControlFrame::TransferOffer { file_key, .. } = &mut again {
            *file_key = [1; 16];
        }
        rx.handle(&again);
        rx.handle(&chunk(1, 0, b"abcd"));
        rx.handle(&complete(1, b"abcd"));
        assert_eq!(
            sink.replies(),
            [
                accept(1, 0),
                result(2, false, "already receiving this file"),
                result(1, true, "")
            ]
        );
        // Once it is done, the same file may be offered again.
        rx.handle(&again);
        assert_eq!(sink.replies(), [accept(2, 0)]);
    }

    /// A34 (Decision 25): a file of any size goes to the sink, which alone may refuse it (for
    /// free space); a clipboard image over its limit and a directory with data are refused before
    /// the sink is touched.
    #[test]
    fn limits_refuse_before_the_sink_is_touched_and_a_file_has_none() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 5 << 30));
        assert_eq!(sink.replies(), [accept(1, 0)]);
        assert_eq!(sink.calls(), [Call::Begin("a.bin".into(), 5 << 30)]);
        rx.handle(&ControlFrame::TransferOffer {
            transfer_id: 2,
            kind: TransferKind::ClipboardImage,
            to_clipboard: false,
            file_key: [0; 16],
            name: "clip.png".into(),
            size: 8 * MB + 1,
            mtime_ms: 0,
            group: None,
        });
        rx.handle(&ControlFrame::TransferOffer {
            transfer_id: 3,
            kind: TransferKind::Directory,
            to_clipboard: false,
            file_key: [0; 16],
            name: "d".into(),
            size: 1,
            mtime_ms: 0,
            group: None,
        });
        assert_eq!(
            sink.replies(),
            [
                result(2, false, "size over limit"),
                result(3, false, "size over limit"),
            ]
        );
        assert_eq!(sink.calls(), []);
        for id in 10..10 + MAX_OPEN as u64 {
            rx.handle(&offer(id, 1));
        }
        rx.handle(&offer(999, 1));
        assert_eq!(
            sink.replies().last(),
            Some(&result(999, false, "too many offers at once"))
        );
    }

    #[test]
    fn sink_refusals_and_write_failures_become_short_results() {
        let (mut rx, sink) = receiver();
        sink.log().refuse_begin = true;
        rx.handle(&offer(1, 4));
        sink.log().refuse_begin = false;
        rx.handle(&offer(2, 4));
        sink.log().fail_writes = true;
        rx.handle(&chunk(2, 0, b"abcd"));
        assert_eq!(
            sink.replies(),
            [
                result(1, false, "receive disabled"),
                accept(2, 0),
                result(2, false, "disk full"),
            ]
        );
    }

    #[test]
    fn a_stop_from_either_side_ends_the_transfer_without_a_result() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.handle(&chunk(1, 0, b"12345"));
        rx.handle(&ControlFrame::TransferStop {
            transfer_id: 1,
            keep_partial: true,
        });
        rx.handle(&chunk(1, 5, b"67890"));
        rx.handle(&offer(2, 10));
        assert!(rx.stop(2, false));
        assert!(!rx.stop(2, false));
        assert_eq!(
            sink.replies(),
            [
                accept(1, 0),
                accept(2, 0),
                ControlFrame::TransferStop {
                    transfer_id: 2,
                    keep_partial: false
                }
            ]
        );
        let calls = sink.calls();
        assert!(calls.contains(&Call::Abort(b"12345".to_vec(), true)));
        assert!(calls.contains(&Call::Abort(Vec::new(), false)));
        let states: Vec<_> = sink
            .log()
            .events
            .iter()
            .filter_map(|e| match e {
                TransferEvent::State { state, by_peer, .. } => Some((state.clone(), *by_peer)),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            [
                (TransferState::Paused, true),
                (TransferState::Cancelled, false)
            ]
        );
    }

    #[test]
    fn dropping_the_receiver_keeps_partials_and_reports_a_disconnect() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.handle(&chunk(1, 0, b"12345"));
        rx.handle(&offer(2, 10));
        drop(rx);
        let calls = sink.calls();
        assert!(calls.contains(&Call::Abort(b"12345".to_vec(), true)));
        assert!(
            calls.contains(&Call::Abort(Vec::new(), false)),
            "an offer that never received a byte keeps nothing"
        );
        assert!(sink.log().events.iter().any(|e| matches!(
            e,
            TransferEvent::State { transfer_id: 1, state: TransferState::Failed(reason), .. } if reason == "disconnected"
        )));
    }

    /// Decision 12: the resume point and fingerprint come from re-hashing the data the partial
    /// actually holds, whole pieces only.
    #[test]
    fn resume_offers_the_whole_pieces_the_partial_really_holds() {
        let size = 3 * PIECE_BYTES + 5;
        let source = bytes(size, 1);
        let len = |n: u64| usize::try_from(n).unwrap();
        for (held_len, pieces) in [
            (2 * PIECE_BYTES + 7, 2),
            (3 * PIECE_BYTES, 3),
            (PIECE_BYTES - 1, 0),
            (size, 3),
        ] {
            let (mut rx, sink) = receiver();
            let held = source[..len(held_len)].to_vec();
            sink.log().held = Some(held.clone());
            rx.handle(&offer(1, size));
            wait_replies(&sink, 1);
            let expected = if pieces == 0 {
                accept(1, 0)
            } else {
                accept_from(1, &held, size, pieces)
            };
            assert_eq!(sink.replies(), [expected], "{held_len}");
        }
        // Damage inside the prefix changes the fingerprint, so the sender's check fails.
        let (mut rx, sink) = receiver();
        let mut held = source[..len(2 * PIECE_BYTES)].to_vec();
        held[len(PIECE_BYTES) + 3] ^= 0xFF;
        sink.log().held = Some(held);
        rx.handle(&offer(1, size));
        wait_replies(&sink, 1);
        let clean = accept_from(1, &source, size, 2);
        let [answer] = &sink.replies()[..] else {
            panic!("one answer expected")
        };
        assert!(matches!(
            answer,
            ControlFrame::TransferAccept {
                resume_pieces: 2,
                ..
            }
        ));
        assert_ne!(*answer, clean);
        // A file of one piece never resumes.
        let (mut rx, sink) = receiver();
        sink.log().held = Some(bytes(PIECE_BYTES, 2));
        rx.handle(&offer(1, PIECE_BYTES));
        wait_replies(&sink, 1);
        assert_eq!(sink.replies(), [accept(1, 0)]);
    }

    #[test]
    fn a_partial_holding_every_piece_and_more_is_cut_to_the_size_before_the_commit() {
        let size = 2 * PIECE_BYTES;
        let source = bytes(size, 4);
        let mut held = source.clone();
        held.extend_from_slice(b"junk past the end");
        let (mut rx, sink) = receiver();
        sink.log().held = Some(held);
        rx.handle(&offer(1, size));
        wait_replies(&sink, 1);
        rx.handle(&complete(1, &source));
        assert_eq!(
            sink.replies(),
            [accept_from(1, &source, size, 2), result(1, true, "")]
        );
        assert_eq!(
            &sink.calls()[1..],
            [Call::Truncate(size), Call::Commit(Vec::new())]
        );
    }

    #[test]
    fn the_first_chunk_decides_between_resume_and_restart() {
        let size = 2 * PIECE_BYTES + 3;
        let held = || bytes(2 * PIECE_BYTES, 3);
        // Resumed: the partial is cut to the prefix, and data must start right after it.
        let (mut rx, sink) = receiver();
        sink.log().held = Some(held());
        rx.handle(&offer(1, size));
        wait_replies(&sink, 1);
        rx.handle(&chunk(1, PIECE_BYTES + 1, b"x"));
        assert_eq!(
            sink.replies()[1],
            result(1, false, "chunk at an unexpected offset")
        );

        let (mut rx, sink) = receiver();
        sink.log().held = Some(held());
        rx.handle(&offer(1, size));
        wait_replies(&sink, 1);
        rx.handle(&chunk(1, 2 * PIECE_BYTES, b"xyz"));
        assert_eq!(
            &sink.calls()[1..],
            [
                Call::Truncate(2 * PIECE_BYTES),
                Call::Write(2 * PIECE_BYTES, 3)
            ]
        );

        // Restarted: the stale partial is cut to nothing.
        let (mut rx, sink) = receiver();
        sink.log().held = Some(held());
        rx.handle(&offer(1, size));
        wait_replies(&sink, 1);
        rx.handle(&chunk(1, 0, b"abc"));
        assert_eq!(&sink.calls()[1..], [Call::Truncate(0), Call::Write(0, 3)]);
    }

    #[test]
    fn a_file_of_several_pieces_commits_and_folders_are_placed_under_folders() {
        let (mut rx, sink) = receiver();
        let size = PIECE_BYTES + 10;
        rx.handle(&offer(1, size));
        let data = vec![7u8; usize::try_from(size).unwrap()];
        for (i, part) in data.chunks(1 << 20).enumerate() {
            rx.handle(&chunk(1, (i as u64) << 20, part));
        }
        rx.handle(&complete(1, &data));
        assert!(matches!(sink.calls().last(), Some(Call::Commit(_))));
        assert_eq!(sink.replies().last(), Some(&result(1, true, "")));

        let group = TransferGroup {
            key: [9; 16],
            folder: "Trip: 2026".into(),
            files: 1,
            bytes: 0,
        };
        rx.handle(&ControlFrame::TransferOffer {
            transfer_id: 2,
            kind: TransferKind::Directory,
            to_clipboard: false,
            file_key: [0; 16],
            name: "../a/b".into(),
            size: 0,
            mtime_ms: 5,
            group: Some(group),
        });
        let dir = std::path::Path::new("Folders")
            .join("Trip_ 2026")
            .join("a")
            .join("b");
        assert_eq!(sink.calls(), [Call::Dir(dir.display().to_string())]);
        assert_eq!(sink.replies(), [result(2, true, "")]);
    }

    /// What re-hashes do with slow partials: how many readers are alive, how many are being read
    /// at once, and how many pieces were read.
    #[derive(Default)]
    struct Reads {
        live: AtomicUsize,
        most_live: AtomicUsize,
        pieces: AtomicUsize,
        /// Piece reads started, per reader.
        started: Mutex<HashMap<usize, usize>>,
        reading: Mutex<HashMap<usize, usize>>,
        most_reading: AtomicUsize,
    }

    /// A partial of zeros whose every piece read takes 2 ms.
    struct Slow {
        id: usize,
        size: u64,
        reads: Arc<Reads>,
    }

    impl Source for Slow {
        fn size(&self) -> u64 {
            self.size
        }
        fn mtime_ms(&self) -> u64 {
            0
        }
        fn read_at(&self, _offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            *self
                .reads
                .started
                .lock()
                .unwrap()
                .entry(self.id)
                .or_default() += 1;
            {
                let mut reading = self.reads.reading.lock().unwrap();
                *reading.entry(self.id).or_default() += 1;
                let now = reading.values().filter(|&&n| n > 0).count();
                self.reads.most_reading.fetch_max(now, Ordering::SeqCst);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            buf.fill(0);
            *self
                .reads
                .reading
                .lock()
                .unwrap()
                .get_mut(&self.id)
                .unwrap() -= 1;
            self.reads.pieces.fetch_add(1, Ordering::SeqCst);
            Ok(buf.len())
        }
    }

    impl Drop for Slow {
        fn drop(&mut self) {
            self.reads.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A sink whose every partial holds `pieces` whole pieces, read slowly.
    struct SlowSink {
        reads: Arc<Reads>,
        pieces: u64,
        next: usize,
    }

    impl FileSink for SlowSink {
        type Partial = ();
        fn begin(&mut self, _file: &IncomingFile<'_>) -> SynkResult<((), Option<Held>)> {
            let live = self.reads.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.reads.most_live.fetch_max(live, Ordering::SeqCst);
            self.next += 1;
            let slow = Slow {
                id: self.next,
                size: self.pieces * PIECE_BYTES,
                reads: Arc::clone(&self.reads),
            };
            Ok(((), Some(Box::new(slow))))
        }
        fn make_dir(&mut self, _dir: &IncomingFile<'_>) -> SynkResult<()> {
            Ok(())
        }
        fn group_folder(&mut self, _key: &[u8; 16], folder: &str) -> SynkResult<String> {
            Ok(folder.to_owned())
        }
        fn truncate(&mut self, _partial: &mut (), _len: u64) -> SynkResult<()> {
            Ok(())
        }
        fn write_at(&mut self, _partial: &mut (), _offset: u64, _data: &[u8]) -> SynkResult<()> {
            Ok(())
        }
        fn commit(&mut self, _partial: (), _mtime_ms: u64, done: Commit) {
            done.finish(Ok(()));
        }
        fn abort(&mut self, _partial: (), _keep: bool) {}
        fn discard(&mut self, _key: &[u8; 16], _whole_group: bool) {}
    }

    /// A26 (Decision 18): 100 pause/resume cycles on a 256 MiB partial, each stopped once its
    /// re-hash is reading. Each stop ends its re-hash within one piece per hash thread, one
    /// re-hash reads at a time, the readers do not pile up, and the last resume, left running, is
    /// answered.
    #[test]
    fn abandoned_rehashes_stop_within_a_piece_and_run_one_at_a_time() {
        const PIECES: u64 = 64;
        let reads = Arc::new(Reads::default());
        let replies = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&replies);
        let sink = SlowSink {
            reads: Arc::clone(&reads),
            pieces: PIECES,
            next: 0,
        };
        let mut rx = TransferReceiver::new(
            sink,
            Limits { max_image_bytes: 0 },
            Arc::new(move |frame| log.lock().unwrap().push(frame)),
            Arc::new(|_| {}),
        );
        let resume = |id: u64| {
            let mut frame = offer(id, PIECES * PIECE_BYTES + 1);
            if let ControlFrame::TransferOffer { file_key, .. } = &mut frame {
                *file_key = [7; 16];
            }
            frame
        };
        let started = Instant::now();
        let deadline = started + std::time::Duration::from_secs(60);
        let reading = |id: u64| {
            let key = usize::try_from(id).unwrap();
            reads
                .started
                .lock()
                .unwrap()
                .get(&key)
                .copied()
                .unwrap_or(0)
        };
        let mut at_stop = Vec::new();
        for id in 1..=100 {
            rx.handle(&resume(id));
            while reading(id) == 0 {
                assert!(Instant::now() < deadline, "re-hash {id} never started");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            rx.handle(&ControlFrame::TransferStop {
                transfer_id: id,
                keep_partial: true,
            });
            at_stop.push(reading(id));
        }
        let cycles = started.elapsed();
        rx.handle(&resume(101));
        while !replies.lock().unwrap().iter().any(|f| {
            matches!(
                f,
                ControlFrame::TransferAccept {
                    transfer_id: 101,
                    resume_pieces: PIECES,
                    ..
                }
            )
        }) {
            assert!(
                Instant::now() < deadline,
                "the last resume was never answered"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        rx.handle(&ControlFrame::TransferStop {
            transfer_id: 101,
            keep_partial: true,
        });
        while reads.live.load(Ordering::SeqCst) > 0 {
            assert!(Instant::now() < deadline, "a reader outlived its re-hash");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let pieces = reads.pieces.load(Ordering::SeqCst);
        let most_after_stop = (1..=100)
            .zip(&at_stop)
            .map(|(id, at)| reading(id) - at)
            .max()
            .unwrap_or(0);
        let (most_live, most_reading) = (
            reads.most_live.load(Ordering::SeqCst),
            reads.most_reading.load(Ordering::SeqCst),
        );
        let accepts = replies
            .lock()
            .unwrap()
            .iter()
            .filter(|f| matches!(f, ControlFrame::TransferAccept { .. }))
            .count();
        eprintln!(
            "A26: 100 cycles in {cycles:?}; {pieces} pieces read in all; at most {most_live} \
             readers alive and {most_reading} read at once; at most {most_after_stop} pieces \
             started after a stop; {accepts} accept(s)"
        );
        assert_eq!(most_reading, 1, "re-hashes ran side by side");
        assert!(most_live <= 3, "{most_live} readers alive at once");
        // After a stop each hash thread (at most 4) finishes the piece it is on and starts no
        // other; one may have passed its check just before the stop.
        assert!(
            most_after_stop <= 4,
            "a stopped re-hash started {most_after_stop} more pieces"
        );
        assert_eq!(accepts, 1, "only the resume left running is answered");
    }
}
