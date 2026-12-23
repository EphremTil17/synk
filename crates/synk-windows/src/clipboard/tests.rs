//! Tests that drive the REAL Windows clipboard. They are `#[ignore]`d so a normal `cargo test` never
//! touches the user's clipboard; run them with `cargo test -p synk-windows -- --ignored --test-threads=1`.
//! The text that was on the clipboard is restored afterwards (images and other formats are not).

use std::time::Duration;

use synk_core::sanitize::sanitize_clipboard_image_rgba;

use super::win32_clip::{self, formats, put_with, ClipboardGuard, CF_HDROP};
use super::{dib, LocalClipboardItem, WindowsClipboard};

const MAX_IMAGE: usize = 1024 * 1024;

struct RestoreText(Option<String>);

impl RestoreText {
    fn capture() -> Self {
        let _guard = ClipboardGuard::open().expect("open clipboard");
        Self(win32_clip::read_unicode_text())
    }
}

impl Drop for RestoreText {
    fn drop(&mut self) {
        match &self.0 {
            Some(text) => {
                let _ = win32_clip::set_text(text, false);
            }
            None => {
                if let Ok(_guard) = ClipboardGuard::open() {
                    // SAFETY: the clipboard is open under `_guard`, which is what `EmptyClipboard` requires.
                    unsafe { windows_sys::Win32::System::DataExchange::EmptyClipboard() };
                }
            }
        }
    }
}

/// Simulate another application copying `text` along with DWORD-valued private formats.
fn user_copy(text: &str, dwords: &[(u32, u32)]) {
    let _guard = ClipboardGuard::open().expect("open clipboard");
    // SAFETY: the clipboard is open under `_guard`, which is what `EmptyClipboard` requires.
    unsafe { windows_sys::Win32::System::DataExchange::EmptyClipboard() };
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    put_with(13, units.len() * 2, |dst| {
        for (out, unit) in dst.as_chunks_mut::<2>().0.iter_mut().zip(&units) {
            *out = unit.to_ne_bytes();
        }
    })
    .expect("put text");
    for &(format, value) in dwords {
        put_with(format, 4, |dst| dst.copy_from_slice(&value.to_ne_bytes())).expect("put dword");
    }
}

fn read_text_back() -> Option<String> {
    let _guard = ClipboardGuard::open().expect("open clipboard");
    win32_clip::read_unicode_text()
}

fn read(cb: &WindowsClipboard) -> Option<LocalClipboardItem> {
    cb.read_local_if_new(true, MAX_IMAGE)
}

#[test]
#[ignore = "touches the real clipboard"]
fn plain_text_is_forwarded_and_not_sensitive() {
    let _restore = RestoreText::capture();
    user_copy("plain copy", &[]);
    match read(&WindowsClipboard::new()) {
        Some(LocalClipboardItem::Text { text, sensitive }) => {
            assert_eq!(text, "plain copy");
            assert!(!sensitive);
        }
        other => panic!("expected plain text, got {other:?}"),
    }
}

#[test]
#[ignore = "touches the real clipboard"]
fn password_manager_exclusion_formats_hide_the_copy() {
    let _restore = RestoreText::capture();
    let f = formats();
    for (name, dwords) in [
        (
            "ExcludeClipboardContentFromMonitorProcessing",
            vec![(f.exclude_from_monitoring, 1)],
        ),
        ("Clipboard Viewer Ignore", vec![(f.viewer_ignore, 1)]),
        (
            "CanUploadToCloudClipboard = 0",
            vec![(f.can_upload_to_cloud, 0)],
        ),
    ] {
        user_copy("hunter2", &dwords);
        assert!(
            read(&WindowsClipboard::new()).is_none(),
            "{name} must hide the copy"
        );
    }
}

#[test]
#[ignore = "touches the real clipboard"]
fn history_opt_out_marks_text_sensitive_and_cloud_opt_in_does_not_hide_it() {
    let _restore = RestoreText::capture();
    let f = formats();
    user_copy("123456", &[(f.can_include_in_history, 0)]);
    match read(&WindowsClipboard::new()) {
        Some(LocalClipboardItem::Text { text, sensitive }) => {
            assert_eq!(text, "123456");
            assert!(sensitive);
        }
        other => panic!("expected sensitive text, got {other:?}"),
    }

    user_copy(
        "shared",
        &[(f.can_include_in_history, 1), (f.can_upload_to_cloud, 1)],
    );
    match read(&WindowsClipboard::new()) {
        Some(LocalClipboardItem::Text { sensitive, .. }) => assert!(!sensitive),
        other => panic!("expected text, got {other:?}"),
    }
}

#[test]
#[ignore = "touches the real clipboard"]
fn own_write_is_not_echoed_but_the_next_user_copy_is() {
    let _restore = RestoreText::capture();
    let cb = WindowsClipboard::new();
    cb.write_remote_text("from the phone", false, 0)
        .expect("write");
    assert!(read(&cb).is_none(), "own write must be skipped");

    user_copy("typed on the pc", &[]);
    match read(&cb) {
        Some(LocalClipboardItem::Text { text, .. }) => assert_eq!(text, "typed on the pc"),
        other => panic!("expected the user copy, got {other:?}"),
    }
    assert!(
        read(&cb).is_none(),
        "the same change is not forwarded twice"
    );
}

#[test]
#[ignore = "touches the real clipboard"]
fn own_sensitive_write_is_not_echoed() {
    let _restore = RestoreText::capture();
    let cb = WindowsClipboard::new();
    cb.write_remote_text("482910", true, 0).expect("write");
    assert!(read(&cb).is_none());
}

#[tokio::test]
#[ignore = "touches the real clipboard"]
async fn sensitive_text_is_auto_cleared_after_the_timeout() {
    let _restore = RestoreText::capture();
    let cb = WindowsClipboard::new();
    cb.write_remote_text("482910", true, 1).expect("write");
    assert_eq!(read_text_back().as_deref(), Some("482910"));

    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert_eq!(read_text_back(), None, "OTP must be cleared");
}

#[tokio::test]
#[ignore = "touches the real clipboard"]
async fn auto_clear_leaves_a_newer_user_copy_alone() {
    let _restore = RestoreText::capture();
    let cb = WindowsClipboard::new();
    cb.write_remote_text("482910", true, 1).expect("write");
    user_copy("newer user copy", &[]);

    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert_eq!(read_text_back().as_deref(), Some("newer user copy"));
}

#[tokio::test]
#[ignore = "touches the real clipboard"]
async fn exit_clears_pending_sensitive_text_but_not_a_newer_copy() {
    let _restore = RestoreText::capture();
    let cb = WindowsClipboard::new();
    cb.write_remote_text("482910", true, 3600).expect("write");
    cb.clear_pending_sensitive();
    assert_eq!(read_text_back(), None, "the pending OTP is cleared at exit");

    cb.write_remote_text("482910", true, 3600).expect("write");
    user_copy("newer user copy", &[]);
    cb.clear_pending_sensitive();
    assert_eq!(read_text_back().as_deref(), Some("newer user copy"));
}

#[test]
#[ignore = "touches the real clipboard"]
fn dib_only_copy_is_converted_to_png_after_the_clipboard_is_closed() {
    let _restore = RestoreText::capture();
    let rgba = vec![200u8; 4 * 4 * 4];
    {
        let _guard = ClipboardGuard::open().expect("open clipboard");
        // SAFETY: the clipboard is open under `_guard`, which is what `EmptyClipboard` requires.
        unsafe { windows_sys::Win32::System::DataExchange::EmptyClipboard() };
        put_with(8, dib::dib_len(4, 4), |dst| {
            dib::write_dib(dst, 4, 4, &rgba);
        })
        .expect("put dib");
    }
    match read(&WindowsClipboard::new()) {
        Some(LocalClipboardItem::ImagePng(png)) => {
            let decoded = image::load_from_memory(&png).expect("valid png");
            assert_eq!((decoded.width(), decoded.height()), (4, 4));
        }
        other => panic!("expected an image, got {other:?}"),
    }
}

#[test]
#[ignore = "touches the real clipboard"]
fn image_over_the_cap_is_not_forwarded() {
    let _restore = RestoreText::capture();
    {
        let _guard = ClipboardGuard::open().expect("open clipboard");
        // SAFETY: the clipboard is open under `_guard`, which is what `EmptyClipboard` requires.
        unsafe { windows_sys::Win32::System::DataExchange::EmptyClipboard() };
        put_with(formats().png, 2 * MAX_IMAGE, |dst| dst[0] = 0x89).expect("put png");
    }
    assert!(read(&WindowsClipboard::new()).is_none());
}

#[tokio::test]
#[ignore = "touches the real clipboard"]
async fn listener_signals_a_clipboard_change() {
    let _restore = RestoreText::capture();
    let notify = super::monitor::spawn_clipboard_listener();
    tokio::time::sleep(Duration::from_millis(200)).await;
    user_copy("ping", &[]);
    tokio::time::timeout(Duration::from_secs(2), notify.notified())
        .await
        .expect("WM_CLIPBOARDUPDATE must wake the listener");
}

#[test]
#[ignore = "touches the real clipboard"]
fn own_image_write_is_not_echoed() {
    let _restore = RestoreText::capture();
    let png = small_png();

    let cb = WindowsClipboard::new();
    let png_len = cb.write_remote_image(&png, MAX_IMAGE).expect("write image");
    assert!(png_len > 0);
    assert!(read(&cb).is_none(), "own image write must be skipped");
}

fn small_png() -> Vec<u8> {
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode png");
    png
}

/// The files on the clipboard, as Windows reads them for a paste.
fn files_back() -> Vec<String> {
    use windows_sys::Win32::System::DataExchange::GetClipboardData;
    use windows_sys::Win32::UI::Shell::DragQueryFileW;
    let _guard = ClipboardGuard::open().expect("open clipboard");
    // SAFETY: the clipboard is open under `_guard`, so its handle stays valid; each name is read into
    // a buffer of the length passed.
    unsafe {
        let drop = GetClipboardData(CF_HDROP);
        let count = DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0);
        (0..count)
            .map(|index| {
                let mut name = [0u16; 512];
                let length = DragQueryFileW(drop, index, name.as_mut_ptr(), 512) as usize;
                String::from_utf16_lossy(&name[..length])
            })
            .collect()
    }
}

#[test]
#[ignore = "touches the real clipboard"]
fn copied_files_and_pictures_paste_as_files_and_are_not_echoed() {
    let _restore = RestoreText::capture();
    let cb = WindowsClipboard::new();
    let paths = [r"C:\Synk\été 日本.jpg", r"C:\Synk\Trip"];
    cb.write_files(&paths.map(Into::into), None).expect("write");
    assert_eq!(files_back(), paths);
    assert!(read(&cb).is_none(), "own files are skipped");

    let picture = sanitize_clipboard_image_rgba(&small_png(), MAX_IMAGE).expect("a picture");
    cb.write_files(&[paths[0].into()], Some(&picture))
        .expect("write");
    assert_eq!(files_back(), paths[..1]);
    assert!(read(&cb).is_none(), "own picture is skipped");
    match read(&WindowsClipboard::new()) {
        Some(LocalClipboardItem::ImagePng(png)) => {
            assert_eq!(image::load_from_memory(&png).expect("png").width(), 3);
        }
        other => panic!("another program finds the picture, got {other:?}"),
    }
}
