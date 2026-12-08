use std::io::Cursor;

use image::ImageFormat;

use crate::error::{SynkError, SynkResult};

/// Maximum pixel edge allowed to defend against decompression bombs (10,000 x 10,000 px).
pub const MAX_IMAGE_DIMENSION: u32 = 10_000;

/// Supported image formats verified strictly by magic bytes (never by filename extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedImageFormat {
    Png,
    Jpeg,
    Webp,
    Bmp,
    Gif,
}

impl DetectedImageFormat {
    fn to_image_crate_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Webp => ImageFormat::WebP,
            Self::Bmp => ImageFormat::Bmp,
            Self::Gif => ImageFormat::Gif,
        }
    }
}

/// Clean, decoded, and re-encoded PNG image ready for safe clipboard insertion.
#[derive(Debug, Clone)]
pub struct SanitizedImage {
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
    pub rgba8_pixels: Vec<u8>,
}

/// Inspect raw leading magic bytes to identify genuine image data.
pub fn detect_image_magic(bytes: &[u8]) -> Option<DetectedImageFormat> {
    if bytes.len() >= 8 && bytes[0..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(DetectedImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF] {
        return Some(DetectedImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(DetectedImageFormat::Webp);
    }
    if bytes.len() >= 2 && &bytes[0..2] == b"BM" {
        return Some(DetectedImageFormat::Bmp);
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some(DetectedImageFormat::Gif);
    }
    None
}

/// Validate size, verify magic bytes, check dimensions, decode, and re-encode cleanly as PNG.
///
/// Re-encoding strips EXIF/ICC/malformed chunks so downstream OS clipboard parsers only
/// ever see fresh, clean pixels.
pub fn sanitize_clipboard_image(raw_bytes: &[u8], max_bytes: usize) -> SynkResult<SanitizedImage> {
    if raw_bytes.is_empty() {
        return Err(SynkError::Sanitize("image payload is empty".to_string()));
    }
    if raw_bytes.len() > max_bytes {
        return Err(SynkError::Sanitize(format!(
            "image payload {} bytes exceeds cap of {max_bytes} bytes",
            raw_bytes.len()
        )));
    }

    let detected = detect_image_magic(raw_bytes).ok_or_else(|| {
        SynkError::Sanitize("image magic bytes do not match PNG/JPEG/WebP/BMP/GIF".to_string())
    })?;

    let mut reader = image::ImageReader::with_format(
        Cursor::new(raw_bytes),
        detected.to_image_crate_format(),
    );

    let (width, height) = reader
        .into_dimensions()
        .map_err(|err| SynkError::Sanitize(format!("failed to read image header: {err}")))?;

    if width == 0 || height == 0 || width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(SynkError::Sanitize(format!(
            "image dimensions {width}x{height} out of safe bounds (1..={MAX_IMAGE_DIMENSION})"
        )));
    }

    reader = image::ImageReader::with_format(
        Cursor::new(raw_bytes),
        detected.to_image_crate_format(),
    );
    let decoded = reader
        .decode()
        .map_err(|err| SynkError::Sanitize(format!("failed to decode image: {err}")))?;

    let rgba = decoded.to_rgba8();
    let rgba8_pixels = rgba.as_raw().clone();

    let mut png_bytes = Vec::new();
    let mut cursor = Cursor::new(&mut png_bytes);
    decoded
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|err| SynkError::Sanitize(format!("failed to re-encode clean PNG: {err}")))?;

    Ok(SanitizedImage {
        width,
        height,
        png_bytes,
        rgba8_pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn rejects_spoofed_non_image_payload() {
        let fake = b"MZ\x90\x00not_actually_a_png_executable";
        assert!(detect_image_magic(fake).is_none());
        assert!(sanitize_clipboard_image(fake, 1024 * 1024).is_err());
    }

    #[test]
    fn accepts_and_reencodes_valid_png() {
        let mut img = RgbaImage::new(2, 2);
        img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        let mut raw = Vec::new();
        img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png)
            .expect("encode test png");

        let clean = sanitize_clipboard_image(&raw, 1024 * 1024).expect("sanitize png");
        assert_eq!(clean.width, 2);
        assert_eq!(clean.height, 2);
        assert_eq!(detect_image_magic(&clean.png_bytes), Some(DetectedImageFormat::Png));
        assert_eq!(clean.rgba8_pixels.len(), 2 * 2 * 4);
    }
}
