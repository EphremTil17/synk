//! The per-session receive lanes. Frames from the phone are routed by kind before any work
//! (`server::handle_frame`): keys are handled on the session task, clipboard text and clipboard
//! images on the clipboard lane, and files and folders on the files lane, so a disk that falls
//! behind never holds up a keystroke or a copy. Commits run on the disk sink's pool, and the slow
//! clipboard steps (decoding and re-encoding an image, writing the system clipboard, saving an
//! image it cannot take) one at a time on a thread of their own.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use synk_core::error::{SynkError, SynkResult};
use synk_core::protocol::{AskAction, ControlFrame, TransferKind};
use synk_core::transfer::{
    Category, Commit, FileSink, Held, IncomingFile, Limits, OnEvent, TransferReceiver,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc as async_mpsc;
use tracing::{debug, error, warn};

use super::hub::{StopTarget, MAX_ROWS};
use super::server::Services;
use super::{lock, DaemonState};
use crate::clipboard::WindowsClipboard;
use crate::files::receiver::DiskPartial;
use crate::files::{image_extension, save_whole, DiskSink};
use crate::notify::Received;

pub(super) const MB: u64 = 1024 * 1024;

/// What the phone hears for a file or folder whose row is being deleted on the PC.
pub(crate) const BEING_DELETED: &str = "It is being deleted on the PC";

/// Clipboard jobs that may wait for the clipboard thread before a lane waits for it.
const CLIPBOARD_QUEUE: usize = 4;

/// What the session task hands to a lane.
pub(crate) enum WorkItem {
    /// A `Transfer*` frame for the lane's receiver.
    Transfer(ControlFrame),
    ClipboardText {
        text: String,
        sensitive: bool,
    },
    /// Nothing but a nudge: take the lane's controls now.
    Wake,
}

/// What this side asks of the files lane about incoming transfers.
pub(crate) enum Control {
    /// Stop an incoming transfer (pause or cancel).
    Stop { target: StopTarget, keep: bool },
    /// Ask the phone to send a file or folder again, or to end it (`TransferReceiver::ask`).
    Ask {
        key: [u8; 16],
        whole_group: bool,
        action: AskAction,
    },
}

/// The way to the files lane for controls. They never wait behind queued data (up to a credit
/// window of chunks for a slow disk): the lane takes them before its next item, and a wake-up
/// goes in its queue when there is room.
pub(crate) struct LaneControl {
    controls: mpsc::Sender<Control>,
    lane: async_mpsc::Sender<WorkItem>,
}

impl LaneControl {
    pub(crate) fn new(lane: async_mpsc::Sender<WorkItem>) -> (Self, Receiver<Control>) {
        let (controls, queue) = mpsc::channel();
        (Self { controls, lane }, queue)
    }

    pub(crate) fn send(&self, control: Control) {
        if self.controls.send(control).is_ok() {
            let _ = self.lane.try_send(WorkItem::Wake);
        }
    }
}

/// A clipboard write, kept in arrival order with every other one.
enum ClipboardJob {
    Text {
        text: String,
        sensitive: bool,
    },
    /// A clipboard image from the phone: saved as a file when the clipboard cannot take it.
    Image(Vec<u8>),
    /// A picture already saved as a file, also put on the clipboard if it can be.
    Copy {
        name: String,
        bytes: Vec<u8>,
    },
}

/// Writes what the phone sends onto the clipboard. Blocking.
pub(crate) trait ClipboardWriter: Send + Sync {
    fn write_text(&self, text: &str, sensitive: bool, auto_clear_secs: u32) -> SynkResult<()>;
    /// Returns the size of the sanitized PNG that was put on the clipboard.
    fn write_image(&self, raw: &[u8], max_bytes: usize) -> SynkResult<usize>;
}

/// The Windows clipboard.
pub(crate) struct SystemClipboard(pub WindowsClipboard);

impl ClipboardWriter for SystemClipboard {
    fn write_text(&self, text: &str, sensitive: bool, auto_clear_secs: u32) -> SynkResult<()> {
        self.0.write_remote_text(text, sensitive, auto_clear_secs)
    }

    fn write_image(&self, raw: &[u8], max_bytes: usize) -> SynkResult<usize> {
        self.0.write_remote_image(raw, max_bytes)
    }
}

/// How an incoming transfer is being received.
pub(super) enum Target {
    File(DiskPartial),
    /// A clipboard image too big for the clipboard limit: received as a file.
    ImageFile(DiskPartial),
    /// A clipboard image, buffered to be put on the clipboard.
    Image(Vec<u8>),
}

/// What a file being received is, for when it is saved.
#[derive(Debug, Clone, Copy)]
enum Saved {
    /// A file or folder member; `to_clipboard` for a picture the phone marked as a single image
    /// shared from another app, which also goes on the clipboard.
    File { to_clipboard: bool },
    /// A clipboard image kept as a file.
    Image,
}

type Kinds = Arc<Mutex<HashMap<u64, Saved>>>;

/// Where a transfer's bytes go, chosen by the offer's kind: files and folders to the save root,
/// clipboard images to memory (or, over the clipboard limit, to a file).
struct HostSink {
    state: Arc<DaemonState>,
    disk: DiskSink,
    kinds: Kinds,
    jobs: SyncSender<ClipboardJob>,
}

impl HostSink {
    fn new(
        state: &Arc<DaemonState>,
        services: &Arc<Services>,
        jobs: &SyncSender<ClipboardJob>,
    ) -> Self {
        let kinds = Kinds::default();
        let on_saved = {
            let (state, services, jobs, kinds) = (
                Arc::clone(state),
                Arc::clone(services),
                jobs.clone(),
                Arc::clone(&kinds),
            );
            Arc::new(move |id: u64, path: &Path| {
                let kind = lock(&kinds).remove(&id);
                if let Some(kind) = kind {
                    report_saved(&state, &services, &jobs, kind, id, path);
                }
            })
        };
        let disk = DiskSink::new(
            Arc::clone(&state.save_root),
            Arc::clone(&state.files_receive_enabled),
            services.commit_threads,
            on_saved,
        )
        .with_write_delay(services.write_delay)
        .with_free_space(Arc::clone(&services.free_space));
        Self {
            state: Arc::clone(state),
            disk,
            kinds,
            jobs: jobs.clone(),
        }
    }

    fn begin_file(
        &mut self,
        offer: &IncomingFile<'_>,
        kind: Saved,
    ) -> SynkResult<(DiskPartial, Option<Held>)> {
        let begun = self.disk.begin(offer)?;
        lock(&self.kinds).insert(offer.transfer_id, kind);
        Ok(begun)
    }

    fn forget(&self, partial: &DiskPartial) {
        lock(&self.kinds).remove(&partial.transfer_id());
    }

    /// Note the file or folder member `offer` for its row, unless the list has no room for it or
    /// a delete is taking its row.
    fn note(&self, offer: &IncomingFile<'_>) -> SynkResult<()> {
        let key = offer.group.map_or(offer.file_key, |group| group.key);
        if self.state.being_deleted(&key) {
            return Err(SynkError::Refused(BEING_DELETED.into()));
        }
        if !self.state.has_room_for(&key) {
            return Err(SynkError::Refused(format!(
                "The PC already lists {MAX_ROWS} unfinished transfers"
            )));
        }
        self.state.note_incoming(offer.transfer_id, offer.file_key);
        Ok(())
    }
}

/// A file was saved at `path`: show it, announce it, and put a marked picture on the clipboard
/// too when clipboard images are received.
fn report_saved(
    state: &DaemonState,
    services: &Services,
    jobs: &SyncSender<ClipboardJob>,
    kind: Saved,
    id: u64,
    path: &Path,
) {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    match kind {
        Saved::Image => {
            let kb = std::fs::metadata(path).map_or(0, |m| m.len()) / 1024;
            state.push_activity(
                "image",
                format!("Saved image {name} ({kb} KB): too large for the clipboard"),
            );
            services.notifier.received(Received::Image);
        }
        Saved::File { to_clipboard } => {
            state.on_saved(id, path);
            services.notifier.received(Received::File);
            if !to_clipboard {
                return;
            }
            let cfg = state.clipboard_config();
            let fits =
                std::fs::metadata(path).is_ok_and(|m| m.len() <= u64::from(cfg.max_image_mb) * MB);
            if cfg.receive_enabled && cfg.allow_images && fits {
                match std::fs::read(path) {
                    Ok(bytes) => {
                        let _ = jobs.send(ClipboardJob::Copy { name, bytes });
                    }
                    Err(err) => debug!(error = %err, "could not read a saved picture back"),
                }
            }
        }
    }
}

impl FileSink for HostSink {
    type Partial = Target;

    fn begin(&mut self, offer: &IncomingFile<'_>) -> SynkResult<(Target, Option<Held>)> {
        match offer.kind {
            TransferKind::File | TransferKind::Directory => {
                self.note(offer)?;
                // A folder's pictures are only saved, even if a peer marked them.
                let to_clipboard = offer.to_clipboard
                    && offer.group.is_none()
                    && offer.placement.category == Category::Pictures;
                let (partial, held) = self.begin_file(offer, Saved::File { to_clipboard })?;
                Ok((Target::File(partial), held))
            }
            TransferKind::ClipboardImage => {
                let cfg = self.state.clipboard_config();
                if !cfg.receive_enabled || !cfg.allow_images {
                    return Err(SynkError::Config("receiving images is turned off".into()));
                }
                if offer.size > u64::from(cfg.max_image_mb) * MB {
                    // Too big for the clipboard: keep it as a file instead.
                    let (partial, held) = self.begin_file(offer, Saved::Image)?;
                    Ok((Target::ImageFile(partial), held))
                } else {
                    let buffer =
                        Vec::with_capacity(usize::try_from(offer.size.min(MB)).unwrap_or_default());
                    Ok((Target::Image(buffer), None))
                }
            }
        }
    }

    fn make_dir(&mut self, dir: &IncomingFile<'_>) -> SynkResult<()> {
        self.note(dir)?;
        self.disk.make_dir(dir)
    }

    fn already_received(&mut self, file: &IncomingFile<'_>) -> bool {
        // A file of a row being deleted is not "received": its offer is turned away in `begin`.
        let key = file.group.map_or(file.file_key, |group| group.key);
        let received = !self.state.being_deleted(&key) && self.disk.already_received(file);
        if received {
            // Its row (the one whose verdict was lost) takes the answer.
            self.state.note_incoming(file.transfer_id, file.file_key);
        }
        received
    }

    fn group_folder(&mut self, group_key: &[u8; 16], folder: &str) -> SynkResult<String> {
        self.disk.group_folder(group_key, folder)
    }

    fn truncate(&mut self, target: &mut Target, len: u64) -> SynkResult<()> {
        match target {
            Target::File(partial) | Target::ImageFile(partial) => self.disk.truncate(partial, len),
            Target::Image(image) => {
                image.truncate(usize::try_from(len).unwrap_or(usize::MAX));
                Ok(())
            }
        }
    }

    fn write_at(&mut self, target: &mut Target, offset: u64, data: &[u8]) -> SynkResult<()> {
        match target {
            Target::File(partial) | Target::ImageFile(partial) => {
                self.disk.write_at(partial, offset, data)
            }
            Target::Image(image) => {
                image.extend_from_slice(data);
                Ok(())
            }
        }
    }

    fn commit(&mut self, target: Target, mtime_ms: u64, done: Commit) {
        match target {
            Target::File(partial) | Target::ImageFile(partial) => {
                self.disk.commit(partial, mtime_ms, done);
            }
            Target::Image(image) => done.finish(
                self.jobs
                    .send(ClipboardJob::Image(image))
                    .map_err(|_| SynkError::Transport("the clipboard writer stopped".into())),
            ),
        }
    }

    fn discard(&mut self, key: &[u8; 16], whole_group: bool) {
        self.disk.discard(key, whole_group);
    }

    fn abort(&mut self, target: Target, keep: bool) {
        match target {
            Target::File(partial) | Target::ImageFile(partial) => {
                self.forget(&partial);
                self.disk.abort(partial, keep);
            }
            Target::Image(_) => {}
        }
    }
}

/// The two lanes' queues, as the session task holds them.
pub(super) struct LaneQueues {
    pub clip: async_mpsc::Receiver<WorkItem>,
    pub files: async_mpsc::Receiver<WorkItem>,
    pub files_controls: Receiver<Control>,
}

/// Start the session's clipboard thread and its two lanes. Each lane runs until its queue closes;
/// dropping a lane's receiver then ends what it still had open, keeping partial files for a resume.
pub(super) fn spawn_lanes(
    state: &Arc<DaemonState>,
    services: &Arc<Services>,
    hi: &async_mpsc::Sender<ControlFrame>,
    events: &OnEvent,
    queues: LaneQueues,
) {
    let runtime = Handle::current();
    let (jobs, queue) = mpsc::sync_channel(CLIPBOARD_QUEUE);
    let writer = {
        let (state, services, runtime) = (Arc::clone(state), Arc::clone(services), runtime.clone());
        thread::Builder::new()
            .name("synk-clipboard".into())
            .spawn(move || run_clipboard_thread(&state, &services, &queue, &runtime))
    };
    if let Err(err) = writer {
        error!(error = %err, "could not start the clipboard writer");
        return;
    }
    // A clipboard image above the clipboard's limit is kept as a file (see `HostSink::begin`), so
    // like any file only free space bounds it.
    let limits = Limits {
        max_image_bytes: u64::MAX,
    };
    // The lanes' answers (accepts, verdicts, stops, asks, credit) are never dropped and keep their
    // order: they come from the lanes, the re-hash thread and the commit pool, and a task passes
    // them on to the phone as the hi lane has room.
    let (replies, mut queued) = async_mpsc::unbounded_channel::<ControlFrame>();
    let hi = hi.clone();
    runtime.spawn(async move {
        while let Some(reply) = queued.recv().await {
            if hi.send(reply).await.is_err() {
                return;
            }
        }
    });
    for (name, work, controls) in [
        ("synk-clip-lane", queues.clip, None),
        ("synk-files-lane", queues.files, Some(queues.files_controls)),
    ] {
        let replies = replies.clone();
        let receiver = TransferReceiver::new(
            HostSink::new(state, services, &jobs),
            limits,
            Arc::new(move |reply| {
                let _ = replies.send(reply);
            }),
            Arc::clone(events),
        );
        let jobs = jobs.clone();
        let spawned = thread::Builder::new()
            .name(name.into())
            .spawn(move || run_lane(receiver, work, controls.as_ref(), &jobs));
        if let Err(err) = spawned {
            error!(error = %err, "could not start a receive lane");
        }
    }
}

/// Feed one lane's work to its receiver until the session task lets go of the queue.
fn run_lane(
    mut receiver: TransferReceiver<HostSink>,
    mut work: async_mpsc::Receiver<WorkItem>,
    controls: Option<&Receiver<Control>>,
    jobs: &SyncSender<ClipboardJob>,
) {
    while let Some(item) = work.blocking_recv() {
        for control in controls.into_iter().flat_map(Receiver::try_iter) {
            match control {
                Control::Stop {
                    target: StopTarget::One(id),
                    keep,
                } => {
                    receiver.stop(id, keep);
                }
                Control::Stop {
                    target: StopTarget::Group(key),
                    keep,
                } => receiver.stop_group(&key, keep),
                Control::Ask {
                    key,
                    whole_group,
                    action,
                } => receiver.ask(key, whole_group, action),
            }
        }
        match item {
            WorkItem::Transfer(frame) => receiver.handle(&frame),
            WorkItem::ClipboardText { text, sensitive } => {
                if jobs.send(ClipboardJob::Text { text, sensitive }).is_err() {
                    return;
                }
            }
            WorkItem::Wake => {}
        }
    }
}

/// Does the session's clipboard jobs, one at a time and in the order they arrived, until the
/// lanes are gone and the queue is empty.
fn run_clipboard_thread(
    state: &DaemonState,
    services: &Services,
    queue: &Receiver<ClipboardJob>,
    runtime: &Handle,
) {
    let _entered = runtime.enter();
    for job in queue {
        match job {
            ClipboardJob::Text { text, sensitive } => {
                write_clipboard_text(state, services, &text, sensitive);
            }
            ClipboardJob::Image(raw) => apply_image(state, services, &raw),
            ClipboardJob::Copy { name, bytes } => copy_picture(state, services, &name, &bytes),
        }
    }
}

/// Put a picture that was saved as a file on the clipboard too. It is already kept, so a
/// clipboard that cannot take it only costs a log line.
fn copy_picture(state: &DaemonState, services: &Services, name: &str, bytes: &[u8]) {
    let max_bytes = usize::try_from(u64::from(state.clipboard_config().max_image_mb) * MB)
        .unwrap_or(usize::MAX);
    match services.clipboard.write_image(bytes, max_bytes) {
        Ok(_) => state.push_activity("image", format!("Copied {name} to the clipboard")),
        Err(err) => debug!(error = %err, "a received picture was not put on the clipboard"),
    }
}

/// The activity entry for text that was put on the clipboard.
const fn text_label(sensitive: bool, auto_clear_secs: u32) -> &'static str {
    match (sensitive, auto_clear_secs) {
        (false, _) => "Text copied to clipboard",
        (true, 0) => "Sensitive text copied to clipboard",
        (true, _) => "Sensitive text copied to clipboard (auto-clearing)",
    }
}

fn write_clipboard_text(state: &DaemonState, services: &Services, text: &str, sensitive: bool) {
    let cfg = state.clipboard_config();
    if !cfg.receive_enabled {
        return;
    }
    match services
        .clipboard
        .write_text(text, sensitive, cfg.otp_auto_clear_secs)
    {
        Ok(()) => state.push_activity("clipboard", text_label(sensitive, cfg.otp_auto_clear_secs)),
        Err(err) => {
            warn!(error = %err, "could not copy received text to the clipboard");
            state.push_activity("clipboard", "Could not copy received text");
        }
    }
}

/// How often a busy clipboard is tried again, and how long to wait between tries.
const CLIPBOARD_TRIES: u32 = 3;
const CLIPBOARD_RETRY_WAIT: Duration = Duration::from_millis(100);

/// Put a received image on the clipboard. An image the clipboard cannot take (a format it does
/// not know, such as HEIC or AVIF, a re-encoded PNG over the size limit, or a clipboard that
/// stays busy) is saved as a file in the receive folder instead, and the activity entry says why.
fn apply_image(state: &DaemonState, services: &Services, raw: &[u8]) {
    let max_bytes = usize::try_from(u64::from(state.clipboard_config().max_image_mb) * MB)
        .unwrap_or(usize::MAX);
    let mut attempt = 1;
    let err = loop {
        match services.clipboard.write_image(raw, max_bytes) {
            Ok(written) => {
                state.push_activity(
                    "image",
                    format!("Image copied to clipboard ({} KB)", written / 1024),
                );
                services.notifier.received(Received::Image);
                return;
            }
            // Another program holds the clipboard open: that passes.
            Err(SynkError::Transport(_)) if attempt < CLIPBOARD_TRIES => {
                attempt += 1;
                thread::sleep(CLIPBOARD_RETRY_WAIT);
            }
            Err(err) => break err,
        }
    };
    let why = if matches!(err, SynkError::Transport(_)) {
        "the clipboard was busy"
    } else {
        "the clipboard cannot take this image"
    };
    debug!(error = %err, "image not put on the clipboard; saving it as a file");
    let name = format!("clipboard-image.{}", image_extension(raw));
    let root = state.current_save_root();
    match save_whole(&root, &state.files_receive_enabled, &name, raw) {
        Ok(path) => {
            let saved = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            state.push_activity(
                "image",
                format!("Saved image {saved} ({} KB): {why}", raw.len() / 1024),
            );
            services.notifier.received(Received::Image);
        }
        Err(save_err) => {
            warn!(error = %save_err, "could not keep a received image");
            let reason = if state.files_receive_enabled.load(Ordering::Relaxed) {
                "it could not be saved"
            } else {
                "file receiving is off"
            };
            state.push_activity(
                "error",
                format!("Could not use a received image: {why}, and {reason}"),
            );
        }
    }
}

/// Stands in for the system clipboard in tests: it checks what it is given exactly as the real one
/// does (the same sanitizers) and records it instead of touching the desktop.
#[cfg(test)]
#[derive(Default)]
pub(super) struct SanitizeOnly {
    pub texts: Mutex<Vec<String>>,
    pub images: Mutex<Vec<usize>>,
    /// The size of every image it was asked to take, taken or not.
    pub offered: Mutex<Vec<usize>>,
}

#[cfg(test)]
impl ClipboardWriter for SanitizeOnly {
    fn write_text(&self, text: &str, _sensitive: bool, _auto_clear_secs: u32) -> SynkResult<()> {
        let clean = synk_core::sanitize::sanitize_clipboard_text(text)?;
        lock(&self.texts).push(clean.to_owned());
        Ok(())
    }

    fn write_image(&self, raw: &[u8], max_bytes: usize) -> SynkResult<usize> {
        lock(&self.offered).push(raw.len());
        let clean = synk_core::sanitize::sanitize_clipboard_image_rgba(raw, max_bytes)?;
        lock(&self.images).push(clean.png_bytes.len());
        Ok(clean.png_bytes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_activity_says_auto_clearing_only_when_auto_clear_is_on() {
        assert_eq!(text_label(false, 30), "Text copied to clipboard");
        assert_eq!(
            text_label(true, 30),
            "Sensitive text copied to clipboard (auto-clearing)"
        );
        assert_eq!(text_label(true, 0), "Sensitive text copied to clipboard");
    }
}
