//! Windows native clipboard branch (text, OTP privacy guard, PNG + CF_DIB images, and zero-poll listener).

pub mod monitor;
pub mod win32_clip;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use synk_core::error::SynkResult;
use synk_core::sanitize::{sanitize_clipboard_image, sanitize_clipboard_text};
use tracing::{debug, info, warn};

/// Clipboard payload captured from the local Windows desktop to forward to Android.
#[derive(Debug, Clone)]
pub enum LocalClipboardItem {
    Text(String),
    ImagePng(Vec<u8>),
}

/// Echo-suppressing Windows clipboard controller shared across daemon tasks.
#[derive(Clone, Default)]
pub struct WindowsClipboard {
    last_written_hash: Arc<Mutex<Option<[u8; 32]>>>,
}

impl WindowsClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write sanitized text from Android onto the Windows clipboard.
    ///
    /// When `is_otp` is true, excludes the entry from Windows Clipboard History & Cloud sync
    /// and optionally clears it after `otp_auto_clear_secs` if still unchanged.
    pub fn write_remote_text(
        &self,
        raw_text: &str,
        is_otp: bool,
        otp_auto_clear_secs: u32,
    ) -> SynkResult<()> {
        let clean = sanitize_clipboard_text(raw_text)?;
        let hash = hash_bytes(clean.as_bytes());
        self.record_self_write(hash);

        win32_clip::set_text(&clean, is_otp)?;
        info!(
            bytes = clean.len(),
            is_otp, "wrote remote text to Windows clipboard"
        );

        if is_otp && otp_auto_clear_secs > 0 {
            let expected_hash = hash;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(u64::from(otp_auto_clear_secs))).await;
                if let Ok(Some(current)) = win32_clip::read_text() {
                    if hash_bytes(current.as_bytes()) == expected_hash {
                        if let Err(err) = win32_clip::clear() {
                            warn!(error = %err, "failed to auto-clear expired OTP from clipboard");
                        } else {
                            debug!("auto-cleared expired OTP from Windows clipboard");
                        }
                    }
                }
            });
        }

        Ok(())
    }

    /// Validate, re-encode, and write a remote image onto the Windows clipboard (PNG + CF_DIB).
    pub fn write_remote_image(&self, raw_bytes: &[u8], max_bytes: usize) -> SynkResult<()> {
        let clean = sanitize_clipboard_image(raw_bytes, max_bytes)?;
        let hash = hash_bytes(&clean.png_bytes);
        self.record_self_write(hash);

        win32_clip::set_image(&clean)?;
        info!(
            width = clean.width,
            height = clean.height,
            png_bytes = clean.png_bytes.len(),
            "wrote sanitized remote image to Windows clipboard"
        );
        Ok(())
    }

    /// Read the current Windows clipboard, returning `None` if it was written by Synk itself.
    pub fn read_local_if_new(&self, allow_images: bool, max_image_bytes: usize) -> Option<LocalClipboardItem> {
        if let Ok(Some(text)) = win32_clip::read_text() {
            let hash = hash_bytes(text.as_bytes());
            if self.consume_if_self_write(hash) {
                return None;
            }
            if sanitize_clipboard_text(&text).is_ok() {
                return Some(LocalClipboardItem::Text(text));
            }
        }

        if allow_images {
            if let Ok(Some(png_bytes)) = win32_clip::read_image_as_png(max_image_bytes) {
                let hash = hash_bytes(&png_bytes);
                if self.consume_if_self_write(hash) {
                    return None;
                }
                return Some(LocalClipboardItem::ImagePng(png_bytes));
            }
        }

        None
    }

    fn record_self_write(&self, hash: [u8; 32]) {
        if let Ok(mut guard) = self.last_written_hash.lock() {
            *guard = Some(hash);
        }
    }

    fn consume_if_self_write(&self, hash: [u8; 32]) -> bool {
        if let Ok(mut guard) = self.last_written_hash.lock() {
            if *guard == Some(hash) {
                *guard = None;
                return true;
            }
        }
        false
    }
}

fn hash_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}
