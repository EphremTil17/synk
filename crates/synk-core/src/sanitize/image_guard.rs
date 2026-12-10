#[cfg(feature = "image-sanitize")]
use std::io::Cursor;

#[cfg(feature = "image-sanitize")]
use image::{
    codecs::png::{CompressionType, FilterType, PngEncoder},
    metadata::Orientation,
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
};

#[cfg(feature = "image-sanitize")]
use crate::error::{SynkError, SynkResult};

/// Hard cap on any raw image payload (32 MiB).
///
/// Callers pass their own, smaller or equal, configured cap. The re-encoded PNG is not capped: it
/// only goes to the local clipboard, and the pixel cap already bounds the work and the memory.
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// Maximum pixel edge allowed to defend against decompression bombs (10,000 px).
pub const MAX_IMAGE_DIMENSION: u32 = 10_000;

/// Maximum total pixel count (64 MP): bounds the decoded buffer (256 MiB at 8-bit RGBA).
pub const MAX_PIXELS: u64 = 64_000_000;

/// Largest decoded pixel buffer the sanitizer will allocate.
#[cfg(feature = "image-sanitize")]
const MAX_DECODED_BYTES: u64 = MAX_PIXELS * 4;

/// Supported image formats verified strictly by magic bytes (never by filename extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedImageFormat {
    Png,
    Jpeg,
    Webp,
    Bmp,
    Gif,
}

#[cfg(feature = "image-sanitize")]
impl DetectedImageFormat {
    const fn to_image_crate_format(self) -> ImageFormat {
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
#[cfg(feature = "image-sanitize")]
#[derive(Debug, Clone)]
pub struct SanitizedImage {
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
    /// 8-bit RGBA pixels (`width * height * 4` bytes); only filled by
    /// [`sanitize_clipboard_image_rgba`].
    pub rgba8_pixels: Option<Vec<u8>>,
}

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Inspect raw leading magic bytes to identify genuine image data.
pub fn detect_image_magic(bytes: &[u8]) -> Option<DetectedImageFormat> {
    if bytes.len() >= 8 && bytes[0..8] == PNG_SIGNATURE {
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

/// Read `(width, height)` from the IHDR chunk of a PNG without decoding it.
///
/// Returns `None` for anything that is not a PNG signature followed by a well-formed IHDR header
/// with non-zero dimensions.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24
        || bytes[0..8] != PNG_SIGNATURE
        || bytes[8..12] != 13u32.to_be_bytes()
        || &bytes[12..16] != b"IHDR"
    {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width != 0 && height != 0).then_some((width, height))
}

/// Validate size, verify magic bytes, check dimensions, decode, and re-encode cleanly as PNG.
///
/// Re-encoding strips EXIF/ICC/malformed chunks so downstream OS clipboard parsers only
/// ever see fresh, clean pixels. EXIF orientation is applied to the pixels first. Dimensions are
/// checked from the header, before any pixel buffer is allocated.
#[cfg(feature = "image-sanitize")]
pub fn sanitize_clipboard_image(raw_bytes: &[u8], max_bytes: usize) -> SynkResult<SanitizedImage> {
    sanitize(raw_bytes, max_bytes, false)
}

/// Same as [`sanitize_clipboard_image`], and also returns the 8-bit RGBA pixels (for `CF_DIB`).
#[cfg(feature = "image-sanitize")]
pub fn sanitize_clipboard_image_rgba(
    raw_bytes: &[u8],
    max_bytes: usize,
) -> SynkResult<SanitizedImage> {
    sanitize(raw_bytes, max_bytes, true)
}

#[cfg(feature = "image-sanitize")]
fn sanitize(raw_bytes: &[u8], max_bytes: usize, want_rgba: bool) -> SynkResult<SanitizedImage> {
    let image = decode_checked(raw_bytes, max_bytes)?;
    let (width, height) = (image.width(), image.height());

    let mut png_bytes = Vec::new();
    image
        .write_with_encoder(PngEncoder::new_with_quality(
            &mut png_bytes,
            CompressionType::Fast,
            FilterType::Adaptive,
        ))
        .map_err(|err| SynkError::Sanitize(format!("failed to re-encode clean PNG: {err}")))?;

    let rgba8_pixels = want_rgba.then(|| image.into_rgba8().into_raw());
    Ok(SanitizedImage {
        width,
        height,
        png_bytes,
        rgba8_pixels,
    })
}

/// Memory the JPEG decoder may use beyond the output buffer: the image crate does not apply
/// `max_alloc` to it, and a progressive JPEG keeps 2 bytes per pixel per component. This is the peak
/// the Windows path already reaches with the RGBA buffer plus the clipboard DIB.
#[cfg(feature = "image-sanitize")]
const MAX_JPEG_WORKING_BYTES: u64 = 2 * MAX_DECODED_BYTES;

/// What a JPEG's marker segments say about the decoder's working memory.
#[cfg(feature = "image-sanitize")]
#[derive(Debug, PartialEq, Eq)]
enum JpegFrame {
    /// A sequential frame (SOF0 or SOF1), width and height: the decoder keeps no coefficient planes.
    Baseline(u16, u16),
    /// A progressive frame header: width, height, components.
    Progressive(u16, u16, u8),
    /// No frame header the scanner can positively call sequential: assume the worst.
    Unknown,
}

/// Reject a JPEG whose coefficient planes plus output would exceed `MAX_JPEG_WORKING_BYTES`.
/// Fails closed: only a frame header that is positively sequential, and that describes the same
/// image as the decoder's own header (`dimensions`), is exempt; anything else is budgeted at four
/// components with the decoder's dimensions.
#[cfg(feature = "image-sanitize")]
fn check_jpeg_working_memory(frame: &JpegFrame, dimensions: (u32, u32)) -> SynkResult<()> {
    let (width, height, components) = match *frame {
        JpegFrame::Baseline(w, h) if (u32::from(w), u32::from(h)) == dimensions => return Ok(()),
        JpegFrame::Progressive(w, h, n) if (u32::from(w), u32::from(h)) == dimensions => {
            (dimensions.0, dimensions.1, u64::from(n))
        }
        _ => (dimensions.0, dimensions.1, 4),
    };
    let needed = u64::from(width) * u64::from(height) * (3 + 2 * components);
    if needed > MAX_JPEG_WORKING_BYTES {
        return Err(SynkError::Sanitize(format!(
            "JPEG {width}x{height} would need {needed} bytes to decode, \
             over the {MAX_JPEG_WORKING_BYTES} byte cap"
        )));
    }
    Ok(())
}

/// The first frame header, found the way the decoder walks the file: bytes between segments are
/// skipped, `FF FF` fill and `FF 00` are not markers, and every other marker, `FF 01` and the
/// `FF D0`..`FF D8` family included, carries a length that is skipped. Stops at the first scan. The
/// caller still compares what it returns with the decoder's own dimensions.
#[cfg(feature = "image-sanitize")]
fn jpeg_frame(jpeg: &[u8]) -> JpegFrame {
    let mut pos = 2;
    while let Some(ff) = jpeg
        .get(pos..)
        .and_then(|rest| rest.iter().position(|&b| b == 0xFF))
    {
        pos += ff + 1;
        let Some(&marker) = jpeg.get(pos) else { break };
        pos += 1;
        match marker {
            0xFF => pos -= 1,
            0x00 => {}
            0xD9 | 0xDA => break,
            // Frame headers: length, precision, height, width, component count.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let Some(sof) = jpeg.get(pos + 2..pos + 8) else {
                    break;
                };
                return match marker {
                    0xC0 | 0xC1 => JpegFrame::Baseline(
                        u16::from_be_bytes([sof[3], sof[4]]),
                        u16::from_be_bytes([sof[1], sof[2]]),
                    ),
                    0xC2 | 0xC6 | 0xCA | 0xCE => JpegFrame::Progressive(
                        u16::from_be_bytes([sof[3], sof[4]]),
                        u16::from_be_bytes([sof[1], sof[2]]),
                        sof[5],
                    ),
                    _ => JpegFrame::Unknown,
                };
            }
            _ => match jpeg.get(pos..pos + 2) {
                Some(len) if u16::from_be_bytes([len[0], len[1]]) >= 2 => {
                    pos += usize::from(u16::from_be_bytes([len[0], len[1]]));
                }
                _ => break,
            },
        }
    }
    JpegFrame::Unknown
}

#[cfg(feature = "image-sanitize")]
fn decode_checked(raw_bytes: &[u8], max_bytes: usize) -> SynkResult<DynamicImage> {
    if raw_bytes.is_empty() {
        return Err(SynkError::Sanitize("image payload is empty".to_string()));
    }
    let cap = max_bytes.min(MAX_CLIPBOARD_IMAGE_BYTES);
    if raw_bytes.len() > cap {
        return Err(SynkError::Sanitize(format!(
            "image payload {} bytes exceeds cap of {cap} bytes",
            raw_bytes.len()
        )));
    }

    let detected = detect_image_magic(raw_bytes).ok_or_else(|| {
        SynkError::Sanitize("image magic bytes do not match PNG/JPEG/WebP/BMP/GIF".to_string())
    })?;

    let jpeg = (detected == DetectedImageFormat::Jpeg).then(|| jpeg_frame(raw_bytes));
    if let Some(frame @ JpegFrame::Progressive(w, h, _)) = &jpeg {
        check_jpeg_working_memory(frame, (u32::from(*w), u32::from(*h)))?;
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    let mut reader =
        ImageReader::with_format(Cursor::new(raw_bytes), detected.to_image_crate_format());
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|err| SynkError::Sanitize(format!("failed to read image header: {err}")))?;

    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(SynkError::Sanitize(format!(
            "image dimensions {width}x{height} out of safe bounds \
             (edges 1..={MAX_IMAGE_DIMENSION}, at most {MAX_PIXELS} pixels)"
        )));
    }
    if let Some(frame) = &jpeg {
        check_jpeg_working_memory(frame, (width, height))?;
    }
    if decoder.total_bytes() > MAX_DECODED_BYTES {
        return Err(SynkError::Sanitize(format!(
            "decoded image would need {} bytes, over the {MAX_DECODED_BYTES} byte cap",
            decoder.total_bytes()
        )));
    }

    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|err| SynkError::Sanitize(format!("failed to decode image: {err}")))?;
    image.apply_orientation(orientation);
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Signature + IHDR with the given dimensions and a dummy CRC (`png_dimensions` ignores it).
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0; 4]);
        png
    }

    #[test]
    fn png_dimensions_reads_ihdr() {
        assert_eq!(png_dimensions(&png_header(4000, 3000)), Some((4000, 3000)));
        assert_eq!(png_dimensions(&png_header(0, 5)), None);
        assert_eq!(png_dimensions(&png_header(5, 0)), None);
    }

    #[test]
    fn png_dimensions_never_panics_on_truncated_or_garbage_input() {
        let png = png_header(640, 480);
        for len in 0..=png.len() {
            let got = png_dimensions(&png[..len]);
            assert_eq!(got.is_some(), len >= 24, "prefix of {len} bytes");
        }
        let mut wrong_chunk = png.clone();
        wrong_chunk[12..16].copy_from_slice(b"IDAT");
        assert_eq!(png_dimensions(&wrong_chunk), None);
        let mut wrong_len = png;
        wrong_len[8..12].copy_from_slice(&14u32.to_be_bytes());
        assert_eq!(png_dimensions(&wrong_len), None);
        assert_eq!(png_dimensions(&[0xDE; 64]), None);
        assert_eq!(png_dimensions(b""), None);
    }

    #[test]
    fn detects_magic_without_the_image_crate() {
        assert_eq!(
            detect_image_magic(&png_header(1, 1)),
            Some(DetectedImageFormat::Png)
        );
        assert_eq!(detect_image_magic(b"MZ\x90\x00"), None);
    }

    #[cfg(feature = "image-sanitize")]
    mod codec {
        use super::*;
        use image::codecs::jpeg::JpegEncoder;
        use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};

        fn encode_png(img: &RgbaImage) -> Vec<u8> {
            let mut raw = Vec::new();
            img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png)
                .expect("encode test png");
            raw
        }

        /// TIFF block holding only EXIF Orientation (tag 0x0112) = `orientation`.
        fn exif_orientation(orientation: u16) -> Vec<u8> {
            let mut tiff = b"II*\0".to_vec();
            tiff.extend_from_slice(&8u32.to_le_bytes());
            tiff.extend_from_slice(&1u16.to_le_bytes());
            tiff.extend_from_slice(&0x0112u16.to_le_bytes());
            tiff.extend_from_slice(&3u16.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&orientation.to_le_bytes());
            tiff.extend_from_slice(&[0, 0]);
            tiff.extend_from_slice(&0u32.to_le_bytes());
            tiff
        }

        fn jpeg_with_orientation(width: u32, height: u32, orientation: u16) -> Vec<u8> {
            let rgb = vec![128u8; (width * height * 3) as usize];
            let mut out = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut out, 80);
            enc.set_exif_metadata(exif_orientation(orientation))
                .unwrap();
            enc.write_image(&rgb, width, height, ExtendedColorType::Rgb8)
                .unwrap();
            out
        }

        #[test]
        fn rejects_spoofed_non_image_payload() {
            let fake = b"MZ\x90\x00not_actually_a_png_executable";
            assert!(sanitize_clipboard_image(fake, 1024 * 1024).is_err());
        }

        #[test]
        fn accepts_and_reencodes_valid_png() {
            let mut img = RgbaImage::new(2, 2);
            img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
            let raw = encode_png(&img);

            let clean = sanitize_clipboard_image(&raw, 1024 * 1024).expect("sanitize png");
            assert_eq!((clean.width, clean.height), (2, 2));
            assert_eq!(
                detect_image_magic(&clean.png_bytes),
                Some(DetectedImageFormat::Png)
            );
            assert!(clean.rgba8_pixels.is_none());

            let with_rgba =
                sanitize_clipboard_image_rgba(&raw, 1024 * 1024).expect("sanitize rgba");
            let pixels = with_rgba.rgba8_pixels.expect("rgba requested");
            assert_eq!(pixels.len(), 2 * 2 * 4);
            assert_eq!(&pixels[0..4], &[255, 0, 0, 255]);
        }

        #[test]
        fn exif_orientation_is_applied_before_reencoding() {
            let raw = jpeg_with_orientation(4, 2, 6);
            let clean = sanitize_clipboard_image_rgba(&raw, 1024 * 1024).expect("sanitize jpeg");
            assert_eq!((clean.width, clean.height), (2, 4));
            assert_eq!(clean.rgba8_pixels.unwrap().len(), 2 * 4 * 4);
            let reread = image::load_from_memory(&clean.png_bytes).unwrap();
            assert_eq!((reread.width(), reread.height()), (2, 4));

            let upright = sanitize_clipboard_image(&jpeg_with_orientation(4, 2, 1), 1024 * 1024)
                .expect("sanitize upright jpeg");
            assert_eq!((upright.width, upright.height), (4, 2));
        }

        /// SOI, one APP0 segment, then a frame header of the given type, and nothing else.
        fn jpeg_frame_header(sof: u8, width: u16, height: u16, components: u8) -> Vec<u8> {
            let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, sof];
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
        fn jpeg_frames_are_classified_the_way_the_decoder_walks_the_file() {
            let progressive = jpeg_frame_header(0xC2, 8000, 6000, 3);
            assert_eq!(
                jpeg_frame(&progressive),
                JpegFrame::Progressive(8000, 6000, 3)
            );
            assert_eq!(
                jpeg_frame(&jpeg_frame_header(0xC0, 8000, 6000, 3)),
                JpegFrame::Baseline(8000, 6000)
            );
            assert_eq!(
                jpeg_frame(&jpeg_frame_header(0xC1, 8, 8, 1)),
                JpegFrame::Baseline(8, 8)
            );
            // Differential progressive and lossless frames are not sequential.
            assert_eq!(
                jpeg_frame(&jpeg_frame_header(0xC6, 8000, 6000, 3)),
                JpegFrame::Progressive(8000, 6000, 3)
            );
            assert_eq!(
                jpeg_frame(&jpeg_frame_header(0xC3, 8, 8, 1)),
                JpegFrame::Unknown
            );
            for len in 0..progressive.len() {
                let _ = jpeg_frame(&progressive[..len]);
            }
        }

        /// Junk, fill and stuffed bytes between segments, which the decoder skips.
        #[test]
        fn padding_between_segments_does_not_hide_a_progressive_frame() {
            let plain = jpeg_frame_header(0xC2, 8000, 8000, 3);
            for padding in [
                &[0x00u8][..],
                &[0xFF],
                &[0xFF, 0x00],
                &[0x01, 0x02, 0xFF, 0xFF],
            ] {
                // Right after the APP0 segment (SOI is 2 bytes, APP0 is 6), before the frame header.
                let mut jpeg = plain[..8].to_vec();
                jpeg.extend_from_slice(padding);
                jpeg.extend_from_slice(&plain[8..]);
                assert_eq!(
                    jpeg_frame(&jpeg),
                    JpegFrame::Progressive(8000, 8000, 3),
                    "{padding:?}"
                );
                let err = sanitize_clipboard_image(&jpeg, 1024).unwrap_err();
                assert!(err.to_string().contains("would need"), "{padding:?}: {err}");
            }
        }

        #[test]
        fn a_jpeg_without_a_sequential_frame_header_is_budgeted_at_four_components() {
            // 49 MP at 11 bytes per pixel is over the budget; 40 MP is not.
            assert!(check_jpeg_working_memory(&JpegFrame::Unknown, (7000, 7000)).is_err());
            assert!(check_jpeg_working_memory(&JpegFrame::Unknown, (6000, 6000)).is_ok());
            assert!(check_jpeg_working_memory(
                &JpegFrame::Baseline(10_000, 6_400),
                (10_000, 6_400)
            )
            .is_ok());
            // A frame header that disagrees with the decoder's own describes some other image.
            assert!(check_jpeg_working_memory(&JpegFrame::Baseline(8, 8), (8000, 8000)).is_err());
            assert!(
                check_jpeg_working_memory(&JpegFrame::Progressive(8, 8, 1), (8000, 8000)).is_err()
            );
        }

        #[test]
        fn a_progressive_jpeg_that_needs_too_much_memory_is_rejected_from_its_header() {
            // 64 MP at 9 bytes per pixel is 576 MB; four components at 11 bytes is 539 MB at 49 MP.
            for (width, height, components) in [(8000, 8000, 3), (7000, 7000, 4)] {
                let jpeg = jpeg_frame_header(0xC2, width, height, components);
                let err = sanitize_clipboard_image(&jpeg, 1024).unwrap_err();
                assert!(err.to_string().contains("would need"), "{err}");
            }
            // Under the budget the header check passes and the truncated stream fails later.
            let ok = jpeg_frame_header(0xC2, 7000, 7000, 3);
            let err = sanitize_clipboard_image(&ok, 1024).unwrap_err();
            assert!(!err.to_string().contains("would need"), "{err}");
        }

        #[test]
        fn byte_cap_is_enforced_exactly() {
            let raw = encode_png(&RgbaImage::new(16, 16));
            assert!(sanitize_clipboard_image(&raw, raw.len() - 1).is_err());
            assert!(sanitize_clipboard_image(&raw, raw.len()).is_ok());
            assert!(sanitize_clipboard_image(&raw, usize::MAX).is_ok());
        }

        #[test]
        fn caller_cap_is_clamped_to_the_hard_cap() {
            let mut oversized = PNG_SIGNATURE.to_vec();
            oversized.resize(MAX_CLIPBOARD_IMAGE_BYTES + 1, 0);
            let err = sanitize_clipboard_image(&oversized, usize::MAX).unwrap_err();
            assert!(err.to_string().contains("exceeds cap"), "{err}");
        }
    }
}
