//! The file-transfer engine (wire protocol v3): resumable, pausable and verified, in both
//! directions, over the session's bulk lane.
//!
//! - `TransferSender` (async): pipelined offers, one file streaming at a time in offer order,
//!   resume from a verified prefix, pause and cancel.
//! - `TransferReceiver` (blocking, on the platform's worker thread): validates everything the
//!   peer sends and drives a platform `FileSink`; commits may finish asynchronously.
//! - Pieces of 4 MiB hashed with BLAKE3 (`PIECE_BYTES`), the resume record format, the name
//!   sanitizer's placement rules and categories, and the shared rate meter.
//!
//! One transfer is one file, directory or clipboard image. Its life on the wire:
//! sender `TransferOffer` (bulk) -> receiver `TransferAccept` or a refusing `TransferResult` (hi)
//! -> sender `TransferChunk`s from offset 0 or `resume_pieces * PIECE_BYTES`, then
//! `TransferComplete` (bulk) -> receiver `TransferResult` once the file is committed (hi).
//! Either side may end it early with `TransferStop` (pause keeps the partial, cancel drops it).
//! Resuming is a new offer with the same `file_key`.
//!
//! Flow control: the receiver reports what its sink has written (`TransferCredit`, hi lane, at
//! least every `CREDIT_EVERY` bytes and at the end of a file larger than that), and the sender
//! never has more than `CREDIT_WINDOW` file bytes out that are not reported written or ended by a
//! verdict or stop (a stop this side sends counts until the receiver answers it, as the stopped
//! file's chunks still wait in its queue), so a receiver whose disk is slower than the link paces
//! the sender instead of filling its queue. The rule for platforms:
//! the queue between a session's frame reader and its `TransferReceiver` holds at least
//! `RECEIVE_QUEUE_FRAMES` frames, so the reader never waits on file data and keys never queue
//! behind it.

mod hash;
mod place;
mod rate;
mod receiver;
mod resume;
mod sender;
mod source;

use std::sync::Arc;

pub use hash::{piece_count, Cv, PIECE_BYTES};
pub use place::{category_of, free_folder_name, Category, Placement, PlacementPolicy, FOLDERS_DIR};
pub use rate::RateMeter;
pub use receiver::{Commit, FileSink, Held, IncomingFile, Limits, TransferReceiver};
pub use resume::{RecordGroup, ResumeRecord};
pub use sender::{OutgoingFile, Stopped, TransferSender};
pub use source::{FileSource, Source};

use crate::protocol::{AskAction, ControlFrame, TransferGroup, TransferKind};

/// Offers a sender may have sent ahead of the file that is streaming.
pub const MAX_OFFERS_AHEAD: usize = 16;
/// Commits a receiver lets run while it goes on with the next file.
pub const MAX_COMMITS_IN_FLIGHT: usize = 8;
/// File bytes a sender may have sent that the receiver has not reported written, across the
/// session's transfers.
///
/// A key sent the same way waits behind every one of them still in flight (in sockets and Wi-Fi
/// queues, whose TCP stream it shares), so this bounds key delay during a transfer: about 35 ms
/// at 30 MB/s. It still covers a 30 MB/s link's bandwidth-delay product plus a report interval
/// while the credit loop's round trip stays under about 25 ms, so it does not slow that link.
pub const CREDIT_WINDOW: u64 = WINDOW_BYTES as u64;
const WINDOW_BYTES: usize = 1 << 20;
/// A receiver reports the bytes it has written at least this often.
///
/// It also reports the end of a file larger than this; a smaller file's bytes are released by its
/// verdict, so a folder of small files costs no extra frames.
pub const CREDIT_EVERY: u64 = 128 << 10;
// A window of a few report intervals keeps the sender streaming while it waits for the next
// report; a window at or below one interval would stall it until the file's verdict.
const _: () = assert!(CREDIT_WINDOW >= 4 * CREDIT_EVERY);
/// The fewest frames the queue in front of a `TransferReceiver` may hold: a window of chunks plus
/// the offers, completes, stops and short last chunks of the files pipelined with it.
pub const RECEIVE_QUEUE_FRAMES: usize =
    WINDOW_BYTES.div_ceil(crate::protocol::TRANSFER_CHUNK_BYTES) + 8 * MAX_OFFERS_AHEAD;
/// `TransferCredit::written` that answers a `TransferStop` from the sender: every chunk of that
/// transfer sent before the stop has passed the receiver. Until it arrives the sender keeps the
/// stopped transfer's unconfirmed bytes in its window, as they still wait in the receiver's queue.
pub(crate) const STOP_PASSED: u64 = u64::MAX;
/// Free space a receiver leaves untouched after the bytes an offer still needs.
///
/// A transfer never fills the disk (Android starts warning about low storage at about 500 MB): a
/// file that does not fit is refused before any data, and no other cap limits a file's size.
pub const FREE_MARGIN: u64 = 512 << 20;
/// Progress events per transfer are at least this far apart.
pub const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// Where a transfer stands, as the UIs show it (`queued` is the platform's own state).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    /// Bytes are flowing (sender: the file started streaming).
    Active,
    /// Stopped with the partial kept; a new offer for the same file resumes it.
    Paused,
    Done,
    Failed(String),
    /// Stopped with the partial discarded.
    Cancelled,
}

impl TransferState {
    /// True for every state after which nothing more happens to this transfer id.
    pub const fn is_final(&self) -> bool {
        !matches!(self, Self::Active)
    }
}

/// What the engine tells the platform about its transfers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEvent {
    /// The receiver accepted an offer: what a platform needs to show a new incoming row.
    Incoming {
        transfer_id: u64,
        kind: TransferKind,
        placement: Placement,
        size: u64,
        /// Bytes an earlier attempt left that this one may continue from, before they are
        /// re-hashed and checked against the sender's source: the transfer may still start over
        /// at 0. Where it really starts is the first `Progress` event's `done`.
        resumable_bytes: u64,
        group: Option<TransferGroup>,
    },
    /// At most once per `PROGRESS_EVERY` per transfer. `done` counts bytes from the start of the
    /// file, including a resumed prefix.
    Progress {
        transfer_id: u64,
        done: u64,
        total: u64,
        bytes_per_sec: u64,
    },
    State {
        transfer_id: u64,
        state: TransferState,
        /// The other device caused it (its stop, refusal or verdict).
        by_peer: bool,
    },
    /// Sender: the receiver asks to resume, retry or cancel the job for `key` (a `file_key`, or
    /// a folder's group key with `whole_group`). Offer it again (same keys, new transfer ids)
    /// for resume and retry, end the job for cancel, or answer `TransferSender::unavailable` when
    /// the job is gone. Anything of it the sender still held is already stopped for a cancel.
    /// A resume or retry is raised only when the sender holds nothing of that file or folder
    /// (queued, offered, streaming or awaiting its verdict), and once until the platform answers
    /// it by `send` or `unavailable` (or 10 s pass), so a repeated ask never brings a second offer.
    Asked {
        key: [u8; 16],
        whole_group: bool,
        action: AskAction,
    },
    /// Receiver: the sender could not do what `TransferReceiver::ask` asked, and says why.
    Unavailable {
        key: [u8; 16],
        whole_group: bool,
        reason: String,
    },
}

/// Receives the engine's events.
///
/// Called from the sender's tokio task, the receiver's thread, a re-hash thread and whichever
/// thread finishes a `Commit`, so keep it short and non-blocking (push into a channel).
pub type OnEvent = Arc<dyn Fn(TransferEvent) + Send + Sync>;

/// Sends the receiver's answers to the peer on the session's interactive (`hi`) lane.
///
/// Threading: it is called from the thread that drives the `TransferReceiver`, from the
/// receiver's re-hash thread (a plain thread), and from whichever thread calls `Commit::finish`,
/// which may be a platform's worker pool. It must therefore work on any of them, and it must never
/// drop a frame: a lost accept, result or stop leaves the sender waiting forever.
/// `mpsc::Sender::blocking_send` does that from a plain thread but panics on a tokio worker
/// thread, so a platform whose commits may finish inside a tokio task hands the frame to an
/// unbounded channel that a task forwards to the `hi` lane (its length is bounded by the
/// transfers in flight), not to `try_send`, which drops it when the lane is full.
pub type Replies = Arc<dyn Fn(ControlFrame) + Send + Sync>;

/// True for the frames a `TransferSender` handles: answers to our own offers (credit included),
/// and the receiver's requests.
pub const fn for_sender(frame: &ControlFrame) -> bool {
    match frame {
        ControlFrame::TransferAccept { .. }
        | ControlFrame::TransferResult { .. }
        | ControlFrame::TransferStop { .. }
        | ControlFrame::TransferCredit { .. } => true,
        ControlFrame::TransferAsk { action, .. } => !matches!(action, AskAction::Unavailable),
        _ => false,
    }
}

/// True for the frames a `TransferReceiver` handles: the peer's offers and their data, and its
/// answer to a request it could not do. A `TransferStop` is for both (each side ignores ids it
/// does not know).
pub const fn for_receiver(frame: &ControlFrame) -> bool {
    match frame {
        ControlFrame::TransferOffer { .. }
        | ControlFrame::TransferChunk { .. }
        | ControlFrame::TransferComplete { .. }
        | ControlFrame::TransferStop { .. } => true,
        ControlFrame::TransferAsk { action, .. } => matches!(action, AskAction::Unavailable),
        _ => false,
    }
}

/// The reason the peer is told: a sink's own words verbatim, with no internal prefix such as
/// "configuration error:", and never OS error text, which can name local paths.
pub(crate) fn reason_of(err: &crate::SynkError) -> String {
    use crate::SynkError;
    match err {
        SynkError::Io(e) if e.kind() == std::io::ErrorKind::StorageFull => "disk full".into(),
        SynkError::Io(_) => "i/o error".into(),
        SynkError::Refused(reason)
        | SynkError::Config(reason)
        | SynkError::Sanitize(reason)
        | SynkError::Protocol(reason)
        | SynkError::Transport(reason) => reason.clone(),
        other => other.to_string(),
    }
}
