//! Incoming transfers from the PC. Only clipboard images are accepted: they are collected in
//! memory (capped by the receiver), checked, and written under `<cacheDir>/clipboard/`.
//!
//! The receiver does file I/O, so it runs on its own thread, fed with the `Transfer*` frames the
//! session task reads; its replies go out on the session's interactive lane.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use synk_core::error::{SynkError, SynkResult};
use synk_core::fsutil::write_atomic;
use synk_core::protocol::{ControlFrame, TransferKind};
use synk_core::sanitize::{
    detect_image_magic, png_dimensions, DetectedImageFormat, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_IMAGE_DIMENSION,
};
use synk_core::session::transfer::{Offer, TransferReceiver, TransferSink};
use tokio::sync::mpsc;

use crate::engine::Shared;
use crate::events::Event;

/// Frames waiting for the receiver thread; a full queue makes the session task wait.
const QUEUE: usize = 256;

/// Start the receiver thread for one session. It ends, discarding any partial image, when the
/// returned sender is dropped.
pub(crate) fn spawn_receiver(
    shared: Arc<Shared>,
    replies: mpsc::Sender<ControlFrame>,
) -> io::Result<mpsc::Sender<ControlFrame>> {
    let (frames, mut inbox) = mpsc::channel::<ControlFrame>(QUEUE);
    thread::Builder::new()
        .name("synk-receive".to_owned())
        .spawn(move || {
            let mut receiver =
                TransferReceiver::new(ImageSink::new(shared), 0, MAX_CLIPBOARD_IMAGE_BYTES as u64);
            while let Some(frame) = inbox.blocking_recv() {
                if let Some(reply) = receiver.handle(&frame) {
                    if replies.blocking_send(reply).is_err() {
                        break;
                    }
                }
            }
        })?;
    Ok(frames)
}

struct ImageSink {
    shared: Arc<Shared>,
    bytes: Vec<u8>,
}

impl ImageSink {
    const fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            bytes: Vec::new(),
        }
    }

    fn store(&self, png: &[u8]) -> SynkResult<PathBuf> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let name = format!("{millis}-{}.png", COUNTER.fetch_add(1, Ordering::Relaxed));
        let path = self.shared.cache_dir.join("clipboard").join(name);
        write_atomic(&path, png)?;
        Ok(path)
    }
}

impl TransferSink for ImageSink {
    fn begin(&mut self, offer: &Offer<'_>) -> SynkResult<()> {
        if !self.shared.receive_enabled.load(Ordering::Relaxed) {
            return Err(SynkError::Sanitize("receive disabled".into()));
        }
        if offer.kind != TransferKind::ClipboardImage {
            return Err(SynkError::Sanitize("not supported".into()));
        }
        self.bytes = Vec::new();
        // The receiver already checked `total_bytes` against the image cap.
        let total = usize::try_from(offer.total_bytes)
            .map_err(|_| SynkError::Sanitize("out of memory".into()))?;
        self.bytes
            .try_reserve_exact(total)
            .map_err(|_| SynkError::Sanitize("out of memory".into()))
    }

    fn write(&mut self, data: &[u8]) -> SynkResult<()> {
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    fn finish(&mut self, ok: bool) -> SynkResult<()> {
        let png = std::mem::take(&mut self.bytes);
        if !ok {
            return Ok(());
        }
        check_png(&png)?;
        let path = self.store(&png)?;
        self.shared.events.push(Event::IncomingClipboardImage {
            path: path.to_string_lossy().into_owned(),
        });
        Ok(())
    }
}

/// Only a PNG whose header reports a sane size is handed to the clipboard.
fn check_png(bytes: &[u8]) -> SynkResult<()> {
    if detect_image_magic(bytes) != Some(DetectedImageFormat::Png) {
        return Err(SynkError::Sanitize("not a PNG image".into()));
    }
    match png_dimensions(bytes) {
        Some((w, h))
            if (1..=MAX_IMAGE_DIMENSION).contains(&w) && (1..=MAX_IMAGE_DIMENSION).contains(&h) =>
        {
            Ok(())
        }
        _ => Err(SynkError::Sanitize("image dimensions out of range".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0; 4]);
        png
    }

    #[test]
    fn accepts_a_png_within_the_dimension_cap() {
        assert!(check_png(&png_header(1, 1)).is_ok());
        assert!(check_png(&png_header(10_000, 10_000)).is_ok());
    }

    #[test]
    fn refuses_oversized_empty_and_non_png_images() {
        assert!(check_png(&png_header(20_000, 20_000)).is_err());
        assert!(check_png(&png_header(10_001, 1)).is_err());
        assert!(check_png(&png_header(0, 5)).is_err());
        assert!(check_png(b"\xFF\xD8\xFF\xE0 jpeg").is_err());
        assert!(check_png(b"").is_err());
    }
}
