//! The transfer list the UI shows (files contract `TransferRow`): one row per file or folder, in
//! both directions, and the send jobs behind the outgoing rows. Jobs wait while no phone is live
//! and start when one connects; paused jobs resume through the engine's re-offer (same file key).
//! Rows and jobs persist in `transfers.toml` in the data folder, at most `MAX_ROWS` of them.
//! Sends start one at a time, in the order they were queued, on one launcher thread.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use synk_core::crypto::{random_bytes, sha256};
use synk_core::fsutil::write_atomic;
use synk_core::protocol::{AskAction, TransferGroup, TransferKind};
use synk_core::transfer::{
    OnEvent, OutgoingFile, Placement, PlacementPolicy, RateMeter, TransferEvent, TransferState,
};
use synk_core::{SynkError, SynkResult};
use tracing::{debug, warn};

use super::sessions::ActiveSession;
use super::transfers::Control;
use super::{lock, DaemonState};
use crate::files::current_root;
use crate::files::receiver::{discard_partials, group_arrived, hex, unhex};
use crate::files::scan::{scan, LazyFile, Scan};

/// Rows kept, newest first; the oldest finished ones go first. Unfinished rows are never dropped:
/// a send or a phone's file that would make more than this many unfinished is refused.
pub(crate) const MAX_ROWS: usize = 200;

/// The list is written to disk at most this often while it changes.
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// A row's progress is shown at most this often (four times a second).
const SHOW_EVERY: Duration = Duration::from_millis(250);

/// What the engine reports when a session ends under a transfer.
const DISCONNECTED: &str = "disconnected";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Direction {
    Out,
    In,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RowState {
    Queued,
    Active,
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl RowState {
    const fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

/// One row of the transfer list, exactly as the files contract names its fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TransferRow {
    pub id: String,
    pub direction: Direction,
    pub name: String,
    pub category: String,
    pub files: u64,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub bytes_per_sec: u64,
    pub eta_secs: Option<u64>,
    pub state: RowState,
    pub reason: Option<String>,
    pub path: Option<String>,
    pub peer: String,
    pub started_at: u64,
    pub finished_at: Option<u64>,
}

/// What `transfer_action` and the session's lanes stop: one transfer, or a folder's members.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopTarget {
    One(u64),
    Group([u8; 16]),
}

/// The engine transfer a member belongs to.
#[derive(Debug, Clone)]
struct Owner {
    row: u64,
    /// The file's path inside its folder ("" for a single file) and size; `None` for a directory.
    file: Option<(String, u64)>,
}

/// How the members of one attempt ended, other than done.
#[derive(Debug, Default)]
struct Outcome {
    failed: Option<String>,
    disconnected: bool,
    peer_paused: bool,
    peer_cancelled: bool,
}

impl Outcome {
    /// Every member that ended, ended done (or was stopped from this side).
    const fn is_clean(&self) -> bool {
        self.failed.is_none() && !self.disconnected && !self.peer_paused && !self.peer_cancelled
    }
}

struct Entry {
    num: u64,
    row: TransferRow,
    /// The file key (single file) or group key (folder), stable across attempts.
    key: [u8; 16],
    /// What an outgoing row sends; `None` for an incoming one.
    source: Option<PathBuf>,
    /// Files that made it, each counted once: of an outgoing row, those the phone has (paths
    /// inside the folder; "" for a file); of an incoming one, those saved here (file keys).
    sent: BTreeSet<String>,
    /// Set by pause and cancel, cleared by resume and retry.
    user_stop: Option<RowState>,
    /// Resumed or retried while the last attempt was still ending: start again once it has.
    relaunch: bool,
    /// The session generation of the current attempt.
    session: u64,
    attempt: u32,
    /// Members handed to the engine (or open in the receiver) that have not ended yet.
    live: u64,
    /// Bytes of members that ended done.
    base: u64,
    /// Bytes done of members in flight, by transfer id.
    flight: HashMap<u64, u64>,
    /// Bytes members reached before they stopped unfinished (shown while paused or failed).
    stopped_at: u64,
    files_ok: u64,
    outcome: Outcome,
    meter: RateMeter,
    /// Progress not yet shown.
    dirty: bool,
    /// When the row was last shown.
    shown_at: Option<Instant>,
    /// The scan the row was created from, used by its first attempt.
    scan: Option<Scan>,
}

impl Entry {
    fn folder(&self) -> bool {
        self.row.category == "folders"
    }

    fn total_done(&self) -> u64 {
        (self.base + self.stopped_at + self.flight.values().sum::<u64>()).min(self.row.total_bytes)
    }

    /// Move to `state` with `reason`; the row is shown at once when anything changed.
    fn set_state(&mut self, state: RowState, reason: Option<String>, fx: &mut Effects) {
        if self.row.state == state && self.row.reason == reason {
            return;
        }
        let was = self.row.state;
        self.row.state = state;
        self.row.reason = reason;
        if state != RowState::Active {
            self.row.bytes_per_sec = 0;
            self.row.eta_secs = None;
        }
        if state == RowState::Active && was != RowState::Active {
            self.meter = RateMeter::new();
            self.meter.update(self.total_done(), Instant::now());
        }
        self.row.done_bytes = self.total_done();
        self.row.finished_at = state.is_final().then(now_secs);
        self.dirty = false;
        self.shown_at = Some(Instant::now());
        fx.rows.push(self.row.clone());
        fx.changed.push(self.num);
        fx.save = true;
    }

    /// Take in new byte counts; `activate` moves a queued row to active (data is flowing).
    fn progress(&mut self, fx: &mut Effects, activate: bool) {
        let done = self.total_done();
        self.meter.update(done, Instant::now());
        self.row.done_bytes = done;
        if self.row.state == RowState::Active {
            self.row.bytes_per_sec = self.meter.bytes_per_sec();
            self.row.eta_secs = self
                .meter
                .eta_secs(self.row.total_bytes.saturating_sub(done));
        }
        // (A stopped attempt's last progress does not make a row waiting to start again active.)
        if activate
            && self.row.state == RowState::Queued
            && self.user_stop.is_none()
            && !self.relaunch
        {
            self.set_state(RowState::Active, None, fx);
        } else {
            self.dirty = true;
        }
    }

    fn member_ended(
        &mut self,
        id: u64,
        file: Option<(String, u64)>,
        state: &TransferState,
        by_peer: bool,
    ) {
        let reached = self.flight.remove(&id).unwrap_or(0);
        if *state != TransferState::Done {
            self.stopped_at += reached;
        }
        self.live = self.live.saturating_sub(1);
        match state {
            TransferState::Done => {
                // A file saved before its verdict was lost is answered "already received"
                // when it comes again: it counts once.
                if let Some((rel, size)) = file {
                    if self.sent.insert(rel) {
                        self.files_ok += 1;
                        self.base += size;
                    }
                }
            }
            TransferState::Failed(reason) if reason == DISCONNECTED && !by_peer => {
                self.outcome.disconnected = true;
            }
            TransferState::Failed(reason) => {
                self.outcome.failed.get_or_insert_with(|| reason.clone());
            }
            TransferState::Paused => self.outcome.peer_paused |= by_peer,
            TransferState::Cancelled => self.outcome.peer_cancelled |= by_peer,
            TransferState::Active => {}
        }
    }

    /// Every member of the attempt has ended: decide what the row is now. `current` is the live
    /// session's generation; an outgoing row cut off by a session that has since been replaced
    /// starts again on the new one.
    fn settle(&mut self, fx: &mut Effects, waiting_for: &str, current: Option<u64>) {
        let peer = self.row.peer.clone();
        let outcome = std::mem::take(&mut self.outcome);
        let outgoing = self.source.is_some();
        let newer = current.filter(|&g| g != self.session);
        // A folder with every file there is done only if its directories made it too (an empty
        // folder has nothing else to show for it).
        let (state, reason) = if self.files_ok >= self.row.files && outcome.is_clean() {
            (RowState::Done, None)
        } else if let Some(stopped) = self.user_stop {
            (stopped, None)
        } else if outgoing && self.relaunch {
            self.relaunch = false;
            fx.launch.push(self.num);
            return;
        } else if outgoing && outcome.disconnected {
            if newer.is_some() {
                fx.launch.push(self.num);
            }
            let reason = current
                .is_none()
                .then(|| format!("Waiting for {waiting_for}"));
            (RowState::Queued, reason)
        } else if outcome.disconnected {
            (
                RowState::Failed,
                Some(format!(
                    "Stopped when {peer} disconnected; it continues if sent again"
                )),
            )
        } else if outcome.peer_cancelled {
            (RowState::Cancelled, Some(format!("Cancelled on {peer}")))
        } else if outcome.peer_paused {
            (RowState::Paused, Some(format!("Paused on {peer}")))
        } else if let Some(reason) = outcome.failed {
            (RowState::Failed, Some(friendly(&reason)))
        } else if !outgoing {
            // A folder from the phone between two members: more are coming.
            return;
        } else {
            (RowState::Failed, Some("Not sent".into()))
        };
        if state == RowState::Done && !outgoing && self.folder() {
            fx.arrived.push(self.key);
        }
        self.set_state(state, reason, fx);
    }
}

/// The engine's own short reasons, as the row shows them; anything else (the other device's
/// refusal, in its own words) as it is.
fn friendly(reason: &str) -> String {
    match reason {
        "disk full" => "Not enough space".into(),
        "i/o error" => "The file could not be written".into(),
        "could not read the file" => "The file could not be read".into(),
        other => other.to_owned(),
    }
}

/// A send from Explorer or a drop, announced with notifications.
struct Batch {
    rows: Vec<u64>,
    peer: String,
    started: bool,
}

/// What happened under the lock, carried out once it is released.
#[derive(Default)]
struct Effects {
    /// Rows whose state changed: shown at once.
    rows: Vec<TransferRow>,
    /// Row numbers whose state changed (for the batches).
    changed: Vec<u64>,
    launch: Vec<u64>,
    stops: Vec<(Direction, u64, StopTarget, bool)>,
    /// Requests to the phone about its sends: file or folder key, whole folder, what to do.
    asks: Vec<([u8; 16], bool, AskAction)>,
    notes: Vec<String>,
    /// Folders from the phone that have arrived: their names no longer reserve the folder.
    arrived: Vec<[u8; 16]>,
    /// The list changed without a row event: push a full snapshot.
    refresh: bool,
    save: bool,
}

/// The transfer list and its jobs.
#[derive(Default)]
pub(crate) struct Book {
    entries: Vec<Entry>,
    next_row: u64,
    owners: HashMap<(Direction, u64), Owner>,
    /// The key of each incoming file, from `FileSink::begin` until its `Incoming` event.
    incoming_keys: HashMap<u64, [u8; 16]>,
    batches: Vec<Batch>,
    save_due: bool,
    last_save: Option<Instant>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    next_row: u64,
    #[serde(default)]
    rows: Vec<StoredRow>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredRow {
    row: TransferRow,
    key: String,
    source: Option<String>,
    #[serde(default)]
    sent: Vec<String>,
}

impl Book {
    /// The list saved at `path`; rows that were moving when Synk stopped wait again (outgoing) or
    /// are marked interrupted (incoming).
    pub(crate) fn load(path: &Path) -> Self {
        let stored = match fs::read_to_string(path) {
            Ok(text) => toml::from_str::<Stored>(&text).unwrap_or_else(|err| {
                warn!(error = %err, "the transfer list could not be read; starting empty");
                Stored::default()
            }),
            Err(_) => Stored::default(),
        };
        let mut book = Self {
            next_row: stored.next_row,
            ..Self::default()
        };
        for stored in stored.rows {
            let Some(num) = stored
                .row
                .id
                .strip_prefix("t-")
                .and_then(|n| n.parse().ok())
            else {
                continue;
            };
            let mut row = stored.row;
            row.bytes_per_sec = 0;
            row.eta_secs = None;
            if matches!(row.state, RowState::Active | RowState::Queued) {
                if stored.source.is_some() {
                    row.state = RowState::Queued;
                    row.reason = Some(format!("Waiting for {}", row.peer));
                } else {
                    row.state = RowState::Failed;
                    row.reason =
                        Some("Stopped when Synk closed; it continues if sent again".into());
                    row.finished_at = Some(now_secs());
                }
            }
            let sent: BTreeSet<String> = stored.sent.into_iter().collect();
            book.next_row = book.next_row.max(num + 1);
            book.entries.push(Entry {
                num,
                key: unhex(&stored.key).unwrap_or_else(random_bytes),
                source: stored.source.map(PathBuf::from),
                files_ok: sent.len() as u64,
                sent,
                user_stop: (row.state == RowState::Paused).then_some(RowState::Paused),
                relaunch: false,
                session: 0,
                attempt: 0,
                live: 0,
                base: row.done_bytes,
                flight: HashMap::new(),
                stopped_at: 0,
                outcome: Outcome::default(),
                meter: RateMeter::new(),
                dirty: false,
                shown_at: None,
                scan: None,
                row,
            });
        }
        book.entries.truncate(MAX_ROWS);
        book
    }

    /// Rows not finished yet.
    fn open_rows(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| !e.row.state.is_final())
            .count()
    }

    fn stored(&self) -> Stored {
        Stored {
            next_row: self.next_row,
            rows: self
                .entries
                .iter()
                .take(MAX_ROWS)
                .map(|e| StoredRow {
                    row: TransferRow {
                        done_bytes: e.total_done(),
                        ..e.row.clone()
                    },
                    key: hex(&e.key),
                    source: e.source.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    sent: e.sent.iter().cloned().collect(),
                })
                .collect(),
        }
    }

    fn entry(&mut self, num: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.num == num)
    }

    fn add(&mut self, entry: Entry) {
        self.entries.insert(0, entry);
        while self.entries.len() > MAX_ROWS {
            let Some(oldest) = self.entries.iter().rposition(|e| e.row.state.is_final()) else {
                break;
            };
            self.entries.remove(oldest);
        }
    }

    const fn next_num(&mut self) -> u64 {
        self.next_row += 1;
        self.next_row
    }

    /// Announce batch progress for the rows that changed.
    fn follow_batches(&mut self, fx: &mut Effects) {
        if fx.changed.is_empty() && !fx.refresh {
            return;
        }
        let states: HashMap<u64, (RowState, u64)> = self
            .entries
            .iter()
            .map(|e| (e.num, (e.row.state, u64::from(e.folder()))))
            .collect();
        self.batches.retain_mut(|batch| {
            let rows: Vec<(RowState, u64)> = batch
                .rows
                .iter()
                .filter_map(|n| states.get(n).copied())
                .collect();
            if !batch.started && rows.iter().any(|(s, _)| *s == RowState::Active) {
                batch.started = true;
                fx.notes
                    .push(format!("Sending {} to {}", describe(&rows), batch.peer));
            }
            if rows.is_empty() {
                return false;
            }
            if !rows.iter().all(|(s, _)| s.is_final()) {
                return true;
            }
            let failed: Vec<(RowState, u64)> = rows
                .iter()
                .copied()
                .filter(|(s, _)| *s != RowState::Done)
                .collect();
            if failed.is_empty() {
                fx.notes
                    .push(format!("Sent {} to {}", describe(&rows), batch.peer));
            } else {
                fx.notes.push(format!(
                    "Could not send {} to {}",
                    describe(&failed),
                    batch.peer
                ));
            }
            false
        });
    }
}

/// What a send that did not fit in the list says.
fn full_list(refused: usize) -> String {
    let what = if refused == 1 {
        "1 more was".to_owned()
    } else {
        format!("{refused} more were")
    };
    format!("Synk lists at most {MAX_ROWS} unfinished transfers, so {what} not added")
}

/// One send to start: which attempt at which row, on which session, from what.
pub(crate) struct Launch {
    num: u64,
    attempt: u32,
    session: Arc<ActiveSession>,
    source: PathBuf,
    scan: Option<Scan>,
}

/// The thread that starts sends one after another, in the order they were launched. It ends
/// with the daemon state.
fn start_launcher(state: Weak<DaemonState>) -> mpsc::Sender<Launch> {
    let (launches, queue) = mpsc::channel::<Launch>();
    let spawned = thread::Builder::new()
        .name("synk-send-start".into())
        .spawn(move || {
            for launch in queue {
                let Some(state) = state.upgrade() else {
                    return;
                };
                state.start_attempt(launch);
            }
        });
    if let Err(err) = spawned {
        warn!(error = %err, "could not start the send launcher");
    }
    launches
}

/// "3 files", "a folder", "2 files and a folder".
fn describe(rows: &[(RowState, u64)]) -> String {
    let folders = rows.iter().filter(|(_, folder)| *folder == 1).count();
    let files = rows.len() - folders;
    let part = |n: usize, one: &str| match n {
        1 => format!("a {one}"),
        n => format!("{n} {one}s"),
    };
    match (files, folders) {
        (files, 0) => {
            if files == 1 {
                "a file".into()
            } else {
                part(files, "file")
            }
        }
        (0, folders) => part(folders, "folder"),
        (files, folders) => format!("{} and {}", part(files, "file"), part(folders, "folder")),
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The transfer an event is about; `None` for the answers about a whole file or folder.
const fn event_id(event: &TransferEvent) -> Option<u64> {
    match event {
        TransferEvent::Incoming { transfer_id, .. }
        | TransferEvent::Progress { transfer_id, .. }
        | TransferEvent::State { transfer_id, .. } => Some(*transfer_id),
        TransferEvent::Asked { .. } | TransferEvent::Unavailable { .. } => None,
    }
}

/// The file key of a folder member: stable for the same folder transfer and path.
fn member_key(group: &[u8; 16], kind: &str, rel: &str) -> [u8; 16] {
    let digest = sha256(&[&group[..], kind.as_bytes(), rel.as_bytes()].concat());
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

impl DaemonState {
    /// Queue `paths` (files and folders) for the live phone, or for the next one to connect.
    /// `announce` (Explorer and drops) adds notifications for the batch. Blocking: folders are
    /// walked here. Returns how many rows were added; an error when nothing could be read, or
    /// when the list had no room for some of them (`MAX_ROWS` unfinished; the rest is added).
    pub(crate) fn send_paths(
        self: &Arc<Self>,
        paths: &[PathBuf],
        announce: bool,
    ) -> SynkResult<usize> {
        let mut scans = Vec::new();
        let mut first_err = None;
        // (Walked before the list is locked; the room left is decided under the lock.)
        for path in paths {
            match scan(path) {
                Ok(found) => scans.push((path.clone(), found)),
                Err(err) => {
                    debug!(path = %path.display(), error = %err, "cannot send this path");
                    first_err.get_or_insert(err);
                }
            }
        }
        if scans.is_empty() {
            return match first_err {
                Some(err) => Err(err.into()),
                None => Ok(0),
            };
        }
        let session = self.sessions.current();
        let target = session
            .as_ref()
            .map_or_else(|| self.waiting_for(), |s| s.device_name.clone());
        let mut fx = Effects::default();
        let (added, refused) = {
            let mut guard = lock(&self.transfers);
            let book = &mut *guard;
            let room = MAX_ROWS.saturating_sub(book.open_rows());
            let refused = scans.len().saturating_sub(room);
            scans.truncate(room);
            if refused > 0 && announce {
                fx.notes.push(full_list(refused));
            }
            let mut nums = Vec::new();
            for (path, found) in scans {
                let num = book.next_num();
                let folder = found.folder;
                let row = TransferRow {
                    id: format!("t-{num}"),
                    direction: Direction::Out,
                    name: found.name.clone(),
                    category: if folder {
                        "folders".into()
                    } else {
                        Placement::single(&found.name, PlacementPolicy::ByCategory)
                            .category
                            .key()
                            .into()
                    },
                    files: if folder { found.files.len() as u64 } else { 1 },
                    total_bytes: found.bytes(),
                    done_bytes: 0,
                    bytes_per_sec: 0,
                    eta_secs: None,
                    state: RowState::Queued,
                    reason: session.is_none().then(|| format!("Waiting for {target}")),
                    path: None,
                    peer: target.clone(),
                    started_at: now_secs(),
                    finished_at: None,
                };
                fx.rows.push(row.clone());
                book.add(Entry {
                    num,
                    row,
                    key: random_bytes(),
                    source: Some(path),
                    sent: BTreeSet::new(),
                    user_stop: None,
                    relaunch: false,
                    session: 0,
                    attempt: 0,
                    live: 0,
                    base: 0,
                    flight: HashMap::new(),
                    stopped_at: 0,
                    files_ok: 0,
                    outcome: Outcome::default(),
                    meter: RateMeter::new(),
                    dirty: false,
                    shown_at: Some(Instant::now()),
                    // Used by an attempt that starts now; a later one looks again.
                    scan: session.is_some().then_some(found),
                });
                nums.push(num);
            }
            if announce && !nums.is_empty() {
                if session.is_none() {
                    let rows: Vec<(RowState, u64)> = book
                        .entries
                        .iter()
                        .filter(|e| nums.contains(&e.num))
                        .map(|e| (e.row.state, u64::from(e.folder())))
                        .collect();
                    fx.notes.push(format!(
                        "Will send {} when {target} connects",
                        describe(&rows)
                    ));
                }
                book.batches.push(Batch {
                    rows: nums.clone(),
                    peer: target,
                    started: false,
                });
            }
            book.save_due = true;
            drop(guard);
            let added = nums.len();
            if session.is_some() {
                fx.launch.extend(nums);
            }
            (added, refused)
        };
        self.apply(fx);
        if refused > 0 {
            return Err(SynkError::Refused(full_list(refused)));
        }
        Ok(added)
    }

    /// Whether the phone's file or folder `key` may have a row: it has one already, or there is
    /// room for one more unfinished row.
    pub(crate) fn has_room_for(&self, key: &[u8; 16]) -> bool {
        let book = lock(&self.transfers);
        book.entries
            .iter()
            .any(|e| e.source.is_none() && e.key == *key)
            || book.open_rows() < MAX_ROWS
    }

    /// The phone queued sends wait for: the last one connected, else the only one paired.
    fn waiting_for(&self) -> String {
        let last = lock(&self.last_peer).clone();
        if let Some(name) = last {
            return name;
        }
        let peers = super::read_lock(&self.trust_store).list();
        match peers.as_slice() {
            [only] => only.device_name.clone(),
            _ => "your phone".into(),
        }
    }

    /// Start (or resume, or retry) the outgoing row `num` on the live session: after every send
    /// queued before it, on the launcher thread.
    fn launch(self: &Arc<Self>, num: u64) {
        let Some(session) = self.sessions.current() else {
            return;
        };
        let mut fx = Effects::default();
        let job = {
            let mut guard = lock(&self.transfers);
            let Some(e) = guard.entry(num) else {
                return;
            };
            if e.row.state != RowState::Queued || e.live > 0 {
                return;
            }
            let Some(source) = e.source.clone() else {
                return;
            };
            e.attempt += 1;
            e.session = session.generation;
            e.row.peer.clone_from(&session.device_name);
            e.set_state(RowState::Queued, None, &mut fx);
            let job = (e.attempt, source, e.scan.take());
            drop(guard);
            job
        };
        self.apply(fx);
        let (attempt, source, scan) = job;
        let launch = Launch {
            num,
            attempt,
            session,
            source,
            scan,
        };
        let launcher = self
            .launcher
            .get_or_init(|| start_launcher(Arc::downgrade(self)));
        if let Err(mpsc::SendError(launch)) = launcher.send(launch) {
            warn!("the send launcher stopped; starting a send here");
            self.start_attempt(launch);
        }
    }

    /// Walk the row's file or folder and hand what the phone lacks to the session's sender.
    fn start_attempt(self: &Arc<Self>, launch: Launch) {
        let Launch {
            num,
            attempt,
            session,
            source,
            scan: cached,
        } = launch;
        let found = cached.map_or_else(|| scan(&source), Ok);
        let mut fx = Effects::default();
        let refused = {
            let mut guard = lock(&self.transfers);
            let book = &mut *guard;
            let Some(e) = book.entries.iter_mut().find(|e| e.num == num) else {
                return;
            };
            if e.attempt != attempt || e.row.state != RowState::Queued {
                return;
            }
            let items = match found {
                Err(err) => {
                    debug!(path = %source.display(), error = %err, "the file to send is gone");
                    e.set_state(
                        RowState::Failed,
                        Some("The file is no longer there".into()),
                        &mut fx,
                    );
                    Vec::new()
                }
                Ok(found) => {
                    let items = self.attempt_items(e, &found);
                    for (item, file) in &items {
                        book.owners.insert(
                            (Direction::Out, item.transfer_id),
                            Owner {
                                row: num,
                                file: file.clone(),
                            },
                        );
                    }
                    if items.is_empty() {
                        e.set_state(RowState::Done, None, &mut fx);
                    }
                    items
                }
            };
            // Queued while the list is locked, so a pause or cancel that comes next finds them
            // in the engine and stops them.
            let refused: Vec<u64> = items
                .into_iter()
                .filter_map(|(item, _)| {
                    let id = item.transfer_id;
                    (!session.transfers.send(item)).then_some(id)
                })
                .collect();
            drop(guard);
            refused
        };
        self.apply(fx);
        for id in refused {
            self.on_send_event(&TransferEvent::State {
                transfer_id: id,
                state: TransferState::Failed(DISCONNECTED.into()),
                by_peer: false,
            });
        }
    }

    /// The engine items of one attempt at `e`: the files the phone does not have yet, then every
    /// directory after what is inside it and the folder itself last (so the phone sets their
    /// times once nothing more is made in them; an empty folder is that one item).
    fn attempt_items(
        &self,
        e: &mut Entry,
        found: &Scan,
    ) -> Vec<(OutgoingFile, Option<(String, u64)>)> {
        let folder = found.folder;
        e.row.files = if folder { found.files.len() as u64 } else { 1 };
        e.row.total_bytes = found.bytes();
        let group = folder.then(|| TransferGroup {
            key: e.key,
            folder: found.name.clone(),
            files: found.files.len() as u64,
            bytes: found.bytes(),
        });
        let mut items = Vec::new();
        e.base = 0;
        e.files_ok = 0;
        for file in &found.files {
            let rel = if folder {
                file.rel.clone()
            } else {
                String::new()
            };
            if e.sent.contains(&rel) {
                e.base += file.size;
                e.files_ok += 1;
                continue;
            }
            let key = if folder {
                member_key(&e.key, "f", &file.rel)
            } else {
                e.key
            };
            let name = if folder { &file.rel } else { &found.name };
            let mut item = OutgoingFile::file(
                self.next_transfer_id(),
                TransferKind::File,
                key,
                name.clone(),
                Arc::new(LazyFile::new(file)),
            );
            if let Some(group) = &group {
                item = item.in_group(group.clone());
            }
            items.push((item, Some((rel, file.size))));
        }
        if let Some(group) = &group {
            let dirs = found
                .dirs
                .iter()
                .rev()
                .map(|d| (d.rel.as_str(), d.mtime_ms));
            for (rel, mtime_ms) in dirs.chain([("", found.mtime_ms)]) {
                let item = OutgoingFile::directory(
                    self.next_transfer_id(),
                    member_key(&e.key, "d", rel),
                    rel,
                    mtime_ms,
                )
                .in_group(group.clone());
                items.push((item, None));
            }
        }
        e.flight.clear();
        e.stopped_at = 0;
        e.outcome = Outcome::default();
        e.live = items.len() as u64;
        e.row.done_bytes = e.total_done();
        items
    }

    /// The `OnEvent` for a session's sender: rows take the events of their transfers, and
    /// `others` gets the rest (clipboard images).
    pub(crate) fn send_events(self: &Arc<Self>, others: OnEvent) -> OnEvent {
        let state = Arc::clone(self);
        Arc::new(move |event| {
            if let TransferEvent::Asked {
                key,
                whole_group,
                action,
            } = event
            {
                state.on_asked(key, whole_group, action);
            } else if !state.on_send_event(&event) {
                others(event);
            }
        })
    }

    /// An event from a sender; false when it is not about a row.
    fn on_send_event(self: &Arc<Self>, event: &TransferEvent) -> bool {
        self.on_member_event(Direction::Out, event)
    }

    fn on_member_event(self: &Arc<Self>, direction: Direction, event: &TransferEvent) -> bool {
        let Some(id) = event_id(event) else {
            return false;
        };
        let waiting_for = self.waiting_for();
        let current = self.sessions.current().map(|s| s.generation);
        let mut fx = Effects::default();
        {
            let mut book = lock(&self.transfers);
            let key = (direction, id);
            let Some(owner) = book.owners.get(&key).cloned() else {
                return false;
            };
            let final_state = match event {
                TransferEvent::State { state, by_peer, .. } if state.is_final() => {
                    book.owners.remove(&key);
                    Some((state, *by_peer))
                }
                _ => None,
            };
            let Some(e) = book.entry(owner.row) else {
                return true;
            };
            match (event, final_state) {
                (TransferEvent::Progress { done, .. }, _) => {
                    e.flight.insert(id, *done);
                    e.progress(&mut fx, true);
                }
                (_, Some((state, by_peer))) => {
                    // What the phone has (a finished member) must outlive a crash.
                    fx.save = true;
                    e.member_ended(id, owner.file, state, by_peer);
                    e.progress(&mut fx, false);
                    if e.live == 0 {
                        e.settle(&mut fx, &waiting_for, current);
                    }
                }
                (TransferEvent::State { .. }, None) => e.progress(&mut fx, true),
                _ => {}
            }
            book.follow_batches(&mut fx);
        }
        self.apply(fx);
        true
    }

    /// The `OnEvent` for the receivers of the session `generation` with `peer`.
    pub(crate) fn receive_events(self: &Arc<Self>, generation: u64, peer: String) -> OnEvent {
        let state = Arc::clone(self);
        Arc::new(move |event| {
            if let TransferEvent::Unavailable { key, reason, .. } = &event {
                state.on_unavailable(key, reason);
            } else {
                state.on_receive_event(generation, &peer, &event);
            }
        })
    }

    /// `FileSink::begin` saw the key of incoming transfer `transfer_id`.
    pub(crate) fn note_incoming(&self, transfer_id: u64, file_key: [u8; 16]) {
        lock(&self.transfers)
            .incoming_keys
            .insert(transfer_id, file_key);
    }

    fn on_receive_event(self: &Arc<Self>, generation: u64, peer: &str, event: &TransferEvent) {
        let TransferEvent::Incoming {
            transfer_id,
            kind,
            placement,
            size,
            resumable_bytes,
            group,
        } = event
        else {
            self.on_member_event(Direction::In, event);
            return;
        };
        let mut fx = Effects::default();
        {
            let mut book = lock(&self.transfers);
            let file_key = book.incoming_keys.remove(transfer_id);
            if *kind == TransferKind::ClipboardImage {
                return;
            }
            let key = group
                .as_ref()
                .map(|g| g.key)
                .or(file_key)
                .unwrap_or_else(random_bytes);
            let existing = book
                .entries
                .iter()
                .find(|e| e.source.is_none() && e.key == key)
                .map(|e| e.num);
            let num = existing.unwrap_or_else(|| {
                let num = book.next_num();
                // A member's folder is `Folders\<name>\...`; the folder's own directory item is
                // `Folders\<name>` itself.
                let folder = group
                    .as_ref()
                    .map(|_| placement.dirs.get(1).unwrap_or(&placement.name));
                let root = current_root(&self.save_root);
                let row = TransferRow {
                    id: format!("t-{num}"),
                    direction: Direction::In,
                    name: folder.map_or_else(|| placement.name.clone(), Clone::clone),
                    category: placement.category.key().into(),
                    files: group.as_ref().map_or(1, |g| g.files),
                    total_bytes: group.as_ref().map_or(*size, |g| g.bytes),
                    done_bytes: 0,
                    bytes_per_sec: 0,
                    eta_secs: None,
                    state: RowState::Queued,
                    reason: None,
                    path: folder.map(|f| {
                        root.join(synk_core::transfer::FOLDERS_DIR)
                            .join(f)
                            .to_string_lossy()
                            .into_owned()
                    }),
                    peer: peer.to_owned(),
                    started_at: now_secs(),
                    finished_at: None,
                };
                book.add(Entry {
                    num,
                    row,
                    key,
                    source: None,
                    sent: BTreeSet::new(),
                    user_stop: None,
                    relaunch: false,
                    session: generation,
                    attempt: 0,
                    live: 0,
                    base: 0,
                    flight: HashMap::new(),
                    stopped_at: 0,
                    files_ok: 0,
                    outcome: Outcome::default(),
                    meter: RateMeter::new(),
                    dirty: false,
                    shown_at: None,
                    scan: None,
                });
                num
            });
            let file = (*kind == TransferKind::File)
                .then(|| (file_key.map_or_else(String::new, |k| hex(&k)), *size));
            book.owners
                .insert((Direction::In, *transfer_id), Owner { row: num, file });
            if let Some(e) = book.entry(num) {
                if e.row.state != RowState::Active {
                    // A new attempt: what the last one reached comes back as resumable bytes.
                    e.stopped_at = 0;
                }
                e.session = generation;
                e.live += 1;
                if *kind == TransferKind::File {
                    e.flight.insert(*transfer_id, *resumable_bytes);
                }
                e.user_stop = None;
                peer.clone_into(&mut e.row.peer);
                // Directories that come after a folder's files, and a file this PC already has
                // (offered again after its verdict was lost), do not reopen a finished row.
                let nothing_to_receive = *kind == TransferKind::Directory
                    || (*kind == TransferKind::File && *resumable_bytes == *size);
                if !(e.row.state == RowState::Done && nothing_to_receive) {
                    e.set_state(RowState::Active, None, &mut fx);
                }
            }
        }
        self.apply(fx);
    }

    /// The phone asks about one of this PC's sends (its row's resume, retry or cancel): do it,
    /// or say it cannot be done because the job is gone or finished.
    fn on_asked(self: &Arc<Self>, key: [u8; 16], whole_group: bool, action: AskAction) {
        let live_session = self.sessions.is_active();
        let waiting_for = self.waiting_for();
        let mut fx = Effects::default();
        let refusal = {
            let mut book = lock(&self.transfers);
            let found = book
                .entries
                .iter_mut()
                .find(|e| e.source.is_some() && e.key == key && e.folder() == whole_group);
            let refusal = match (found, action) {
                (None, _) => Some("This transfer is no longer on the PC"),
                (Some(e), AskAction::Resume | AskAction::Retry) => {
                    if e.row.state == RowState::Done {
                        Some("This transfer was already sent")
                    } else {
                        e.user_stop = None;
                        e.outcome = Outcome::default();
                        let reason = (!live_session).then(|| format!("Waiting for {waiting_for}"));
                        e.set_state(RowState::Queued, reason, &mut fx);
                        if e.live == 0 {
                            fx.launch.push(e.num);
                        } else {
                            e.relaunch = true;
                        }
                        None
                    }
                }
                (Some(e), AskAction::Cancel) => {
                    if !e.row.state.is_final() {
                        e.user_stop = Some(RowState::Cancelled);
                        let reason = Some(format!("Cancelled on {}", e.row.peer));
                        e.set_state(RowState::Cancelled, reason, &mut fx);
                    }
                    None
                }
                (Some(_), AskAction::Unavailable) => None,
            };
            book.follow_batches(&mut fx);
            drop(book);
            refusal
        };
        if let Some(reason) = refusal {
            if let Some(session) = self.sessions.current() {
                session.transfers.unavailable(key, whole_group, reason);
            }
        }
        self.apply(fx);
    }

    /// The phone could not do what an incoming row asked of it: the row says why, in its words.
    fn on_unavailable(self: &Arc<Self>, key: &[u8; 16], reason: &str) {
        let mut fx = Effects::default();
        {
            let mut book = lock(&self.transfers);
            for e in &mut book.entries {
                if e.source.is_none() && e.key == *key && e.live == 0 {
                    e.user_stop = None;
                    e.set_state(RowState::Failed, Some(reason.to_owned()), &mut fx);
                }
            }
        }
        self.apply(fx);
    }

    /// Incoming transfer `transfer_id` was saved at `path`.
    pub(crate) fn on_saved(&self, transfer_id: u64, path: &Path) {
        let mut book = lock(&self.transfers);
        let Some(owner) = book.owners.get(&(Direction::In, transfer_id)).cloned() else {
            return;
        };
        if let Some(e) = book.entry(owner.row) {
            if !e.folder() {
                e.row.path = Some(path.to_string_lossy().into_owned());
            }
        }
    }

    /// A session became live: queued sends start on it.
    pub(crate) fn on_session_started(self: &Arc<Self>, session: &ActiveSession) {
        *lock(&self.last_peer) = Some(session.device_name.clone());
        let queued: Vec<u64> = lock(&self.transfers)
            .entries
            .iter()
            .rev()
            .filter(|e| e.source.is_some() && e.row.state == RowState::Queued && e.live == 0)
            .map(|e| e.num)
            .collect();
        for num in queued {
            self.launch(num);
        }
    }

    /// Session `generation` ended: incoming folders waiting between members stop, and queued
    /// sends say who they wait for.
    pub(crate) fn on_session_ended(self: &Arc<Self>, generation: u64) {
        let waiting_for = self.waiting_for();
        let current = self.sessions.current().map(|s| s.generation);
        let mut fx = Effects::default();
        {
            let mut book = lock(&self.transfers);
            for e in &mut book.entries {
                if e.source.is_none() {
                    if e.session == generation && e.live == 0 && e.row.state == RowState::Active {
                        e.outcome.disconnected = true;
                        e.settle(&mut fx, &waiting_for, current);
                    }
                } else if current.is_none() && e.row.state == RowState::Queued && e.live == 0 {
                    e.set_state(
                        RowState::Queued,
                        Some(format!("Waiting for {waiting_for}")),
                        &mut fx,
                    );
                }
            }
            book.follow_batches(&mut fx);
        }
        self.apply(fx);
    }

    /// `pause`, `resume`, `cancel`, `retry`, `remove`, `open` or `reveal` the row `id`.
    pub(crate) fn transfer_action(self: &Arc<Self>, id: &str, action: &str) -> Result<(), String> {
        let live_session = self.sessions.is_active();
        let waiting_for = self.waiting_for();
        let mut fx = Effects::default();
        let mut open = None;
        {
            let mut guard = lock(&self.transfers);
            let book = &mut *guard;
            let Some(pos) = book.entries.iter().position(|e| e.row.id == id) else {
                return Err("That transfer is no longer listed".into());
            };
            let e = &mut book.entries[pos];
            let state = e.row.state;
            let direction = e.row.direction;
            let num = e.num;
            match (action, state) {
                ("cancel", RowState::Queued | RowState::Active | RowState::Paused)
                    if direction == Direction::In =>
                {
                    // The phone ends its job too, and what this PC kept of it goes now.
                    e.user_stop = Some(RowState::Cancelled);
                    if live_session {
                        fx.asks.push((e.key, e.folder(), AskAction::Cancel));
                    } else {
                        let root = current_root(&self.save_root);
                        discard_partials(&root, &e.key, e.folder());
                    }
                    e.set_state(RowState::Cancelled, None, &mut fx);
                }
                ("resume", RowState::Paused)
                | ("retry", RowState::Failed | RowState::Cancelled)
                    if direction == Direction::In =>
                {
                    if !live_session {
                        return Err(format!("Connect {} to continue it", e.row.peer));
                    }
                    let ask = if action == "resume" {
                        AskAction::Resume
                    } else {
                        AskAction::Retry
                    };
                    e.user_stop = None;
                    e.outcome = Outcome::default();
                    fx.asks.push((e.key, e.folder(), ask));
                    let reason = Some(format!("Asked {} to send it again", e.row.peer));
                    e.set_state(RowState::Queued, reason, &mut fx);
                }
                ("pause", RowState::Active)
                | ("cancel", RowState::Queued | RowState::Active | RowState::Paused) => {
                    let (next, keep) = if action == "pause" {
                        (RowState::Paused, true)
                    } else {
                        (RowState::Cancelled, false)
                    };
                    e.user_stop = Some(next);
                    if e.live > 0 {
                        let target = if e.folder() {
                            Some(StopTarget::Group(e.key))
                        } else {
                            book.owners
                                .iter()
                                .find(|((d, _), owner)| *d == direction && owner.row == num)
                                .map(|((_, tid), _)| StopTarget::One(*tid))
                        };
                        if let Some(target) = target {
                            fx.stops.push((direction, e.session, target, keep));
                        }
                    }
                    e.set_state(next, None, &mut fx);
                }
                ("resume", RowState::Paused)
                | ("retry", RowState::Failed | RowState::Cancelled) => {
                    e.user_stop = None;
                    e.outcome = Outcome::default();
                    let reason = (!live_session).then(|| format!("Waiting for {waiting_for}"));
                    e.set_state(RowState::Queued, reason, &mut fx);
                    if e.live == 0 {
                        fx.launch.push(e.num);
                    } else {
                        e.relaunch = true;
                    }
                }
                ("remove", RowState::Done | RowState::Failed | RowState::Cancelled) => {
                    book.entries.remove(pos);
                    book.owners.retain(|_, o| o.row != num);
                    fx.refresh = true;
                    fx.save = true;
                }
                ("open", RowState::Done) => {
                    let path = e
                        .row
                        .path
                        .clone()
                        .map(PathBuf::from)
                        .or_else(|| e.source.clone());
                    open = Some((false, path));
                }
                ("reveal", RowState::Done) if direction == Direction::In => {
                    open = Some((true, e.row.path.clone().map(PathBuf::from)));
                }
                _ => {
                    let state = format!("{state:?}").to_lowercase();
                    return Err(format!("Cannot {action} a transfer that is {state}"));
                }
            }
            book.follow_batches(&mut fx);
            drop(guard);
        }
        self.apply(fx);
        if let Some((reveal, path)) = open {
            let path = path.ok_or("The file's location is unknown")?;
            crate::commands::open_path(&path, reveal).map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    /// Remove every finished row (done, failed, cancelled).
    pub(crate) fn clear_transfers(&self) {
        {
            let mut guard = lock(&self.transfers);
            let book = &mut *guard;
            let gone: Vec<u64> = book
                .entries
                .iter()
                .filter(|e| e.row.state.is_final())
                .map(|e| e.num)
                .collect();
            book.entries.retain(|e| !gone.contains(&e.num));
            book.owners.retain(|_, o| !gone.contains(&o.row));
            book.save_due = true;
            drop(guard);
        }
        self.notify_ui();
    }

    /// The rows for the snapshot, newest first.
    pub(crate) fn transfer_rows(&self) -> Vec<TransferRow> {
        lock(&self.transfers)
            .entries
            .iter()
            .take(MAX_ROWS)
            .map(|e| TransferRow {
                done_bytes: e.total_done(),
                ..e.row.clone()
            })
            .collect()
    }

    /// Show the progress gathered since the last call, and write the list when it changed. A row
    /// is shown at most every `SHOW_EVERY` (four times a second) plus once per state change.
    pub(crate) fn flush_transfers(&self) {
        let (rows, save) = {
            let mut book = lock(&self.transfers);
            let now = Instant::now();
            let rows: Vec<TransferRow> = book
                .entries
                .iter_mut()
                .filter(|e| e.dirty && e.shown_at.is_none_or(|at| now - at >= SHOW_EVERY))
                .map(|e| {
                    e.dirty = false;
                    e.shown_at = Some(now);
                    e.row.clone()
                })
                .collect();
            let save = book.save_due && book.last_save.is_none_or(|at| at.elapsed() >= SAVE_EVERY);
            drop(book);
            (rows, save)
        };
        for row in &rows {
            self.emit_transfer(row);
        }
        if save {
            if let Err(err) = self.save_transfers() {
                warn!(error = %err, "could not save the transfer list");
            }
        }
    }

    /// Write the list to `transfers.toml` now. One save at a time (the ticker and the exit both
    /// save), so two never share the temp file and the newest list is the one written last.
    pub(crate) fn save_transfers(&self) -> SynkResult<()> {
        let _one_at_a_time = lock(&self.saving);
        let stored = {
            let mut book = lock(&self.transfers);
            book.save_due = false;
            book.last_save = Some(Instant::now());
            book.stored()
        };
        let text = toml::to_string(&stored).map_err(|err| SynkError::Config(err.to_string()))?;
        write_atomic(&self.data_dir.join(TRANSFERS_FILE), text.as_bytes())?;
        Ok(())
    }

    fn apply(self: &Arc<Self>, fx: Effects) {
        for row in &fx.rows {
            self.emit_transfer(row);
        }
        if fx.save {
            lock(&self.transfers).save_due = true;
        }
        for (direction, generation, target, keep) in fx.stops {
            let Some(session) = self
                .sessions
                .current()
                .filter(|s| s.generation == generation)
            else {
                continue;
            };
            match (direction, target) {
                (Direction::Out, StopTarget::One(id)) => drop(session.transfers.stop(id, keep)),
                (Direction::Out, StopTarget::Group(key)) => {
                    drop(session.transfers.stop_group(key, keep));
                }
                (Direction::In, target) => {
                    session.files_control.send(Control::Stop { target, keep });
                }
            }
        }
        if !fx.asks.is_empty() {
            if let Some(session) = self.sessions.current() {
                for (key, whole_group, action) in fx.asks {
                    session.files_control.send(Control::Ask {
                        key,
                        whole_group,
                        action,
                    });
                }
            }
        }
        if !fx.arrived.is_empty() {
            let root = current_root(&self.save_root);
            for key in &fx.arrived {
                group_arrived(&root, key);
            }
        }
        for num in fx.launch {
            self.launch(num);
        }
        if !fx.notes.is_empty() {
            let notifier = self.notifier();
            for note in &fx.notes {
                notifier.say(note);
            }
        }
        if fx.refresh {
            self.notify_ui();
        }
    }
}

/// The transfer list's file in the data folder.
pub(crate) const TRANSFERS_FILE: &str = "transfers.toml";

impl DaemonState {
    /// The file or folder key of row `id`.
    #[cfg(test)]
    pub(crate) fn row_key(&self, id: &str) -> [u8; 16] {
        lock(&self.transfers)
            .entries
            .iter()
            .find(|e| e.row.id == id)
            .map_or_else(Default::default, |e| e.key)
    }
}
