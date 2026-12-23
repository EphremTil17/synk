//! Raw Win32 clipboard access. Every function here is blocking; call from `spawn_blocking` or a dedicated thread.

use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{copy_nonoverlapping, null_mut};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use synk_core::error::{SynkError, SynkResult};
use synk_core::sanitize::text_guard::MAX_CLIPBOARD_TEXT_BYTES;
use synk_core::sanitize::SanitizedImage;
use tracing::debug;
use windows_sys::w;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};

use super::dib;

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
pub(super) const CF_HDROP: u32 = 15;
const OPEN_ATTEMPTS: u32 = 10;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(15);
/// A DIB is uncompressed, so its raw size is a multiple of the PNG it converts to.
const DIB_CAP_FACTOR: usize = 4;

/// Clipboard format ids, registered once per process.
pub(super) struct Formats {
    pub(super) png: u32,
    pub(super) exclude_from_monitoring: u32,
    pub(super) viewer_ignore: u32,
    pub(super) can_include_in_history: u32,
    pub(super) can_upload_to_cloud: u32,
}

pub(super) fn formats() -> &'static Formats {
    static FORMATS: OnceLock<Formats> = OnceLock::new();
    // SAFETY: every name is a NUL-terminated wide-string literal from `w!`.
    FORMATS.get_or_init(|| unsafe {
        Formats {
            png: RegisterClipboardFormatW(w!("PNG")),
            exclude_from_monitoring: RegisterClipboardFormatW(w!(
                "ExcludeClipboardContentFromMonitorProcessing"
            )),
            viewer_ignore: RegisterClipboardFormatW(w!("Clipboard Viewer Ignore")),
            can_include_in_history: RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
            can_upload_to_cloud: RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
        }
    })
}

/// RAII guard guaranteeing `CloseClipboard()` is always invoked on scope exit.
pub(super) struct ClipboardGuard;

impl ClipboardGuard {
    pub(super) fn open() -> SynkResult<Self> {
        for attempt in 0..OPEN_ATTEMPTS {
            // SAFETY: a null owner window is allowed; a successful open is paired with `CloseClipboard` in `Drop`.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                return Ok(Self);
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                thread::sleep(OPEN_RETRY_DELAY);
            }
        }
        Err(SynkError::Transport(
            "Windows clipboard is busy (OpenClipboard failed after retries)".to_string(),
        ))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: a `ClipboardGuard` exists only after `OpenClipboard` succeeded on this thread, so this is the matching close.
        unsafe {
            CloseClipboard();
        }
    }
}

/// What was found on the clipboard. `Dib` still has to be converted to PNG, after the clipboard is closed.
pub(crate) enum RawItem {
    Text { text: String, sensitive: bool },
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

/// Result of one locked read: the clipboard sequence number it belongs to, and the item if one is forwardable.
pub(crate) struct LocalRead {
    pub seq: u32,
    pub item: Option<RawItem>,
}

/// The clipboard's change counter; it advances on every content change and needs no `OpenClipboard`.
pub(crate) fn sequence_number() -> u32 {
    // SAFETY: the call takes no arguments and touches no caller memory.
    unsafe { GetClipboardSequenceNumber() }
}

/// `true` when a payload of `size` bytes may be copied out under `cap`.
const fn within_cap(size: usize, cap: usize) -> bool {
    size != 0 && size <= cap
}

/// Read the forwardable item under ONE clipboard open.
///
/// `is_new(seq)` is asked once the clipboard is open; `Ok(None)` means it said no and nothing was copied.
/// Copies carrying `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore` or
/// `CanUploadToCloudClipboard = 0` yield `item: None`; `CanIncludeInClipboardHistory = 0` marks text
/// `sensitive` and suppresses images (the image path has no way to carry the flag).
pub(super) fn read_local(
    allow_images: bool,
    max_image_bytes: usize,
    is_new: impl FnOnce(u32) -> bool,
) -> SynkResult<Option<LocalRead>> {
    read_local_with(
        sequence_number,
        || {
            format_available(CF_UNICODETEXT)
                || (allow_images && (format_available(formats().png) || format_available(CF_DIB)))
        },
        ClipboardGuard::open,
        is_new,
        || read_item(allow_images, max_image_bytes),
    )
}

/// The decision logic of [`read_local`] over injected clipboard access. `open` returns the guard that
/// keeps the clipboard open, `read_item` runs while it is held.
///
/// When nothing forwardable is there, the sequence number reported as handled is the one read BEFORE the
/// format checks (`has_forwardable`): a copy that lands during them carries a newer number, so it is
/// still forwarded.
fn read_local_with<G>(
    mut sequence: impl FnMut() -> u32,
    has_forwardable: impl FnOnce() -> bool,
    open: impl FnOnce() -> SynkResult<G>,
    is_new: impl FnOnce(u32) -> bool,
    read_item: impl FnOnce() -> Option<RawItem>,
) -> SynkResult<Option<LocalRead>> {
    let peeked_seq = sequence();
    if !has_forwardable() {
        return Ok(Some(LocalRead {
            seq: peeked_seq,
            item: None,
        }));
    }

    let _guard = open()?;
    let seq = sequence();
    if !is_new(seq) {
        return Ok(None);
    }
    Ok(Some(LocalRead {
        seq,
        item: read_item(),
    }))
}

/// Caller must hold the clipboard open.
fn read_item(allow_images: bool, max_image_bytes: usize) -> Option<RawItem> {
    let f = formats();
    if format_available(f.exclude_from_monitoring) || format_available(f.viewer_ignore) {
        return None;
    }
    if read_dword(f.can_upload_to_cloud) == Some(0) {
        return None;
    }
    let sensitive = read_dword(f.can_include_in_history) == Some(0);

    if let Some(text) = read_unicode_text() {
        return Some(RawItem::Text { text, sensitive });
    }
    if !allow_images || sensitive {
        return None;
    }
    if let Some(png) = read_bytes_capped(f.png, max_image_bytes) {
        return Some(RawItem::Png(png));
    }
    read_bytes_capped(CF_DIB, max_image_bytes.saturating_mul(DIB_CAP_FACTOR)).map(RawItem::Dib)
}

fn format_available(format: u32) -> bool {
    // SAFETY: any format id may be queried; no clipboard ownership is needed.
    format != 0 && unsafe { IsClipboardFormatAvailable(format) } != 0
}

/// First DWORD of a clipboard format; caller must hold the clipboard open.
fn read_dword(format: u32) -> Option<u32> {
    if !format_available(format) {
        return None;
    }
    // SAFETY: the caller holds the clipboard open, so the handle belongs to the clipboard and stays valid. The data is read only between `GlobalLock` and `GlobalUnlock`, after checking it is at least 4 bytes.
    unsafe {
        let handle = GetClipboardData(format);
        if handle.is_null() || GlobalSize(handle) < 4 {
            return None;
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return None;
        }
        let value = ptr.cast::<u32>().read_unaligned();
        GlobalUnlock(handle);
        Some(value)
    }
}

/// `CF_UNICODETEXT` as a `String`, straight from the locked buffer; caller must hold the clipboard open.
///
/// `None` when there is no text, it is empty, or it is over `MAX_CLIPBOARD_TEXT_BYTES`. Only the first
/// `MAX + 1` units are scanned for the terminator: UTF-8 needs at least one byte per UTF-16 unit, so a
/// longer string can never fit.
pub(super) fn read_unicode_text() -> Option<String> {
    if !format_available(CF_UNICODETEXT) {
        return None;
    }
    // SAFETY: the caller holds the clipboard open, so the handle stays valid. `GlobalLock` pins `GlobalSize` bytes, so the slice of `size / 2` units lies inside that allocation (global memory is at least 8-byte aligned), and the text is copied out before `GlobalUnlock`.
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return None;
        }
        let units = GlobalSize(handle) / 2;
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return None;
        }
        let all = std::slice::from_raw_parts(ptr.cast::<u16>(), units);
        let scan = &all[..all.len().min(MAX_CLIPBOARD_TEXT_BYTES + 1)];
        let text = scan
            .iter()
            .position(|&unit| unit == 0)
            .filter(|&n| n > 0)
            .map(|n| String::from_utf16_lossy(&scan[..n]))
            .filter(|text| text.len() <= MAX_CLIPBOARD_TEXT_BYTES);
        GlobalUnlock(handle);
        text
    }
}

/// Copy a clipboard format out of the open clipboard, checking its size against `cap` BEFORE copying.
fn read_bytes_capped(format: u32, cap: usize) -> Option<Vec<u8>> {
    if !format_available(format) {
        return None;
    }
    // SAFETY: the caller holds the clipboard open, so the handle stays valid. `GlobalLock` pins `size` bytes, which is what the slice covers, and the bytes are copied out before `GlobalUnlock`.
    unsafe {
        let handle = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        if !within_cap(size, cap) {
            debug!(
                format,
                size, cap, "clipboard image payload over its cap; not copied"
            );
            return None;
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return None;
        }
        let copy = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        GlobalUnlock(handle);
        Some(copy)
    }
}

/// Allocate `len` zeroed bytes, let `fill` write them in place, and hand them to the open clipboard.
pub(super) fn put_with(format: u32, len: usize, fill: impl FnOnce(&mut [u8])) -> SynkResult<()> {
    // SAFETY: `hmem` is a fresh movable allocation of `len` bytes, locked while `fill` writes the `len`-byte slice and unlocked before the clipboard takes it. When `SetClipboardData` fails the clipboard did not take it, so it is freed here. The caller holds the clipboard open.
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, len);
        if hmem.is_null() {
            return Err(SynkError::Transport(
                "GlobalAlloc failed for clipboard".to_string(),
            ));
        }
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            GlobalFree(hmem);
            return Err(SynkError::Transport(
                "GlobalLock failed for clipboard".to_string(),
            ));
        }
        fill(std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len));
        GlobalUnlock(hmem);

        if SetClipboardData(format, hmem).is_null() {
            GlobalFree(hmem);
            return Err(SynkError::Transport(format!(
                "SetClipboardData failed for format {format}"
            )));
        }
    }
    Ok(())
}

fn put_bytes(format: u32, data: &[u8]) -> SynkResult<()> {
    // SAFETY: `dst` is exactly `data.len()` bytes (`put_with` allocated that), and it is a fresh allocation, so the ranges cannot overlap.
    put_with(format, data.len(), |dst| unsafe {
        copy_nonoverlapping(data.as_ptr(), dst.as_mut_ptr(), data.len());
    })
}

fn empty() -> SynkResult<()> {
    // SAFETY: the caller holds the clipboard open.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(SynkError::Transport("EmptyClipboard failed".to_string()));
    }
    Ok(())
}

/// A write that opened the clipboard: the sequence number it left behind and whether it succeeded.
///
/// The number is recorded even when the write failed partway, because the clipboard changed anyway.
pub(super) struct Write {
    pub(super) seq: u32,
    pub(super) result: SynkResult<()>,
}

/// Empty the clipboard, run `body` on it, and close it. A failed `body` empties the clipboard again, so
/// a half-written item never stays behind. Closing advances the counter (Windows synthesizes the other
/// text/image formats), so the sequence number is read after the close. If another app writes between
/// the close and the read, its update is recorded as ours and not forwarded.
///
/// `Err` only when the clipboard could not be opened; nothing changed then.
fn write_clipboard(body: impl FnOnce() -> SynkResult<()>) -> SynkResult<Write> {
    write_clipboard_with(ClipboardGuard::open, empty, sequence_number, body)
}

/// The sequence of [`write_clipboard`] over injected clipboard access; `open` returns the guard that
/// keeps the clipboard open until it is dropped.
fn write_clipboard_with<G>(
    open: impl FnOnce() -> SynkResult<G>,
    mut empty: impl FnMut() -> SynkResult<()>,
    sequence: impl FnOnce() -> u32,
    body: impl FnOnce() -> SynkResult<()>,
) -> SynkResult<Write> {
    let guard = open()?;
    let result = empty().and_then(|()| body());
    if result.is_err() {
        // Never leave a half-written item, or an unprotected secret, on the clipboard.
        let _ = empty();
    }
    drop(guard);
    Ok(Write {
        seq: sequence(),
        result,
    })
}

/// Empty the open clipboard if its sequence number, from `current`, is still `seq`.
fn clear_if_seq_with(
    seq: u32,
    current: impl FnOnce() -> u32,
    empty: impl FnOnce() -> SynkResult<()>,
) -> SynkResult<bool> {
    if current() != seq {
        return Ok(false);
    }
    empty()?;
    Ok(true)
}

/// Clear the clipboard if it still holds the write with sequence number `seq`. Returns whether it cleared.
pub(super) fn clear_if_seq(seq: u32) -> SynkResult<bool> {
    let _guard = ClipboardGuard::open()?;
    clear_if_seq_with(seq, sequence_number, empty)
}

/// Write text to the clipboard, marking it private against Clipboard History and cloud sync when
/// `sensitive`. If any part cannot be written the clipboard is emptied and the result is an error.
pub(super) fn set_text(text: &str, sensitive: bool) -> SynkResult<Write> {
    write_clipboard(|| {
        let units = text.encode_utf16().count() + 1;
        put_with(CF_UNICODETEXT, units * 2, |dst| {
            let encoded = text.encode_utf16().chain(std::iter::once(0));
            for (out, unit) in dst.as_chunks_mut::<2>().0.iter_mut().zip(encoded) {
                *out = unit.to_ne_bytes();
            }
        })?;

        if sensitive {
            let f = formats();
            put_bytes(f.can_include_in_history, &0u32.to_ne_bytes())?;
            put_bytes(f.can_upload_to_cloud, &0u32.to_ne_bytes())?;
            put_bytes(f.exclude_from_monitoring, &1u32.to_ne_bytes())?;
        }
        Ok(())
    })
}

/// Write a sanitized image as both `"PNG"` (modern apps) and `CF_DIB` (classic Win32 apps).
pub(super) fn set_image(img: &SanitizedImage) -> SynkResult<Write> {
    write_clipboard(|| put_image(img))
}

fn put_image(img: &SanitizedImage) -> SynkResult<()> {
    let pixels = img
        .rgba8_pixels
        .as_deref()
        .ok_or_else(|| SynkError::Sanitize("sanitized image has no pixel data".into()))?;
    put_bytes(formats().png, &img.png_bytes)?;
    put_with(CF_DIB, dib::dib_len(img.width, img.height), |dst| {
        dib::write_dib(dst, img.width, img.height, pixels);
    })
}

/// Write files and folders as Explorer's Copy does (`CF_HDROP`), with `picture` beside them.
pub(super) fn set_files(paths: &[PathBuf], picture: Option<&SanitizedImage>) -> SynkResult<Write> {
    write_clipboard(|| {
        put_bytes(CF_HDROP, &drop_files(paths))?;
        picture.map_or(Ok(()), put_image)
    })
}

/// A `DROPFILES` header followed by the paths in UTF-16, each NUL-terminated, and one more NUL.
fn drop_files(paths: &[PathBuf]) -> Vec<u8> {
    const HEADER_BYTES: u32 = 20;
    const WIDE: u32 = 1;
    let header = [HEADER_BYTES, 0, 0, 0, WIDE];
    let names = paths
        .iter()
        .flat_map(|path| path.as_os_str().encode_wide().chain([0]))
        .chain([0]);
    header
        .into_iter()
        .flat_map(u32::to_ne_bytes)
        .chain(names.flat_map(u16::to_ne_bytes))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn within_cap_rejects_empty_and_oversized_payloads() {
        assert!(!within_cap(0, 100));
        assert!(within_cap(1, 100));
        assert!(within_cap(100, 100));
        assert!(!within_cap(101, 100));
        assert!(!within_cap(usize::MAX, 100));
    }

    #[test]
    fn a_file_list_holds_every_path_in_utf16_and_ends_twice() {
        let paths = [r"C:\a b.txt", r"C:\Fotos\été 日本 😀.jpg"];
        let bytes = drop_files(&paths.map(PathBuf::from));
        let (header, names) = bytes.split_at(20);
        let header: Vec<u32> = (header.as_chunks().0.iter())
            .map(|word| u32::from_ne_bytes(*word))
            .collect();
        assert_eq!(header, [20, 0, 0, 0, 1], "names start at 20 and are wide");
        let names: Vec<u16> = (names.as_chunks().0.iter())
            .map(|unit| u16::from_ne_bytes(*unit))
            .collect();
        assert_eq!(
            String::from_utf16(&names).unwrap(),
            format!("{}\0{}\0\0", paths[0], paths[1])
        );
    }

    #[test]
    fn an_empty_clipboard_reports_the_sequence_read_before_the_format_checks() {
        let clipboard_seq = std::cell::Cell::new(5);
        let reads = std::cell::Cell::new(0);
        let read = read_local_with(
            || {
                reads.set(reads.get() + 1);
                clipboard_seq.get()
            },
            || {
                // A copy lands while the formats are being checked.
                clipboard_seq.set(6);
                false
            },
            || -> SynkResult<()> { panic!("nothing to read: the clipboard is not opened") },
            |_| panic!("not asked"),
            || panic!("not read"),
        )
        .expect("ok")
        .expect("a read");
        assert_eq!((read.seq, read.item.is_none()), (5, true));
        assert_eq!(reads.get(), 1, "the sequence is not read again");
        assert_eq!(
            clipboard_seq.get(),
            6,
            "the copy that landed has a newer number"
        );
    }

    #[test]
    fn a_new_change_is_read_under_the_open_clipboard_with_its_own_sequence() {
        let clipboard_seq = std::cell::Cell::new(5);
        let read = read_local_with(
            || clipboard_seq.get(),
            || {
                clipboard_seq.set(6);
                true
            },
            || Ok(()),
            |seq| seq == 6,
            || Some(RawItem::Png(vec![1])),
        )
        .expect("ok")
        .expect("a read");
        assert_eq!(read.seq, 6);
        assert!(read.item.is_some());

        let skipped = read_local_with(|| 6, || true, || Ok(()), |_| false, || panic!("not read"))
            .expect("ok");
        assert!(skipped.is_none());
    }

    /// A guard that records when the clipboard was closed.
    struct Closed<'a>(&'a std::cell::Cell<bool>);

    impl Drop for Closed<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    #[test]
    fn a_write_that_fails_partway_still_returns_its_sequence_after_the_close() {
        let closed = std::cell::Cell::new(false);
        let empties = std::cell::Cell::new(0);
        let write = write_clipboard_with(
            || Ok(Closed(&closed)),
            || {
                empties.set(empties.get() + 1);
                Ok(())
            },
            || {
                assert!(closed.get(), "the sequence is read after the close");
                9
            },
            || Err(SynkError::Transport("SetClipboardData failed".into())),
        )
        .expect("the clipboard was opened, so the sequence is reported");
        assert_eq!(write.seq, 9);
        assert!(write.result.is_err(), "the failure is still reported");
        assert_eq!(empties.get(), 2, "the half-written item is emptied again");
    }

    #[test]
    fn a_write_that_cannot_open_the_clipboard_changed_nothing() {
        let empties = std::cell::Cell::new(0);
        let result = write_clipboard_with(
            || -> SynkResult<()> { Err(SynkError::Transport("busy".into())) },
            || {
                empties.set(empties.get() + 1);
                Ok(())
            },
            || panic!("no sequence to report"),
            || panic!("nothing is written"),
        );
        assert!(result.is_err());
        assert_eq!(empties.get(), 0);
    }

    #[test]
    fn clear_if_seq_only_empties_the_clipboard_it_wrote() {
        let emptied = std::cell::Cell::new(0);
        let empty = || {
            emptied.set(emptied.get() + 1);
            Ok(())
        };
        assert!(clear_if_seq_with(7, || 7, empty).expect("same write"));
        assert_eq!(emptied.get(), 1);
        assert!(!clear_if_seq_with(7, || 8, empty).expect("newer copy"));
        assert_eq!(emptied.get(), 1, "a newer copy is left alone");
    }
}
