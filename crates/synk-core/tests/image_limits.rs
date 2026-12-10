//! Memory-bound checks for the image sanitizer, measured with a counting allocator.

#![cfg(feature = "image-sanitize")]
#![expect(
    clippy::unwrap_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, GrayImage, ImageEncoder, ImageFormat};
use synk_core::sanitize::sanitize_clipboard_image;

struct Counting;

thread_local! {
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every method forwards its arguments unchanged to `System`, so it keeps the trait contract.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            let _ = LARGEST.try_with(|l| l.set(l.get().max(layout.size())));
            System.alloc(layout)
        }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            System.dealloc(ptr, layout);
        }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
        unsafe {
            let _ = LARGEST.try_with(|l| l.set(l.get().max(new_size)));
            System.realloc(ptr, layout, new_size)
        }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const LIMIT: usize = 64 * 1024 * 1024;

fn largest_allocation_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    LARGEST.with(|l| l.set(0));
    let out = f();
    (out, LARGEST.with(Cell::get))
}

fn flat_png(width: u32, height: u32) -> Vec<u8> {
    let img = GrayImage::new(width, height);
    let mut raw = Vec::new();
    img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png)
        .unwrap();
    raw
}

#[test]
fn oversized_png_is_rejected_before_any_pixel_buffer_exists() {
    for (width, height) in [(10_000, 10_000), (9_000, 8_000)] {
        let raw = flat_png(width, height);
        assert!(
            raw.len() < 1024 * 1024,
            "{width}x{height} PNG must be small ({})",
            raw.len()
        );

        let (result, largest) =
            largest_allocation_during(|| sanitize_clipboard_image(&raw, raw.len()));
        let err = result.expect_err("pixel cap must reject").to_string();
        assert!(
            err.contains("out of safe bounds"),
            "unexpected error: {err}"
        );
        assert!(
            largest < LIMIT,
            "{width}x{height}: largest allocation {largest} bytes"
        );
    }
}

#[test]
fn twelve_megapixel_jpeg_passes_within_the_memory_bound() {
    let (width, height) = (4000u32, 3000u32);
    let rgb: Vec<u8> = (0..width * height * 3)
        .map(|i| (i / 3 % 251) as u8)
        .collect();
    let mut raw = Vec::new();
    JpegEncoder::new_with_quality(&mut raw, 60)
        .write_image(&rgb, width, height, ExtendedColorType::Rgb8)
        .unwrap();

    let (result, largest) =
        largest_allocation_during(|| sanitize_clipboard_image(&raw, 32 * 1024 * 1024));
    let clean = result.expect("12 MP JPEG must be accepted");
    assert_eq!((clean.width, clean.height), (width, height));
    assert!(largest < LIMIT, "largest allocation {largest} bytes");
}

/// SOI and a progressive (SOF2) frame header and nothing else: a few dozen bytes that claim an image
/// whose decoder working memory would be over the budget.
fn progressive_header(width: u16, height: u16, components: u8) -> Vec<u8> {
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xC2];
    jpeg.extend_from_slice(&(8 + 3 * u16::from(components)).to_be_bytes());
    jpeg.push(8);
    jpeg.extend_from_slice(&height.to_be_bytes());
    jpeg.extend_from_slice(&width.to_be_bytes());
    jpeg.push(components);
    for id in 1..=components {
        jpeg.extend_from_slice(&[id, 0x11, 0]);
    }
    jpeg
}

#[test]
fn oversized_progressive_jpeg_is_rejected_without_a_large_allocation() {
    for (width, height, components) in [(8000, 8000, 3), (7000, 7000, 4)] {
        let raw = progressive_header(width, height, components);
        // The same header behind a stuffed byte, which the decoder skips and a strict scan would not.
        let mut padded = raw[..3].to_vec();
        padded.extend_from_slice(&[0x00, 0xFF]);
        padded.extend_from_slice(&raw[3..]);
        for raw in [raw, padded] {
            let started = std::time::Instant::now();
            let (result, largest) =
                largest_allocation_during(|| sanitize_clipboard_image(&raw, raw.len()));
            let err = result.expect_err("must be rejected").to_string();
            assert!(err.contains("would need"), "unexpected error: {err}");
            assert!(
                largest < 1024 * 1024,
                "{width}x{height}x{components}: largest allocation {largest} bytes"
            );
            assert!(started.elapsed() < std::time::Duration::from_millis(500));
        }
    }
}

/// A fake 8x8 sequential frame header hidden inside a "segment" whose marker is `FF 01`, an `RSTn` or
/// `FF D8`: the decoder skips such a segment by its length, so the real progressive frame behind it
/// is the one it decodes. A scan that took the fake header for the frame would pass the file.
#[test]
fn a_sequential_frame_header_hidden_in_a_skipped_segment_does_not_hide_the_real_frame() {
    let fake_sof0 = [0xFF, 0xC0, 0, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0];
    for marker in [0x01u8, 0xD0, 0xD7, 0xD8] {
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, marker];
        jpeg.extend_from_slice(&(2 + u16::try_from(fake_sof0.len()).unwrap()).to_be_bytes());
        jpeg.extend_from_slice(&fake_sof0);
        jpeg.extend_from_slice(&progressive_header(8000, 8000, 3)[2..]);
        let (result, largest) =
            largest_allocation_during(|| sanitize_clipboard_image(&jpeg, jpeg.len()));
        let err = result.expect_err("must be rejected").to_string();
        assert!(err.contains("would need"), "marker {marker:#x}: {err}");
        assert!(
            largest < 1024 * 1024,
            "marker {marker:#x}: largest allocation {largest} bytes"
        );
    }
}
