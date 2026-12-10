//! The per-session workers. The transfer worker feeds incoming `Transfer*` frames to the receiver
//! and only ever touches the disk to append chunks, so it keeps draining. Everything slow (decoding
//! and re-encoding an image, writing the system clipboard, saving an image that cannot go on the
//! clipboard) runs one job at a time on a second thread, so a keystroke never waits behind it.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use synk_core::error::{SynkError, SynkResult};
use synk_core::protocol::{ControlFrame, TransferKind};
use synk_core::session::transfer::{Offer, TransferReceiver, TransferSink};
use tokio::runtime::Handle;
use tokio::sync::mpsc as async_mpsc;
use tracing::{debug, error, warn};

use super::server::Services;
use super::DaemonState;
use crate::clipboard::WindowsClipboard;
use crate::files::{image_extension, FileSink};
use crate::notify::Received;

const MB: u64 = 1024 * 1024;

/// Clipboard jobs that may wait for the clipboard thread before the transfer worker waits for it.
const CLIPBOARD_QUEUE: usize = 4;

/// What the session task hands to its worker.
pub(super) enum WorkItem {
    /// A `Transfer*` frame for the receiver.
    Transfer(ControlFrame),
    ClipboardText {
        text: String,
        sensitive: bool,
    },
}

/// A clipboard write, kept in arrival order with every other one.
enum ClipboardJob {
    Text { text: String, sensitive: bool },
    Image(Vec<u8>),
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
#[derive(Clone, Copy)]
enum Target {
    File,
    /// A clipboard image too big for the clipboard limit: received as a file.
    ImageFile,
    /// A clipboard image, buffered to be put on the clipboard.
    Image,
}

/// Where a transfer's bytes go, chosen by the offer's kind.
struct HostSink {
    state: Arc<DaemonState>,
    services: Arc<Services>,
    file: FileSink,
    /// The clipboard image being received.
    image: Vec<u8>,
    target: Option<Target>,
    jobs: SyncSender<ClipboardJob>,
}

impl HostSink {
    fn new(
        state: Arc<DaemonState>,
        services: Arc<Services>,
        jobs: SyncSender<ClipboardJob>,
    ) -> Self {
        let file = FileSink::new(
            state.downloads_dir.clone(),
            Arc::clone(&state.files_receive_enabled),
        );
        Self {
            state,
            services,
            file,
            image: Vec::new(),
            target: None,
            jobs,
        }
    }

    /// Report the file the last `finish(true)` committed, if any.
    fn announce_saved_file(&mut self, summary: impl FnOnce(&str, u64) -> String, kind: Received) {
        if let Some(saved) = self.file.take_saved() {
            let label = match kind {
                Received::File => "file",
                Received::Image => "image",
            };
            self.state
                .push_activity(label, summary(&saved.name, saved.bytes / 1024));
            self.services.notifier.received(kind);
        }
    }
}

impl TransferSink for HostSink {
    fn begin(&mut self, offer: &Offer<'_>) -> SynkResult<()> {
        let target = match offer.kind {
            TransferKind::File => {
                self.file.begin(offer)?;
                Target::File
            }
            TransferKind::ClipboardImage => {
                let cfg = self.state.clipboard_config();
                if !cfg.receive_enabled || !cfg.allow_images {
                    return Err(SynkError::Config("receiving images is turned off".into()));
                }
                if offer.total_bytes > u64::from(cfg.max_image_mb) * MB {
                    // Too big for the clipboard, but the receiver let it through because it
                    // fits the file limit: keep it as a file instead.
                    self.file.begin(&Offer {
                        kind: TransferKind::File,
                        ..*offer
                    })?;
                    Target::ImageFile
                } else {
                    self.image = Vec::with_capacity(
                        usize::try_from(offer.total_bytes.min(MB)).unwrap_or_default(),
                    );
                    Target::Image
                }
            }
        };
        self.target = Some(target);
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> SynkResult<()> {
        match self.target {
            Some(Target::File | Target::ImageFile) => self.file.write(data),
            Some(Target::Image) => {
                self.image.extend_from_slice(data);
                Ok(())
            }
            None => Err(SynkError::Protocol("no transfer is open".into())),
        }
    }

    fn finish(&mut self, ok: bool) -> SynkResult<()> {
        let result = match self.target {
            Some(target @ (Target::File | Target::ImageFile)) => {
                let result = self.file.finish(ok);
                if result.is_ok() && ok {
                    match target {
                        Target::File => self.announce_saved_file(
                            |name, kb| format!("Saved {name} ({kb} KB)"),
                            Received::File,
                        ),
                        _ => self.announce_saved_file(
                            |name, kb| {
                                format!("Saved image {name} ({kb} KB): too large for the clipboard")
                            },
                            Received::Image,
                        ),
                    }
                }
                result
            }
            Some(Target::Image) => {
                let image = std::mem::take(&mut self.image);
                if ok {
                    self.jobs
                        .send(ClipboardJob::Image(image))
                        .map_err(|_| SynkError::Transport("the clipboard writer stopped".into()))
                } else {
                    Ok(())
                }
            }
            None => Ok(()),
        };
        // A failed commit keeps its partial output for the `finish(false)` that follows.
        if !ok || result.is_ok() {
            self.target = None;
        }
        result
    }
}

/// Run the session's worker on the current (blocking) thread until `work` closes. Dropping the
/// receiver at the end discards any transfer still in flight, deleting its partial file.
///
/// `runtime` is entered so the clipboard's auto-clear timer can be spawned from here.
pub(super) fn run_worker(
    state: &Arc<DaemonState>,
    services: Arc<Services>,
    hi: &async_mpsc::Sender<ControlFrame>,
    mut work: async_mpsc::Receiver<WorkItem>,
    runtime: Handle,
) {
    let _entered = runtime.enter();
    let (jobs, queue) = mpsc::sync_channel(CLIPBOARD_QUEUE);
    let writer = {
        let (state, services, runtime) = (Arc::clone(state), Arc::clone(&services), runtime);
        thread::Builder::new()
            .name("synk-clipboard".into())
            .spawn(move || run_clipboard_thread(&state, &services, &queue, &runtime))
    };
    if let Err(err) = writer {
        error!(error = %err, "could not start the clipboard writer");
        return;
    }

    let cfg = state.config_snapshot();
    let max_file_bytes = u64::from(cfg.files.max_file_mb) * MB;
    let max_image_bytes = u64::from(cfg.clipboard.max_image_mb) * MB;
    // Images above the clipboard limit are still accepted up to the file limit (see `HostSink::begin`).
    let mut receiver = TransferReceiver::new(
        HostSink::new(Arc::clone(state), services, jobs.clone()),
        max_file_bytes,
        max_file_bytes.max(max_image_bytes),
    );

    while let Some(item) = work.blocking_recv() {
        match item {
            WorkItem::Transfer(frame) => {
                if let Some(reply) = receiver.handle(&frame) {
                    if hi.blocking_send(reply).is_err() {
                        return;
                    }
                }
            }
            WorkItem::ClipboardText { text, sensitive } => {
                if jobs.send(ClipboardJob::Text { text, sensitive }).is_err() {
                    return;
                }
            }
        }
    }
}

/// Does the session's clipboard jobs, one at a time and in the order they arrived, until the
/// worker is gone and the queue is empty.
fn run_clipboard_thread(
    state: &DaemonState,
    services: &Services,
    queue: &Receiver<ClipboardJob>,
    runtime: &Handle,
) {
    let _entered = runtime.enter();
    let mut files = FileSink::new(
        state.downloads_dir.clone(),
        Arc::clone(&state.files_receive_enabled),
    );
    for job in queue {
        match job {
            ClipboardJob::Text { text, sensitive } => {
                write_clipboard_text(state, services, &text, sensitive);
            }
            ClipboardJob::Image(raw) => apply_image(state, services, &mut files, &raw),
        }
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
fn apply_image(state: &DaemonState, services: &Services, files: &mut FileSink, raw: &[u8]) {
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
    match files.save_whole(&name, raw) {
        Ok(saved) => {
            state.push_activity(
                "image",
                format!(
                    "Saved image {} ({} KB): {why}",
                    saved.name,
                    saved.bytes / 1024
                ),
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
    pub texts: std::sync::Mutex<Vec<String>>,
    pub images: std::sync::Mutex<Vec<usize>>,
}

#[cfg(test)]
impl ClipboardWriter for SanitizeOnly {
    fn write_text(&self, text: &str, _sensitive: bool, _auto_clear_secs: u32) -> SynkResult<()> {
        let clean = synk_core::sanitize::sanitize_clipboard_text(text)?;
        super::lock(&self.texts).push(clean.to_owned());
        Ok(())
    }

    fn write_image(&self, raw: &[u8], max_bytes: usize) -> SynkResult<usize> {
        let clean = synk_core::sanitize::sanitize_clipboard_image_rgba(raw, max_bytes)?;
        super::lock(&self.images).push(clean.png_bytes.len());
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
