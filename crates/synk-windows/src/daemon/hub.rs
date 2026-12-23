//! The transfer list the UI shows (files contract `TransferRow`): one row per file or folder, in
//! both directions, and the send jobs behind the outgoing rows. Jobs wait while no phone is live
//! and start when one connects; paused jobs resume through the engine's re-offer (same file key).
//! Rows and jobs persist in `transfers.toml` in the data folder, at most `MAX_ROWS` of them.
//! Sends start one at a time, in the order they were queued, on one launcher thread.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, Weak};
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
use crate::files::identity::{find, identify, Found, Identity, Saved};
use crate::files::receiver::{
    discard_partials, forget_received, group_arrived, hex, on_local_drive, unhex,
};
use crate::files::scan::{scan, LazyFile, Scan};
use crate::files::PARTIAL_MAX_AGE;
use crate::notify::Note;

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
    /// What an incoming row saved, as found when it finished, so a delete takes that item only.
    identity: Option<Identity>,
    /// Every save root an incoming row's attempts used, the latest last: where its partials are.
    roots: Vec<PathBuf>,
    /// A newer save landed on this incoming row's path: whatever is there is not this row's.
    replaced: bool,
}

impl Entry {
    fn folder(&self) -> bool {
        self.row.category == "folders"
    }

    /// The save roots an incoming row used, or `current` when none is known.
    fn roots_or(&self, current: PathBuf) -> Vec<PathBuf> {
        if self.roots.is_empty() {
            vec![current]
        } else {
            self.roots.clone()
        }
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
        if state.is_final() && self.source.is_none() && self.identity.is_none() {
            self.identity = self
                .row
                .path
                .as_deref()
                .and_then(|path| identify(Path::new(path)).ok());
        }
        if state == RowState::Done && self.source.is_none() {
            fx.notes.push(Note::Received {
                id: self.row.id.clone(),
                name: self.row.name.clone(),
            });
        }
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

/// Where deleted received files go: the Windows Recycle Bin, or a stand-in in tests.
pub(crate) trait RecycleBin {
    /// Move the file or folder at `path` to the Recycle Bin as one item, or fail and leave it
    /// where it is, with the reason as the error's text. `NotFound` when nothing is there.
    fn recycle(&self, path: &Path) -> io::Result<()>;
}

/// What `delete_transfers` did, for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Deleted {
    /// The rows that left the list.
    pub removed: Vec<String>,
    /// The rows that stay: what they received could not be recycled, or they are not finished.
    pub kept: Vec<String>,
    /// What happened, for the notice: "Moved 3 items to the Recycle Bin".
    pub notice: String,
}

/// What a delete does with one row.
enum Fate {
    /// Only leaves the list.
    Unlist,
    /// What it saved at this path goes to the Recycle Bin first, if it is still there.
    Recycle(PathBuf, Saved),
    /// A newer save took its path: it leaves the list, and whatever is there stays.
    Replaced(PathBuf),
    /// Stays, for this reason.
    Keep(&'static str),
}

/// How one row's delete ended.
enum Ended {
    Moved,
    Unlisted,
    /// Left the list; the item at its path is not its own and stayed.
    LeftAlone,
    Kept(String),
}

/// What a deleted failed or cancelled received row leaves behind: the save roots it used, its
/// key, whether it is a folder, the members it saved (file keys), and whether it only left the
/// list (so a discarded partial is what the notice tells).
struct Leftover {
    roots: Vec<PathBuf>,
    key: [u8; 16],
    folder: bool,
    members: Vec<String>,
    only_unlisted: bool,
}

/// What a delete could not drop at once (its save root is on a network share or a missing drive):
/// tried again at the hourly sweep, kept in `transfers.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cleanup {
    root: PathBuf,
    /// The row's key (hex).
    key: String,
    folder: bool,
    /// The members it saved (file keys), whose "received" marks go too.
    members: Vec<String>,
    /// When it was left for later (unix seconds): after 7 days it is given up.
    since: u64,
}

/// The keys of the rows a delete works on, marked in the list so their offers are turned away;
/// unmarked when it ends, even by a panic.
struct Marked<'a> {
    transfers: &'a Mutex<Book>,
    keys: Vec<[u8; 16]>,
}

impl Drop for Marked<'_> {
    fn drop(&mut self) {
        if !self.keys.is_empty() {
            let mut book = lock(self.transfers);
            for key in &self.keys {
                book.deleting.remove(key);
            }
        }
    }
}

/// Why a row stays when its drive or share cannot be reached.
const NOT_AVAILABLE: &str = "its drive is not available";

/// Why a row stays that is not finished.
const STILL_RUNNING: &str = "still in progress";

/// Why a row stays that started again while the delete ran.
const STARTED_AGAIN: &str = "it started again";

/// Two paths as Windows compares them: without regard to case.
fn same_path(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// How many names a notice lists before "and N more".
const NAMED: usize = 3;

/// What a delete did, for its notice.
#[derive(Debug, Default)]
struct Tally {
    recycled: usize,
    /// Failed or cancelled received rows whose partial download was discarded.
    discarded: usize,
    /// Rows that only left the list.
    unlisted: usize,
    /// Rows that left the list while another item at their path stayed.
    left_alone: Vec<String>,
    /// Rows that stay, with why.
    kept: Vec<(String, String)>,
}

/// "a", "a and b", "a, b and c".
fn join_and(parts: &[String]) -> String {
    match parts.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => parts.concat(),
    }
}

/// At most `NAMED` of `names`, then "N more".
fn named(names: &[String]) -> String {
    let mut shown: Vec<String> = names.iter().take(NAMED).cloned().collect();
    if names.len() > NAMED {
        shown.push(format!("{} more", names.len() - NAMED));
    }
    join_and(&shown)
}

/// "Moved 3 items to the Recycle Bin, discarded 1 partial download and removed 2 from the list",
/// then the rows whose path holds another item now ("Left alone: report.pdf (another item is
/// there now)"), then what stayed and why ("Not moved: a.pdf (it is open in another program)").
/// Without `recycle` the rows only left the list, and what stayed is "Not removed".
fn delete_notice(recycle: bool, tally: &Tally) -> String {
    let count = |n: usize, one: &str| match n {
        1 => format!("1 {one}"),
        n => format!("{n} {one}s"),
    };
    let mut done = Vec::new();
    if tally.recycled > 0 {
        done.push(format!(
            "moved {} to the Recycle Bin",
            count(tally.recycled, "item")
        ));
    }
    if tally.discarded > 0 {
        done.push(format!(
            "discarded {}",
            count(tally.discarded, "partial download")
        ));
    }
    let unlisted = tally.unlisted + tally.left_alone.len();
    if unlisted > 0 {
        done.push(if done.is_empty() {
            format!("removed {} from the list", count(unlisted, "item"))
        } else {
            format!("removed {unlisted} from the list")
        });
    }
    let done = (!done.is_empty()).then(|| {
        let text = join_and(&done);
        let mut chars = text.chars();
        chars.next().map_or_else(String::new, |first| {
            first.to_uppercase().chain(chars).collect::<String>()
        })
    });
    let left_alone = (!tally.left_alone.is_empty()).then(|| {
        let there = if tally.left_alone.len() == 1 {
            "another item is there now"
        } else {
            "other items are there now"
        };
        format!("Left alone: {} ({there})", named(&tally.left_alone))
    });
    let stayed = (!tally.kept.is_empty()).then(|| {
        let what = match (recycle, tally.recycled) {
            (false, _) => "Not removed",
            (true, 0) => "Not moved to the Recycle Bin",
            (true, _) => "Not moved",
        };
        let reasons: Vec<String> = tally
            .kept
            .iter()
            .map(|(name, why)| format!("{name} ({why})"))
            .collect();
        format!("{what}: {}", named(&reasons))
    });
    done.into_iter()
        .chain(left_alone)
        .chain(stayed)
        .collect::<Vec<_>>()
        .join(". ")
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
    notes: Vec<Note>,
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
    /// The keys of incoming rows a delete is working on: their offers are turned away meanwhile.
    deleting: BTreeSet<[u8; 16]>,
    /// What deletes left for later in save roots that could not be cleaned at once.
    cleanups: Vec<Cleanup>,
    batches: Vec<Batch>,
    /// When the user last looked at the transfers (unix seconds): what arrived since is new.
    viewed_at: u64,
    save_due: bool,
    last_save: Option<Instant>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    next_row: u64,
    /// A list from before 0.6.1 counts as seen.
    #[serde(default = "now_secs")]
    viewed_at: u64,
    #[serde(default)]
    rows: Vec<StoredRow>,
    #[serde(default)]
    cleanups: Vec<Cleanup>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredRow {
    row: TransferRow,
    key: String,
    source: Option<String>,
    #[serde(default)]
    sent: Vec<String>,
    #[serde(default)]
    identity: Option<Identity>,
    #[serde(default)]
    roots: Vec<String>,
    #[serde(default)]
    replaced: bool,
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
            viewed_at: stored.viewed_at,
            cleanups: stored.cleanups,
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
                identity: stored.identity,
                roots: stored.roots.into_iter().map(PathBuf::from).collect(),
                replaced: stored.replaced,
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
            viewed_at: self.viewed_at,
            cleanups: self.cleanups.clone(),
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
                    identity: e.identity.clone(),
                    roots: e
                        .roots
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                    replaced: e.replaced,
                })
                .collect(),
        }
    }

    fn entry(&mut self, num: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.num == num)
    }

    /// Whether an incoming row newer than `e` saved at `path`.
    fn claimed(&self, e: &Entry, path: &str) -> bool {
        self.entries.iter().any(|newer| {
            newer.num > e.num
                && newer.source.is_none()
                && newer
                    .row
                    .path
                    .as_deref()
                    .is_some_and(|p| same_path(p, path))
        })
    }

    /// What deleting `e` does with it.
    fn fate(&self, e: &Entry, recycle: bool) -> Fate {
        let row = &e.row;
        if !row.state.is_final() {
            return Fate::Keep(STILL_RUNNING);
        }
        let saves = row.direction == Direction::In && (row.state == RowState::Done || e.folder());
        if !(recycle && saves) {
            return Fate::Unlist;
        }
        let Some(path) = row.path.as_deref() else {
            return Fate::Keep("its location is unknown");
        };
        if e.replaced || self.claimed(e, path) {
            return Fate::Replaced(PathBuf::from(path));
        }
        Fate::Recycle(
            PathBuf::from(path),
            Saved {
                identity: e.identity.clone(),
                size: (!e.folder()).then_some(row.total_bytes),
                started_at: row.started_at,
                finished_at: row.finished_at,
            },
        )
    }

    /// Row `num` saved at `path`: whatever an older incoming row saved there is gone, and what is
    /// there now is not that row's, whether or not row `num` stays in the list.
    fn claim_path(&mut self, num: u64, path: &str) {
        for e in &mut self.entries {
            if e.num != num
                && e.source.is_none()
                && e.row.path.as_deref().is_some_and(|p| same_path(p, path))
            {
                e.replaced = true;
                self.save_due = true;
            }
        }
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
                fx.notes.push(Note::Send(format!(
                    "Sending {} to {}",
                    describe(&rows),
                    batch.peer
                )));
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
                fx.notes.push(Note::Send(format!(
                    "Sent {} to {}",
                    describe(&rows),
                    batch.peer
                )));
            } else {
                fx.notes.push(Note::Send(format!(
                    "Could not send {} to {}",
                    describe(&failed),
                    batch.peer
                )));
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
                fx.notes.push(Note::Send(full_list(refused)));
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
                    identity: None,
                    roots: Vec::new(),
                    replaced: false,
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
                    fx.notes.push(Note::Send(format!(
                        "Will send {} when {target} connects",
                        describe(&rows)
                    )));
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
            if book.deleting.contains(&key) {
                // It got past the offer check just as a delete took its row: it stops here.
                fx.stops.push((
                    Direction::In,
                    generation,
                    StopTarget::One(*transfer_id),
                    false,
                ));
                drop(book);
                self.apply(fx);
                return;
            }
            let existing = book
                .entries
                .iter()
                .find(|e| e.source.is_none() && e.key == key)
                .map(|e| e.num);
            // A member's folder is `Folders\<name>\...`; the folder's own directory item is
            // `Folders\<name>` itself. A folder row follows the root of its latest attempt.
            let root = current_root(&self.save_root);
            let folder = group
                .as_ref()
                .map(|_| placement.dirs.get(1).unwrap_or(&placement.name));
            let folder_path = folder.map(|f| {
                root.join(synk_core::transfer::FOLDERS_DIR)
                    .join(f)
                    .to_string_lossy()
                    .into_owned()
            });
            let num = existing.unwrap_or_else(|| {
                let num = book.next_num();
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
                    path: folder_path.clone(),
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
                    identity: None,
                    roots: Vec::new(),
                    replaced: false,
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
                // (offered again after its verdict was lost), do not reopen a finished row, nor
                // move it or change what it is known to have saved.
                let nothing_to_receive = *kind == TransferKind::Directory
                    || (*kind == TransferKind::File && *resumable_bytes == *size);
                if !(e.row.state == RowState::Done && nothing_to_receive) {
                    if !e.roots.contains(&root) {
                        e.roots.push(root);
                    }
                    // What it saves now is recorded again when it ends.
                    e.identity = None;
                    if folder_path.is_some() {
                        // It saves into this folder now, whatever an older mark said.
                        e.row.path.clone_from(&folder_path);
                        e.replaced = false;
                    }
                    e.set_state(RowState::Active, None, &mut fx);
                    if let Some(path) = &folder_path {
                        book.claim_path(num, path);
                    }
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
        let path = path.to_string_lossy().into_owned();
        let Some(e) = book.entry(owner.row) else {
            return;
        };
        if !e.folder() {
            // Its own save: what is at its path now is its own, whatever an older mark said.
            e.row.path = Some(path.clone());
            e.replaced = false;
            book.claim_path(owner.row, &path);
        }
    }

    /// A session became live: queued sends start on it.
    pub(crate) fn on_session_started(self: &Arc<Self>, session: &ActiveSession) {
        *lock(&self.last_peer) = Some(session.device_name.clone());
        self.note_helper_session();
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

    /// `pause`, `resume`, `cancel`, `retry`, `remove`, `open`, `reveal` or `copy` the row `id`.
    /// Blocking: a copied picture is decoded here.
    pub(crate) fn transfer_action(self: &Arc<Self>, id: &str, action: &str) -> Result<(), String> {
        if action == "copy" {
            return self.copy_received(&[id.to_owned()]);
        }
        let live_session = self.sessions.is_active();
        let waiting_for = self.waiting_for();
        let mut fx = Effects::default();
        let mut open = None;
        let mut leftover = None;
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
                        leftover = Some(Leftover {
                            roots: e.roots_or(current_root(&self.save_root)),
                            key: e.key,
                            folder: e.folder(),
                            members: Vec::new(),
                            only_unlisted: false,
                        });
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
                ("open" | "reveal", RowState::Done) => {
                    let path = e
                        .row
                        .path
                        .clone()
                        .map(PathBuf::from)
                        .or_else(|| e.source.clone());
                    open = Some((action == "reveal", path));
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
        if let Some(leftover) = leftover {
            self.clean_up(vec![leftover]);
        }
        if let Some((reveal, path)) = open {
            let path = path.ok_or("The file's location is unknown")?;
            // Explorer opens and closes a window when the path is gone, and says nothing.
            if !path.exists() {
                let name = path.file_name().unwrap_or(path.as_os_str());
                return Err(super::received::missing(&name.to_string_lossy()));
            }
            crate::commands::open_path(&path, reveal).map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    /// Take the finished rows `ids` off the list. With `recycle`, what a received row saved goes to
    /// the Recycle Bin first (a folder as one item, a failed or cancelled folder with the files it
    /// already has), and a failed or cancelled received row drops what it kept for a resume in
    /// every save root it used, since nothing will resume it now; a sent row only leaves the list,
    /// so a send never touches the original. An item is taken only when it is the one the row
    /// saved: one that is gone just leaves the list, and one that another item took the place of
    /// (a newer save, the user's own) is left alone and named. One that cannot be recycled, or
    /// whose drive cannot be reached, keeps its row and is named in the notice, as is a row that
    /// is not finished or starts again meanwhile. While it runs the phone cannot send these rows
    /// again. One delete at a time. Blocking: the Recycle Bin is used outside the list's lock.
    pub(crate) fn delete_transfers(
        &self,
        ids: &[String],
        recycle: bool,
        bin: &dyn RecycleBin,
    ) -> Deleted {
        let _one_at_a_time = lock(&self.deleting);
        let mut marked = Marked {
            transfers: &self.transfers,
            keys: Vec::new(),
        };
        let plan: Vec<(String, String, Fate)> = {
            let mut guard = lock(&self.transfers);
            let book = &mut *guard;
            let rows: Vec<&Entry> = ids
                .iter()
                .filter_map(|id| book.entries.iter().find(|e| e.row.id == *id))
                .collect();
            let plan = rows
                .iter()
                .map(|e| (e.row.id.clone(), e.row.name.clone(), book.fate(e, recycle)))
                .collect();
            if recycle {
                marked.keys = rows
                    .iter()
                    .filter(|e| e.source.is_none() && e.row.state.is_final())
                    .map(|e| e.key)
                    .collect();
            }
            book.deleting.extend(marked.keys.iter().copied());
            drop(guard);
            plan
        };
        let ended: Vec<(String, String, Ended)> = plan
            .into_iter()
            .map(|(id, name, fate)| {
                let end = match fate {
                    Fate::Unlist => Ended::Unlisted,
                    Fate::Keep(why) => Ended::Kept(why.to_owned()),
                    Fate::Replaced(path) => {
                        if fs::symlink_metadata(&path).is_ok() {
                            Ended::LeftAlone
                        } else {
                            Ended::Unlisted
                        }
                    }
                    Fate::Recycle(path, saved) => self.recycle_row(&id, &path, &saved, bin),
                };
                (id, name, end)
            })
            .collect();
        let mut tally = Tally::default();
        let mut kept = Vec::new();
        let (removed, leftovers): (Vec<String>, Vec<Leftover>) = {
            let mut guard = lock(&self.transfers);
            let book = &mut *guard;
            let current = current_root(&self.save_root);
            let mut removed = Vec::new();
            let mut leftovers = Vec::new();
            for (id, name, end) in ended {
                let entry = book.entries.iter().find(|e| e.row.id == id);
                let why = match (&end, entry) {
                    (Ended::Kept(why), _) => Some(why.clone()),
                    (_, Some(e)) if !e.row.state.is_final() => Some(STARTED_AGAIN.to_owned()),
                    _ => None,
                };
                if let Some(why) = why {
                    tally.kept.push((name, why));
                    kept.push(id);
                    continue;
                }
                if let Some(e) = entry.filter(|e| {
                    recycle && e.row.direction == Direction::In && e.row.state != RowState::Done
                }) {
                    leftovers.push(Leftover {
                        roots: e.roots_or(current.clone()),
                        key: e.key,
                        folder: e.folder(),
                        members: if e.folder() {
                            e.sent.iter().cloned().collect()
                        } else {
                            Vec::new()
                        },
                        only_unlisted: matches!(end, Ended::Unlisted),
                    });
                }
                match end {
                    Ended::Moved => tally.recycled += 1,
                    Ended::LeftAlone => tally.left_alone.push(name),
                    // (A kept row went on above.)
                    Ended::Unlisted | Ended::Kept(_) => tally.unlisted += 1,
                }
                removed.push(id);
            }
            let gone: Vec<u64> = book
                .entries
                .iter()
                .filter(|e| removed.contains(&e.row.id))
                .map(|e| e.num)
                .collect();
            book.entries.retain(|e| !gone.contains(&e.num));
            book.owners.retain(|_, o| !gone.contains(&o.row));
            book.save_due |= !gone.is_empty();
            drop(guard);
            (removed, leftovers)
        };
        // Their partials and names go, and their members are no longer "received", so a retry
        // from the phone fills one new folder. Off the list's lock, while their keys are still
        // marked, so no retry can start on them meanwhile.
        let discarded = self.clean_up(leftovers);
        tally.discarded += discarded;
        tally.unlisted -= discarded;
        {
            let mut book = lock(&self.transfers);
            for key in marked.keys.drain(..) {
                book.deleting.remove(&key);
            }
        }
        if !removed.is_empty() {
            self.notify_ui();
        }
        Deleted {
            notice: delete_notice(recycle, &tally),
            removed,
            kept,
        }
    }

    /// Move what row `id` saved at `path` to the Recycle Bin, if it is still that item and the
    /// row has not started again.
    fn recycle_row(&self, id: &str, path: &Path, saved: &Saved, bin: &dyn RecycleBin) -> Ended {
        match find(path, saved) {
            Ok(Found::Gone) => Ended::Unlisted,
            Ok(Found::Other) => Ended::LeftAlone,
            Ok(Found::Unreachable) => Ended::Kept(NOT_AVAILABLE.to_owned()),
            Ok(Found::Same) if self.running(id) => Ended::Kept(STARTED_AGAIN.to_owned()),
            Ok(Found::Same) => match bin.recycle(path) {
                Ok(()) => Ended::Moved,
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ended::Unlisted,
                Err(err) => {
                    debug!(path = %path.display(), error = %err, "not moved to the Recycle Bin");
                    Ended::Kept(err.to_string())
                }
            },
            Err(err) => Ended::Kept(err.to_string()),
        }
    }

    /// Drop what `leftovers` kept for a resume: at once in save roots on a local drive that is
    /// there, later (`retry_cleanups`) in the others, so a network share or a missing drive never
    /// holds anything up. Without the list's lock. Returns how many rows that only left the list
    /// had a partial download dropped now.
    fn clean_up(&self, leftovers: Vec<Leftover>) -> usize {
        let mut discarded = 0;
        let mut later = Vec::new();
        for leftover in leftovers {
            let mut dropped = false;
            for root in &leftover.roots {
                if on_local_drive(root) {
                    dropped |= discard_partials(root, &leftover.key, leftover.folder);
                    forget_received(root, &leftover.members);
                } else {
                    later.push(Cleanup {
                        root: root.clone(),
                        key: hex(&leftover.key),
                        folder: leftover.folder,
                        members: leftover.members.clone(),
                        since: now_secs(),
                    });
                }
            }
            if dropped && leftover.only_unlisted {
                discarded += 1;
            }
        }
        if !later.is_empty() {
            let mut book = lock(&self.transfers);
            book.cleanups.extend(later);
            book.save_due = true;
        }
        discarded
    }

    /// Try again what deletes left for later, on the sweep's own thread (asking a network share
    /// may wait for its timeout). An entry goes once its drive is there, when a row of its key is
    /// back (the partials there are that row's now), or after 7 days.
    pub(crate) fn retry_cleanups(&self) {
        let due: Vec<(Cleanup, [u8; 16])> = {
            let mut guard = lock(&self.transfers);
            let book = &mut *guard;
            let now = now_secs();
            let mut due = Vec::new();
            for cleanup in std::mem::take(&mut book.cleanups) {
                let key = unhex(&cleanup.key);
                let back = key.is_some_and(|key| {
                    book.entries
                        .iter()
                        .any(|e| e.source.is_none() && e.key == key)
                });
                let stale = now.saturating_sub(cleanup.since) > PARTIAL_MAX_AGE.as_secs();
                match key {
                    Some(key) if !back && !stale => {
                        book.deleting.insert(key);
                        due.push((cleanup, key));
                    }
                    _ => book.save_due = true,
                }
            }
            drop(guard);
            due
        };
        let mut later = Vec::new();
        for (cleanup, key) in &due {
            if cleanup.root.ancestors().last().is_some_and(Path::is_dir) {
                discard_partials(&cleanup.root, key, cleanup.folder);
                forget_received(&cleanup.root, &cleanup.members);
            } else {
                later.push(cleanup.clone());
            }
        }
        let mut book = lock(&self.transfers);
        for (_, key) in &due {
            book.deleting.remove(key);
        }
        book.save_due |= later.len() != due.len();
        book.cleanups.extend(later);
    }

    /// Whether row `id` is listed and no longer finished, or has a transfer open.
    fn running(&self, id: &str) -> bool {
        lock(&self.transfers)
            .entries
            .iter()
            .any(|e| e.row.id == id && (!e.row.state.is_final() || e.live > 0))
    }

    /// Whether a delete is working on the incoming row with `key`: its offers are turned away.
    pub(crate) fn being_deleted(&self, key: &[u8; 16]) -> bool {
        lock(&self.transfers).deleting.contains(key)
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

    /// The received row `id` once it is done; without a path when another item took its place.
    pub(crate) fn received_row(&self, id: &str) -> Option<TransferRow> {
        let book = lock(&self.transfers);
        let done = |e: &&Entry| {
            e.row.id == id && e.row.direction == Direction::In && e.row.state == RowState::Done
        };
        book.entries.iter().find(done).map(|e| TransferRow {
            path: e.row.path.clone().filter(|_| !e.replaced),
            ..e.row.clone()
        })
    }

    /// When the user last looked at the transfers (unix seconds).
    pub(crate) fn transfers_viewed_at(&self) -> u64 {
        lock(&self.transfers).viewed_at
    }

    /// The user is looking at the transfers: nothing in the list is new any more, and the
    /// notifications about transfers go.
    pub(crate) fn mark_transfers_viewed(&self) {
        let mut book = lock(&self.transfers);
        // A row can have finished later than now: the clock was moved back since.
        let finished = book.entries.iter().filter_map(|e| e.row.finished_at);
        let seen = finished.fold(now_secs(), u64::max);
        let moved = book.viewed_at != seen;
        book.viewed_at = seen;
        book.save_due |= moved;
        drop(book);
        self.notifier().tell(Note::Viewed);
        if moved {
            self.notify_ui();
        }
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
        // Before the rows: the window answers a row it shows with `Note::Viewed`.
        if !fx.notes.is_empty() {
            let notifier = self.notifier();
            for note in fx.notes {
                notifier.tell(note);
            }
        }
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
        if fx.refresh {
            self.notify_ui();
        }
    }
}

/// The transfer list's file in the data folder.
pub(crate) const TRANSFERS_FILE: &str = "transfers.toml";

impl DaemonState {
    /// Mark row `id` replaced, as a newer save at its path does.
    #[cfg(test)]
    pub(crate) fn mark_replaced(&self, id: &str) {
        let mut book = lock(&self.transfers);
        if let Some(e) = book.entries.iter_mut().find(|e| e.row.id == id) {
            e.replaced = true;
        }
        drop(book);
    }

    /// The save roots deletes left for later.
    #[cfg(test)]
    pub(crate) fn cleanups_left(&self) -> Vec<PathBuf> {
        lock(&self.transfers)
            .cleanups
            .iter()
            .map(|c| c.root.clone())
            .collect()
    }

    /// Drop row `id`'s file ID, as a save on FAT or exFAT records none.
    #[cfg(test)]
    pub(crate) fn forget_file_id(&self, id: &str) {
        let mut book = lock(&self.transfers);
        let identity = book
            .entries
            .iter_mut()
            .find(|e| e.row.id == id)
            .and_then(|e| e.identity.as_mut());
        if let Some(identity) = identity {
            identity.id = None;
        }
        drop(book);
    }

    /// What row `id` recorded it saved.
    #[cfg(test)]
    pub(crate) fn identity_of(&self, id: &str) -> Option<Identity> {
        lock(&self.transfers)
            .entries
            .iter()
            .find(|e| e.row.id == id)
            .and_then(|e| e.identity.clone())
    }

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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::files::identity::missing_drive;
    use crate::notify::Click;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("synk-hub-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("downloads").join("Documents")).unwrap();
        TempDir(dir)
    }

    /// Moves what it is given into its own folder, and records it.
    struct Bin(PathBuf, Mutex<Vec<PathBuf>>);

    impl RecycleBin for Bin {
        fn recycle(&self, path: &Path) -> io::Result<()> {
            lock(&self.1).push(path.to_owned());
            fs::create_dir_all(&self.0)?;
            fs::rename(path, self.0.join(path.file_name().unwrap()))
        }
    }

    /// A done received file as a list from before 0.4.0 keeps it: no identity, no root.
    fn received(num: u64, path: &Path, size: u64) -> StoredRow {
        let finished = now_secs() + 60;
        StoredRow {
            row: TransferRow {
                id: format!("t-{num}"),
                direction: Direction::In,
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                category: "documents".into(),
                files: 1,
                total_bytes: size,
                done_bytes: size,
                bytes_per_sec: 0,
                eta_secs: None,
                state: RowState::Done,
                reason: None,
                path: Some(path.to_string_lossy().into_owned()),
                peer: "Test Phone".into(),
                started_at: finished - 120,
                finished_at: Some(finished),
            },
            key: hex(&[u8::try_from(num).unwrap(); 16]),
            source: None,
            sent: Vec::new(),
            identity: None,
            roots: Vec::new(),
            replaced: false,
        }
    }

    /// A daemon whose saved list holds `rows`, newest first.
    fn daemon(dir: &Path, rows: Vec<StoredRow>) -> Arc<DaemonState> {
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        let stored = Stored {
            next_row: 10,
            viewed_at: 0,
            rows,
            cleanups: Vec::new(),
        };
        fs::write(data.join(TRANSFERS_FILE), toml::to_string(&stored).unwrap()).unwrap();
        DaemonState::with_dirs(data, dir.join("downloads")).unwrap()
    }

    /// A row from before 0.4.0 has no identity to check, but a newer row saved to its path
    /// means its own file is gone: the newer file stays, even when it looks like the old one.
    #[test]
    fn a_path_a_newer_row_saved_to_is_left_alone() {
        let dir = temp("claim");
        let path = dir.0.join("downloads").join("Documents").join("report.pdf");
        fs::write(&path, b"NEW").unwrap();
        let state = daemon(&dir.0, vec![received(2, &path, 3), received(1, &path, 3)]);
        let bin = Bin(dir.0.join("bin"), Mutex::default());
        let deleted = state.delete_transfers(&["t-1".into()], true, &bin);
        assert_eq!(
            deleted.notice,
            "Removed 1 item from the list. Left alone: report.pdf (another item is there now)"
        );
        assert_eq!(*lock(&bin.1), Vec::<PathBuf>::new());
        assert_eq!(fs::read(&path).unwrap(), b"NEW");
        assert_eq!(state.transfer_rows().len(), 1);
    }

    fn new_rows(state: &DaemonState) -> Vec<String> {
        let viewed_at = state.transfers_viewed_at();
        (state.transfer_rows().into_iter())
            .filter(|r| r.state == RowState::Done && r.finished_at > Some(viewed_at))
            .map(|r| r.id)
            .collect()
    }

    /// What arrived since the user last looked stays new across restarts, until the user looks; a
    /// list from before 0.6.1 has nothing new.
    #[test]
    fn a_received_row_is_new_until_the_transfers_are_viewed_across_restarts() {
        let dir = temp("viewed");
        let path = dir.0.join("a.pdf");
        let mut row = received(1, &path, 3);
        row.row.finished_at = Some(now_secs() - 60);
        let state = daemon(&dir.0, vec![row]);
        let restart = |state: &DaemonState| {
            state.save_transfers().unwrap();
            DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap()
        };
        assert_eq!(new_rows(&state), ["t-1"]);
        let state = restart(&state);
        assert_eq!(new_rows(&state), ["t-1"]);

        let told = Arc::new(Told::default());
        state.set_notifier(told.clone());
        state.mark_transfers_viewed();
        assert_eq!(*lock(&told.0), [Note::Viewed]);
        assert_eq!(new_rows(&state), Vec::<String>::new());
        assert_eq!(
            state.snapshot().transfers_viewed_at,
            state.transfers_viewed_at()
        );
        assert_eq!(new_rows(&restart(&state)), Vec::<String>::new());

        let file = dir.0.join("data").join(TRANSFERS_FILE);
        let text = fs::read_to_string(&file).unwrap();
        let line = format!("viewed_at = {}\n", state.transfers_viewed_at());
        assert!(text.contains(&line));
        fs::write(&file, text.replace(&line, "")).unwrap();
        let old = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
        assert_eq!(new_rows(&old), Vec::<String>::new());
    }

    /// A row that finished before the clock was moved back is seen once the user looked, not new for
    /// as long as the clock was ahead.
    #[test]
    fn a_row_from_before_the_clock_moved_back_is_seen_too() {
        let dir = temp("clock");
        let mut row = received(1, &dir.0.join("a.pdf"), 3);
        row.row.finished_at = Some(now_secs() + 3600);
        let state = daemon(&dir.0, vec![row]);
        assert_eq!(new_rows(&state), ["t-1"]);
        state.mark_transfers_viewed();
        assert_eq!(new_rows(&state), Vec::<String>::new());
    }

    #[derive(Default)]
    struct Told(Mutex<Vec<Note>>);

    impl crate::notify::Notifier for Told {
        fn tell(&self, note: Note) {
            lock(&self.0).push(note);
        }
    }

    /// Whatever a notification names, only received rows that are done and still have their own file
    /// are acted on; anything else opens the window on the transfers, once.
    #[test]
    fn a_click_acts_on_received_rows_that_are_still_there_and_otherwise_shows_the_transfers() {
        let dir = temp("click");
        let path = dir.0.join("gone.pdf");
        let mut sent = received(2, &dir.0, 3);
        sent.row.direction = Direction::Out;
        sent.source = Some(dir.0.to_string_lossy().into_owned());
        let mut taken = received(4, &dir.0, 3);
        taken.replaced = true;
        let mut sent_and_gone = received(5, &path, 3);
        sent_and_gone.row.direction = Direction::Out;
        sent_and_gone.row.path = None;
        sent_and_gone.source = Some(path.to_string_lossy().into_owned());
        let rows = vec![
            received(1, &path, 3),
            sent,
            failed(3, &[]),
            taken,
            sent_and_gone,
        ];
        let state = daemon(&dir.0, rows);
        for (id, why) in [
            ("t-1", "gone.pdf may have been renamed or deleted"),
            ("t-2", "That transfer is no longer listed"),
            ("t-3", "That transfer is no longer listed"),
            ("t-9", "That transfer is no longer listed"),
            ("", "That transfer is no longer listed"),
            (r"C:\Windows", "That transfer is no longer listed"),
        ] {
            assert_eq!(state.copy_received(&[id.into()]).unwrap_err(), why, "{id}");
            for click in [Click::Copy(vec![id.into()]), Click::Folder(vec![id.into()])] {
                state.on_click(&click);
                assert!(state.take_transfers_asked(), "{click:?}");
                assert!(!state.take_transfers_asked(), "asked once");
            }
        }
        let replaced = state.transfer_action("t-4", "copy").unwrap_err();
        assert!(
            replaced.ends_with("may have been renamed or deleted"),
            "{replaced}"
        );
        for id in ["t-1", "t-5"] {
            for action in ["open", "reveal"] {
                assert_eq!(
                    state.transfer_action(id, action).unwrap_err(),
                    "gone.pdf may have been renamed or deleted"
                );
            }
        }
        state.on_click(&Click::Open);
        assert!(!state.take_transfers_asked());
        state.on_click(&Click::Transfers);
        assert!(state.take_transfers_asked());
    }

    /// A failed received file as the list keeps it, with the save roots its attempts used.
    fn failed(num: u64, roots: &[&Path]) -> StoredRow {
        let mut stored = received(num, Path::new("unused.mov"), 3);
        stored.row.state = RowState::Failed;
        stored.row.path = None;
        stored.roots = roots
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect();
        stored
    }

    /// A partial download of the file `num` in `root`.
    fn partial(root: &Path, num: u64) -> PathBuf {
        let area = root.join(crate::files::receiver::PARTIAL_DIR);
        fs::create_dir_all(&area).unwrap();
        let stem = area.join(hex(&[u8::try_from(num).unwrap(); 16]));
        fs::write(stem.with_extension("part"), b"half").unwrap();
        fs::write(stem.with_extension("rec"), b"record").unwrap();
        stem.with_extension("part")
    }

    /// Partials in a save root on a drive that is not there are left for later and the delete
    /// goes on: those in a root that is there go at once, the others are tried again later.
    #[test]
    fn a_cleanup_on_a_drive_that_is_not_there_waits_for_later() {
        let dir = temp("later");
        let here = dir.0.join("downloads");
        let away = missing_drive().join("Synk");
        let part = partial(&here, 1);
        let state = daemon(&dir.0, vec![failed(1, &[&away, &here])]);
        let bin = Bin(dir.0.join("bin"), Mutex::default());
        let deleted = state.delete_transfers(&["t-1".into()], true, &bin);
        assert_eq!(deleted.notice, "Discarded 1 partial download");
        assert!(!part.exists());
        assert_eq!(state.cleanups_left(), std::slice::from_ref(&away));
        state.retry_cleanups();
        assert_eq!(
            state.cleanups_left(),
            [away],
            "its drive is still not there"
        );
    }

    /// What was left for later goes once its drive is there; an entry whose key has a row again
    /// (the partials are that row's now) or that waited 7 days is dropped without touching
    /// anything.
    #[test]
    fn a_cleanup_left_for_later_runs_once_its_drive_is_there() {
        let dir = temp("retry");
        let (back, again) = (dir.0.join("back"), dir.0.join("again"));
        let (done_part, kept_part) = (partial(&back, 1), partial(&again, 2));
        let left = |root: &Path, num: u64, since: u64| Cleanup {
            root: root.to_owned(),
            key: hex(&[u8::try_from(num).unwrap(); 16]),
            folder: false,
            members: Vec::new(),
            since,
        };
        let data = dir.0.join("data");
        fs::create_dir_all(&data).unwrap();
        let stored = Stored {
            next_row: 10,
            viewed_at: 0,
            rows: vec![failed(2, &[&again])],
            cleanups: vec![
                left(&back, 1, now_secs()),
                left(&again, 2, now_secs()),
                left(&missing_drive().join("Synk"), 3, now_secs() - 8 * 24 * 3600),
            ],
        };
        fs::write(data.join(TRANSFERS_FILE), toml::to_string(&stored).unwrap()).unwrap();
        let state = DaemonState::with_dirs(data, dir.0.join("downloads")).unwrap();
        state.retry_cleanups();
        assert!(!done_part.exists(), "its drive is there");
        assert!(kept_part.exists(), "a row of its key is back");
        assert_eq!(state.cleanups_left(), Vec::<PathBuf>::new());
    }

    /// A row whose drive is not there now keeps its row: its file may well be on that drive.
    #[test]
    fn a_row_on_a_drive_that_is_not_there_stays() {
        let dir = temp("away");
        let away = missing_drive()
            .join("Synk")
            .join("Documents")
            .join("away.pdf");
        let state = daemon(&dir.0, vec![received(1, &away, 3)]);
        let bin = Bin(dir.0.join("bin"), Mutex::default());
        let deleted = state.delete_transfers(&["t-1".into()], true, &bin);
        assert_eq!(
            deleted.notice,
            "Not moved to the Recycle Bin: away.pdf (its drive is not available)"
        );
        assert_eq!(deleted.kept, ["t-1"]);
        assert_eq!(state.transfer_rows().len(), 1);
        assert_eq!(*lock(&bin.1), Vec::<PathBuf>::new());
    }

    /// A row from before 0.4.0 takes its file when the file has the row's size and was there
    /// when the row finished; another file in its place just ends the row.
    #[test]
    fn a_row_from_before_0_4_0_takes_its_file_only_when_it_matches() {
        let dir = temp("old");
        let docs = dir.0.join("downloads").join("Documents");
        let (same, other) = (docs.join("same.pdf"), docs.join("other.pdf"));
        fs::write(&same, b"abc").unwrap();
        fs::write(&other, b"abc").unwrap();
        let state = daemon(&dir.0, vec![received(2, &other, 99), received(1, &same, 3)]);
        let bin = Bin(dir.0.join("bin"), Mutex::default());
        let deleted = state.delete_transfers(&["t-1".into(), "t-2".into()], true, &bin);
        assert_eq!(
            deleted.notice,
            "Moved 1 item to the Recycle Bin and removed 1 from the list. Left alone: other.pdf \
             (another item is there now)"
        );
        assert_eq!(*lock(&bin.1), [same]);
        assert_eq!(fs::read(&other).unwrap(), b"abc");
    }

    fn stayed(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), "why".to_owned()))
            .collect()
    }

    /// The notice counts what went to the Recycle Bin, what partial downloads were discarded
    /// and what only left the list, then names what was left alone and what stayed with its
    /// reason, at most three by name.
    #[test]
    fn a_delete_notice_counts_what_moved_and_names_what_stayed() {
        let names = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        let tally =
            |recycled, discarded, unlisted, left: &[&str], kept: Vec<(String, String)>| Tally {
                recycled,
                discarded,
                unlisted,
                left_alone: names(left),
                kept,
            };
        let cases = [
            (
                true,
                tally(1, 0, 0, &[], stayed(&[])),
                "Moved 1 item to the Recycle Bin",
            ),
            (
                true,
                tally(3, 0, 0, &[], stayed(&[])),
                "Moved 3 items to the Recycle Bin",
            ),
            (
                true,
                tally(3, 0, 2, &[], stayed(&[])),
                "Moved 3 items to the Recycle Bin and removed 2 from the list",
            ),
            (
                true,
                tally(3, 1, 2, &[], stayed(&[])),
                "Moved 3 items to the Recycle Bin, discarded 1 partial download and removed 2 \
                 from the list",
            ),
            (
                true,
                tally(0, 2, 0, &[], stayed(&[])),
                "Discarded 2 partial downloads",
            ),
            (
                true,
                tally(0, 0, 2, &[], stayed(&[])),
                "Removed 2 items from the list",
            ),
            (
                false,
                tally(0, 0, 1, &[], stayed(&[])),
                "Removed 1 item from the list",
            ),
            (
                true,
                tally(0, 0, 0, &["report.pdf"], stayed(&[])),
                "Removed 1 item from the list. Left alone: report.pdf (another item is there now)",
            ),
            (
                true,
                tally(1, 0, 0, &["a", "b"], stayed(&[])),
                "Moved 1 item to the Recycle Bin and removed 2 from the list. Left alone: a and b \
                 (other items are there now)",
            ),
            (
                true,
                tally(0, 0, 0, &[], stayed(&["a.pdf"])),
                "Not moved to the Recycle Bin: a.pdf (why)",
            ),
            (
                true,
                tally(0, 0, 1, &[], stayed(&["a", "b"])),
                "Removed 1 item from the list. Not moved to the Recycle Bin: a (why) and b (why)",
            ),
            (
                true,
                tally(2, 0, 0, &[], stayed(&["a", "b", "c", "d", "e"])),
                "Moved 2 items to the Recycle Bin. Not moved: a (why), b (why), c (why) and 2 more",
            ),
            (
                false,
                tally(0, 0, 1, &[], stayed(&["x"])),
                "Removed 1 item from the list. Not removed: x (why)",
            ),
        ];
        for (recycle, tally, want) in cases {
            assert_eq!(delete_notice(recycle, &tally), want);
        }
    }
}
