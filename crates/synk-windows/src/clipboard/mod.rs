//! Windows native clipboard branch: text, sensitive-copy privacy, PNG + `CF_DIB` images, copied files, zero-poll listener.

mod dib;
pub(crate) mod monitor;
#[cfg(test)]
mod tests;
pub(crate) mod win32_clip;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use synk_core::error::{SynkError, SynkResult};
use synk_core::sanitize::{
    sanitize_clipboard_image, sanitize_clipboard_image_rgba, sanitize_clipboard_text,
    SanitizedImage,
};
use tracing::{debug, info, warn};

use win32_clip::{RawItem, Write};

/// Clipboard payload captured from the local Windows desktop to forward to Android.
#[derive(Debug, Clone)]
pub(crate) enum LocalClipboardItem {
    /// `sensitive`: the source app asked to keep this copy out of clipboard history.
    Text {
        text: String,
        sensitive: bool,
    },
    ImagePng(Vec<u8>),
}

/// Clipboard sequence numbers that must not be forwarded again.
#[derive(Default)]
struct SeenSeqs {
    /// Our own last write.
    own_write: u32,
    /// The last change that was read (apps often fire several updates per copy).
    processed: u32,
    /// Our own sensitive write whose auto-clear timer has not fired yet.
    pending_clear: Option<u32>,
}

impl SeenSeqs {
    /// Remember a write of ours so it is not echoed back, whether or not it fully succeeded: a failed
    /// write still changed the clipboard. A newer write of ours replaces the pending clear.
    fn record_own(&mut self, write: Write, pending_clear: bool) -> SynkResult<()> {
        self.own_write = write.seq;
        self.pending_clear = (pending_clear && write.result.is_ok()).then_some(write.seq);
        write.result
    }

    const fn is_new(&self, seq: u32) -> bool {
        seq != self.own_write && seq != self.processed
    }

    /// The auto-clear timer for `seq` has run: nothing is pending for it any more.
    fn timer_fired(&mut self, seq: u32) {
        if self.pending_clear == Some(seq) {
            self.pending_clear = None;
        }
    }
}

/// Tries the auto-clear makes while the clipboard is busy, and the pause between them. Whatever is
/// still pending after that is cleared by the exit hook.
const AUTO_CLEAR_ATTEMPTS: u32 = 5;
const AUTO_CLEAR_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Windows clipboard controller shared across daemon tasks.
///
/// Echo suppression is by clipboard sequence number. The mutex serializes this process's clipboard
/// access, so a reader can never observe a write before its sequence number has been recorded.
#[derive(Clone, Default)]
pub(crate) struct WindowsClipboard {
    seen: Arc<Mutex<SeenSeqs>>,
}

/// The auto-clear timer for `seq` fired: clear the clipboard if it still holds that write. The clear
/// stays pending until it has run (cleared, or found changed), so a busy clipboard is retried and
/// the exit hook still sees it.
fn auto_clear(seen: &Mutex<SeenSeqs>, seq: u32) -> SynkResult<bool> {
    auto_clear_with(seen, seq, win32_clip::clear_if_seq)
}

#[expect(
    clippy::significant_drop_tightening,
    reason = "the lock serializes the clear with this process's other clipboard access"
)]
fn auto_clear_with(
    seen: &Mutex<SeenSeqs>,
    seq: u32,
    clear_if_seq: impl FnOnce(u32) -> SynkResult<bool>,
) -> SynkResult<bool> {
    let mut seen = lock(seen);
    let cleared = clear_if_seq(seq)?;
    seen.timer_fired(seq);
    Ok(cleared)
}

fn lock(seen: &Mutex<SeenSeqs>) -> MutexGuard<'_, SeenSeqs> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WindowsClipboard {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Write sanitized text from Android onto the Windows clipboard. Blocking.
    ///
    /// When `sensitive` is true the entry is excluded from Windows Clipboard History and cloud sync,
    /// and cleared after `auto_clear_secs` (0 = never) unless something else was copied meanwhile.
    /// The auto-clear timer is spawned on the current tokio runtime.
    pub(crate) fn write_remote_text(
        &self,
        text: &str,
        sensitive: bool,
        auto_clear_secs: u32,
    ) -> SynkResult<()> {
        let clean = sanitize_clipboard_text(text)?;
        let clears_itself = sensitive && auto_clear_secs > 0;
        let seq = {
            let mut seen = lock(&self.seen);
            let write = win32_clip::set_text(clean, sensitive)?;
            let seq = write.seq;
            seen.record_own(write, clears_itself)?;
            seq
        };
        info!(
            bytes = clean.len(),
            sensitive, "wrote remote text to Windows clipboard"
        );

        if clears_itself {
            let seen = Arc::clone(&self.seen);
            tokio::spawn(async move {
                let mut wait = Duration::from_secs(u64::from(auto_clear_secs));
                for _ in 0..AUTO_CLEAR_ATTEMPTS {
                    tokio::time::sleep(wait).await;
                    let seen = Arc::clone(&seen);
                    match tokio::task::spawn_blocking(move || auto_clear(&seen, seq)).await {
                        Ok(Ok(true)) => {
                            debug!("auto-cleared sensitive text from Windows clipboard");
                            return;
                        }
                        Ok(Ok(false)) => {
                            debug!("clipboard changed since the sensitive write; not clearing");
                            return;
                        }
                        Ok(Err(err)) => {
                            warn!(error = %err, "failed to auto-clear sensitive clipboard text; retrying");
                        }
                        Err(err) => {
                            warn!(error = %err, "clipboard auto-clear task failed");
                            return;
                        }
                    }
                    wait = AUTO_CLEAR_RETRY_DELAY;
                }
            });
        }
        Ok(())
    }

    /// Clear the sensitive text whose auto-clear has not fired yet, if the clipboard still holds it.
    /// Called as Synk exits, so a password or OTP never outlives the process. Blocking.
    pub(crate) fn clear_pending_sensitive(&self) {
        self.clear_pending_with(win32_clip::clear_if_seq);
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "the lock serializes the clear with this process's other clipboard access"
    )]
    fn clear_pending_with(&self, clear_if_seq: impl FnOnce(u32) -> SynkResult<bool>) {
        let mut seen = lock(&self.seen);
        let Some(seq) = seen.pending_clear.take() else {
            return;
        };
        match clear_if_seq(seq) {
            Ok(true) => debug!("cleared sensitive clipboard text at exit"),
            Ok(false) => debug!("clipboard changed since the sensitive write; left alone"),
            Err(err) => warn!(error = %err, "could not clear sensitive clipboard text at exit"),
        }
    }

    /// Validate, re-encode, and write a remote image onto the Windows clipboard (PNG + `CF_DIB`).
    /// Returns the size of the sanitized PNG. Blocking.
    pub(crate) fn write_remote_image(&self, raw: &[u8], max_bytes: usize) -> SynkResult<usize> {
        let clean = sanitize_clipboard_image_rgba(raw, max_bytes)?;
        {
            let mut seen = lock(&self.seen);
            let write = win32_clip::set_image(&clean)?;
            seen.record_own(write, false)?;
        }
        info!(
            width = clean.width,
            height = clean.height,
            png_bytes = clean.png_bytes.len(),
            "wrote sanitized remote image to Windows clipboard"
        );
        Ok(clean.png_bytes.len())
    }

    /// Put files and folders on the clipboard, and `picture` beside them for programs that paste
    /// pictures. Blocking.
    pub(crate) fn write_files(
        &self,
        paths: &[PathBuf],
        picture: Option<&SanitizedImage>,
    ) -> SynkResult<()> {
        let mut seen = lock(&self.seen);
        let write = win32_clip::set_files(paths, picture)?;
        seen.record_own(write, false)
    }

    /// Read the current Windows clipboard.
    ///
    /// Returns `None` for our own writes, for a clipboard change that was already handled, for copies
    /// that password managers mark as excluded, and when nothing forwardable is on the clipboard.
    /// The clipboard is closed before any image conversion. Blocking.
    pub(crate) fn read_local_if_new(
        &self,
        allow_images: bool,
        max_image_bytes: usize,
    ) -> Option<LocalClipboardItem> {
        let read = {
            let mut seen = lock(&self.seen);
            if !seen.is_new(win32_clip::sequence_number()) {
                return None;
            }
            let read =
                match win32_clip::read_local(allow_images, max_image_bytes, |seq| seen.is_new(seq))
                {
                    Ok(Some(read)) => read,
                    Ok(None) => return None,
                    Err(err) => {
                        warn!(error = %err, "could not read the Windows clipboard");
                        return None;
                    }
                };
            seen.processed = read.seq;
            read
        };

        into_local_item(read.item?, max_image_bytes)
    }
}

/// Turn what was read into what is forwarded. Every image leaves as a PNG this process encoded itself:
/// the native "PNG" format is decoded and re-encoded (so metadata and malformed chunks never reach the
/// phone), and a DIB is converted. Anything that fails, or comes out over `max_image_bytes`, is dropped.
fn into_local_item(item: RawItem, max_image_bytes: usize) -> Option<LocalClipboardItem> {
    let png = match item {
        RawItem::Text { text, sensitive } => {
            return Some(LocalClipboardItem::Text { text, sensitive })
        }
        RawItem::Png(png) => sanitize_clipboard_image(&png, max_image_bytes).and_then(|clean| {
            if clean.png_bytes.len() > max_image_bytes {
                Err(SynkError::Sanitize(format!(
                    "re-encoded PNG is {} bytes, over the {max_image_bytes} byte cap",
                    clean.png_bytes.len()
                )))
            } else {
                Ok(clean.png_bytes)
            }
        }),
        RawItem::Dib(dib_bytes) => dib::dib_to_png(&dib_bytes, max_image_bytes),
    };
    match png {
        Ok(png) => Some(LocalClipboardItem::ImagePng(png)),
        Err(err) => {
            debug!(error = %err, "clipboard image not forwarded");
            None
        }
    }
}

#[cfg(test)]
mod bookkeeping_tests {
    use std::cell::Cell;

    use image::ImageEncoder;

    use super::*;

    fn ok_write(seq: u32) -> Write {
        Write {
            seq,
            result: Ok(()),
        }
    }

    fn failed_write(seq: u32) -> Write {
        Write {
            seq,
            result: Err(SynkError::Transport("SetClipboardData failed".into())),
        }
    }

    /// A PNG with a `tEXt` chunk right after IHDR, the kind of metadata a re-encode must drop.
    fn png_with_text_chunk(marker: &str) -> Vec<u8> {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");
        let mut chunk = b"tEXt".to_vec();
        chunk.extend_from_slice(format!("Comment\0{marker}").as_bytes());
        let mut crc = !0u32;
        for byte in &chunk {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        let mut insert = u32::try_from(chunk.len() - 4)
            .expect("small chunk")
            .to_be_bytes()
            .to_vec();
        insert.extend_from_slice(&chunk);
        insert.extend_from_slice(&(!crc).to_be_bytes());
        png.splice(33..33, insert);
        png
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    fn forwarded_png(item: Option<LocalClipboardItem>) -> Option<Vec<u8>> {
        match item {
            Some(LocalClipboardItem::ImagePng(png)) => Some(png),
            Some(other) => panic!("expected an image, got {other:?}"),
            None => None,
        }
    }

    #[test]
    fn a_native_png_is_re_encoded_before_it_goes_to_the_phone() {
        let raw = png_with_text_chunk("SECRET-GPS-1234");
        assert!(
            contains(&raw, b"SECRET-GPS-1234"),
            "the fixture carries metadata"
        );

        let sent = forwarded_png(into_local_item(RawItem::Png(raw.clone()), 1 << 20))
            .expect("a valid PNG is forwarded");

        assert_ne!(sent, raw, "never the raw clipboard bytes");
        assert!(!contains(&sent, b"SECRET-GPS-1234"), "metadata is stripped");
        let decoded = image::load_from_memory(&sent)
            .expect("valid png")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (3, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [10, 20, 30, 255]);
    }

    #[test]
    fn a_crafted_native_png_is_dropped_not_forwarded_raw() {
        let mut huge_ihdr = png_with_text_chunk("x");
        // IHDR starts at byte 8; width and height sit at 16..24.
        huge_ihdr[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        huge_ihdr[20..24].copy_from_slice(&60_000u32.to_be_bytes());
        assert!(into_local_item(RawItem::Png(huge_ihdr), 1 << 20).is_none());

        let mut truncated = png_with_text_chunk("x");
        truncated.truncate(40);
        assert!(into_local_item(RawItem::Png(truncated), 1 << 20).is_none());

        let mut bad_magic = png_with_text_chunk("x");
        bad_magic[1] = b'X';
        assert!(into_local_item(RawItem::Png(bad_magic), 1 << 20).is_none());
    }

    #[test]
    fn an_image_over_the_cap_is_dropped_before_and_after_the_re_encode() {
        let raw = png_with_text_chunk("x");
        assert!(
            into_local_item(RawItem::Png(raw.clone()), raw.len() - 1).is_none(),
            "the raw payload is over the cap"
        );

        // Encoded with the best compression, so the fast re-encode comes out larger than the input.
        let mut dense = Vec::new();
        let pixels = image::RgbaImage::from_fn(96, 96, |x, y| {
            let [r, ..] = (x * 3 + y).to_le_bytes();
            let [g, ..] = (x ^ y).to_le_bytes();
            let [b, ..] = (x * y).to_le_bytes();
            image::Rgba([r, g, b, 255])
        });
        image::codecs::png::PngEncoder::new_with_quality(
            &mut dense,
            image::codecs::png::CompressionType::Best,
            image::codecs::png::FilterType::Adaptive,
        )
        .write_image(&pixels, 96, 96, image::ExtendedColorType::Rgba8)
        .expect("encode png");
        let uncapped = forwarded_png(into_local_item(RawItem::Png(dense.clone()), 1 << 20))
            .expect("forwarded under a generous cap");
        assert!(uncapped.len() > dense.len(), "fixture: the re-encode grows");
        assert!(
            into_local_item(RawItem::Png(dense.clone()), dense.len()).is_none(),
            "the re-encoded PNG is over the cap"
        );
    }

    #[test]
    fn a_dib_becomes_a_png_and_text_passes_through() {
        let rgba = vec![200u8; 4 * 4 * 4];
        let mut dib_bytes = vec![0u8; dib::dib_len(4, 4)];
        dib::write_dib(&mut dib_bytes, 4, 4, &rgba);
        let png = forwarded_png(into_local_item(RawItem::Dib(dib_bytes), 1 << 20))
            .expect("a valid DIB is forwarded");
        assert_eq!(image::load_from_memory(&png).expect("png").width(), 4);

        match into_local_item(
            RawItem::Text {
                text: "hi".into(),
                sensitive: true,
            },
            1,
        ) {
            Some(LocalClipboardItem::Text { text, sensitive }) => {
                assert_eq!((text.as_str(), sensitive), ("hi", true));
            }
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_write_is_still_recorded_as_ours() {
        let mut seen = SeenSeqs::default();
        let result = seen.record_own(failed_write(41), false);
        assert!(result.is_err(), "the failure is still reported");
        assert!(
            !seen.is_new(41),
            "the change the failed write caused is not forwarded"
        );
        assert!(seen.is_new(42), "a later copy is");

        let mut seen = SeenSeqs::default();
        seen.record_own(ok_write(7), false).expect("ok");
        assert!(!seen.is_new(7));
    }

    #[test]
    fn a_failed_sensitive_write_leaves_nothing_pending() {
        let mut seen = SeenSeqs::default();
        seen.record_own(ok_write(1), true).expect("ok");
        assert_eq!(seen.pending_clear, Some(1));
        seen.record_own(failed_write(2), true).expect_err("failed");
        assert_eq!(seen.pending_clear, None);
    }

    #[test]
    fn a_newer_own_write_or_the_fired_timer_ends_the_pending_clear() {
        let mut seen = SeenSeqs::default();
        seen.record_own(ok_write(1), true).expect("ok");
        seen.record_own(ok_write(2), false).expect("ok");
        assert_eq!(seen.pending_clear, None);

        seen.record_own(ok_write(3), true).expect("ok");
        seen.timer_fired(2);
        assert_eq!(
            seen.pending_clear,
            Some(3),
            "a stale timer does not cancel a newer one"
        );
        seen.timer_fired(3);
        assert_eq!(seen.pending_clear, None);
    }

    #[test]
    fn exit_clears_the_pending_sensitive_text_once() {
        let clipboard = WindowsClipboard::new();
        lock(&clipboard.seen)
            .record_own(ok_write(9), true)
            .expect("ok");

        let asked = Cell::new(None);
        clipboard.clear_pending_with(|seq| {
            asked.set(Some(seq));
            Ok(true)
        });
        assert_eq!(asked.get(), Some(9));

        clipboard.clear_pending_with(|_| panic!("nothing is pending any more"));
    }

    #[test]
    fn exit_clears_nothing_without_a_pending_sensitive_write() {
        let clipboard = WindowsClipboard::new();
        clipboard.clear_pending_with(|_| panic!("no sensitive write is pending"));

        lock(&clipboard.seen)
            .record_own(ok_write(4), false)
            .expect("ok");
        clipboard.clear_pending_with(|_| panic!("auto-clear off: the text stays"));
    }

    #[test]
    fn a_busy_clipboard_keeps_the_clear_pending_for_the_retry_and_for_exit() {
        let clipboard = WindowsClipboard::new();
        lock(&clipboard.seen)
            .record_own(ok_write(9), true)
            .expect("ok");

        let busy = auto_clear_with(&clipboard.seen, 9, |_| {
            Err(SynkError::Transport("clipboard is busy".into()))
        });
        assert!(busy.is_err());
        assert_eq!(lock(&clipboard.seen).pending_clear, Some(9));

        let asked = Cell::new(None);
        clipboard.clear_pending_with(|seq| {
            asked.set(Some(seq));
            Ok(true)
        });
        assert_eq!(asked.get(), Some(9), "exit still clears it");
    }

    #[test]
    fn a_finished_auto_clear_is_no_longer_pending() {
        for outcome in [true, false] {
            let clipboard = WindowsClipboard::new();
            lock(&clipboard.seen)
                .record_own(ok_write(9), true)
                .expect("ok");
            assert_eq!(
                auto_clear_with(&clipboard.seen, 9, |_| Ok(outcome)).expect("ran"),
                outcome
            );
            assert_eq!(lock(&clipboard.seen).pending_clear, None);
        }
    }
}
