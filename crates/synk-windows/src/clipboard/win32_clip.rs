use std::io::Cursor;
use std::mem::size_of;
use std::ptr::{copy_nonoverlapping, null_mut};
use std::thread;
use std::time::Duration;

use image::{ImageFormat, RgbaImage};
use synk_core::error::{SynkError, SynkResult};
use synk_core::sanitize::SanitizedImage;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;

/// RAII guard guaranteeing `CloseClipboard()` is always invoked on scope exit.
struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> SynkResult<Self> {
        for _ in 0..6 {
            let ok = unsafe { OpenClipboard(null_mut()) };
            if ok != 0 {
                return Ok(Self);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(SynkError::Transport(
            "Windows clipboard is busy (OpenClipboard failed after retries)".to_string(),
        ))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

/// Clear the Windows clipboard completely (used for OTP auto-expiry).
pub fn clear() -> SynkResult<()> {
    let _guard = ClipboardGuard::open()?;
    unsafe {
        EmptyClipboard();
    }
    Ok(())
}

/// Write UTF-8 text to Windows clipboard, optionally marking it private against Clipboard History.
pub fn set_text(text: &str, exclude_from_history: bool) -> SynkResult<()> {
    let _guard = ClipboardGuard::open()?;
    unsafe {
        EmptyClipboard();
    }

    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_slice =
        unsafe { std::slice::from_raw_parts(utf16.as_ptr().cast::<u8>(), utf16.len() * 2) };
    put_clipboard_bytes(CF_UNICODETEXT, byte_slice)?;

    if exclude_from_history {
        let zero_dword = 0u32.to_ne_bytes();
        let one_dword = 1u32.to_ne_bytes();
        if let Some(fmt) = register_format("CanIncludeInClipboardHistory") {
            let _ = put_clipboard_bytes(fmt, &zero_dword);
        }
        if let Some(fmt) = register_format("CanUploadToCloudClipboard") {
            let _ = put_clipboard_bytes(fmt, &zero_dword);
        }
        if let Some(fmt) = register_format("ExcludeClipboardContentFromMonitorProcessing") {
            let _ = put_clipboard_bytes(fmt, &one_dword);
        }
    }

    Ok(())
}

/// Write a sanitized image in BOTH `"PNG"` (modern apps) and `CF_DIB` (classic Win32 apps).
pub fn set_image(img: &SanitizedImage) -> SynkResult<()> {
    let _guard = ClipboardGuard::open()?;
    unsafe {
        EmptyClipboard();
    }

    if let Some(png_fmt) = register_format("PNG") {
        put_clipboard_bytes(png_fmt, &img.png_bytes)?;
    }

    let dib_bytes = build_cf_dib_bytes(img);
    put_clipboard_bytes(CF_DIB, &dib_bytes)?;
    Ok(())
}

/// Read UTF-8 text from the Windows clipboard if available.
pub fn read_text() -> SynkResult<Option<String>> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return Ok(None);
    }

    let _guard = ClipboardGuard::open()?;
    let Some(bytes) = get_clipboard_bytes(CF_UNICODETEXT) else {
        return Ok(None);
    };

    let u16_len = bytes.len() / 2;
    let mut units = Vec::with_capacity(u16_len);
    for &chunk in bytes.as_chunks::<2>().0 {
        let unit = u16::from_ne_bytes(chunk);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }

    Ok(Some(String::from_utf16_lossy(&units)))
}

/// Read an image from the Windows clipboard as clean PNG bytes (`"PNG"` first, fallback to `CF_DIB`).
pub fn read_image_as_png(max_bytes: usize) -> SynkResult<Option<Vec<u8>>> {
    let png_fmt = register_format("PNG");
    let has_png = png_fmt.is_some_and(|fmt| unsafe { IsClipboardFormatAvailable(fmt) } != 0);
    let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB) } != 0;

    if !has_png && !has_dib {
        return Ok(None);
    }

    let _guard = ClipboardGuard::open()?;

    if let Some(fmt) = png_fmt {
        if has_png {
            if let Some(raw) = get_clipboard_bytes(fmt) {
                if raw.len() <= max_bytes {
                    return Ok(Some(raw));
                }
            }
        }
    }

    if has_dib {
        if let Some(dib) = get_clipboard_bytes(CF_DIB) {
            if let Some(png) = dib_to_png(&dib, max_bytes) {
                return Ok(Some(png));
            }
        }
    }

    Ok(None)
}

fn register_format(name: &str) -> Option<u32> {
    let mut wide: Vec<u16> = name.encode_utf16().collect();
    wide.push(0);
    let id = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
    if id == 0 { None } else { Some(id) }
}

fn put_clipboard_bytes(format: u32, data: &[u8]) -> SynkResult<()> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, data.len());
        if hmem.is_null() {
            return Err(SynkError::Transport("GlobalAlloc failed for clipboard".to_string()));
        }

        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            GlobalFree(hmem);
            return Err(SynkError::Transport("GlobalLock failed for clipboard".to_string()));
        }

        copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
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

fn get_clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    unsafe {
        let handle = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        if size == 0 {
            return None;
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), size);
        let copied = slice.to_vec();
        GlobalUnlock(handle);
        Some(copied)
    }
}

/// Build a bottom-up 32-bit BGRA `CF_DIB` buffer from sanitized RGBA8 pixels.
fn build_cf_dib_bytes(img: &SanitizedImage) -> Vec<u8> {
    let header_size = size_of::<BITMAPINFOHEADER>();
    let pixel_bytes = (img.width as usize) * (img.height as usize) * 4;
    let mut out = Vec::with_capacity(header_size + pixel_bytes);

    let header = BITMAPINFOHEADER {
        biSize: header_size as u32,
        biWidth: img.width as i32,
        biHeight: img.height as i32, // Positive = bottom-up rows
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: pixel_bytes as u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    let header_slice = unsafe {
        std::slice::from_raw_parts((&header as *const BITMAPINFOHEADER).cast::<u8>(), header_size)
    };
    out.extend_from_slice(header_slice);

    let row_stride = (img.width as usize) * 4;
    for y in (0..img.height as usize).rev() {
        let row = &img.rgba8_pixels[y * row_stride..(y + 1) * row_stride];
        for &px in row.as_chunks::<4>().0 {
            out.push(px[2]); // B
            out.push(px[1]); // G
            out.push(px[0]); // R
            out.push(px[3]); // A
        }
    }

    out
}

/// Convert a standard uncompressed 24-bit or 32-bit `CF_DIB` into clean PNG bytes.
fn dib_to_png(dib: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    let header_min = size_of::<BITMAPINFOHEADER>();
    if dib.len() < header_min {
        return None;
    }

    let header: BITMAPINFOHEADER =
        unsafe { std::ptr::read_unaligned(dib.as_ptr().cast::<BITMAPINFOHEADER>()) };

    let width = u32::try_from(header.biWidth).ok()?;
    let top_down = header.biHeight < 0;
    let height = header.biHeight.unsigned_abs();
    if width == 0 || height == 0 || width > 10_000 || height > 10_000 {
        return None;
    }
    if header.biCompression != BI_RGB || (header.biBitCount != 32 && header.biBitCount != 24) {
        return None;
    }

    let pixel_offset = header.biSize as usize;
    let bytes_per_px = (header.biBitCount / 8) as usize;
    let row_stride = (width as usize * bytes_per_px).div_ceil(4) * 4;
    let required = pixel_offset.checked_add(row_stride.checked_mul(height as usize)?)?;
    if dib.len() < required {
        return None;
    }

    let mut rgba = RgbaImage::new(width, height);
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let row_start = pixel_offset + src_y * row_stride;
        for x in 0..width as usize {
            let p = row_start + x * bytes_per_px;
            let b = dib[p];
            let g = dib[p + 1];
            let r = dib[p + 2];
            let a = if bytes_per_px == 4 {
                let raw_a = dib[p + 3];
                if raw_a == 0 { 255 } else { raw_a }
            } else {
                255
            };
            rgba.put_pixel(x as u32, y as u32, image::Rgba([r, g, b, a]));
        }
    }

    let mut png_bytes = Vec::new();
    rgba.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .ok()?;
    if png_bytes.len() > max_bytes {
        return None;
    }
    Some(png_bytes)
}
