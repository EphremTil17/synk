//! `CF_DIB` <-> PNG conversion. Pure byte work, no Win32 calls, so it is unit-testable.

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder};
use synk_core::error::{SynkError, SynkResult};
use synk_core::sanitize::image_guard::MAX_IMAGE_DIMENSION;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
/// `sizeof(BITMAPINFOHEADER)`; also the minimum DIB header this module accepts.
const INFO_HEADER_LEN: usize = 40;
/// Size of the three colour masks that follow a 40-byte header when `biCompression == BI_BITFIELDS`.
const MASKS_LEN: usize = 12;
/// First header size (`BITMAPV3INFOHEADER`) whose masks live inside the header.
const MASKS_IN_HEADER_LEN: usize = 52;
/// The only 32 bpp channel layout accepted for `BI_BITFIELDS`: plain BGRA/BGRX.
const BGRA_MASKS: [u32; 3] = [0x00FF_0000, 0x0000_FF00, 0x0000_00FF];

fn reject(why: impl Into<String>) -> SynkError {
    SynkError::Sanitize(format!("unsupported clipboard DIB: {}", why.into()))
}

const fn le_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

const fn le_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

#[expect(
    clippy::cast_possible_wrap,
    reason = "a DIB stores signed fields as two's-complement bits"
)]
const fn le_i32(b: &[u8], at: usize) -> i32 {
    le_u32(b, at) as i32
}

/// Where the pixels of a validated DIB live.
struct Layout {
    width: usize,
    height: usize,
    top_down: bool,
    bytes_per_px: usize,
    pixel_offset: usize,
    stride: usize,
}

fn parse(dib: &[u8]) -> SynkResult<Layout> {
    if dib.len() < INFO_HEADER_LEN {
        return Err(reject("shorter than a BITMAPINFOHEADER"));
    }
    let header_size = le_u32(dib, 0) as usize;
    if !(INFO_HEADER_LEN..=dib.len()).contains(&header_size) {
        return Err(reject(format!("header size {header_size}")));
    }

    let width = le_i32(dib, 4);
    let height_signed = le_i32(dib, 8);
    let bit_count = le_u16(dib, 14);
    let compression = le_u32(dib, 16);
    let colors_used = le_u32(dib, 32) as usize;

    let width = u32::try_from(width)
        .ok()
        .filter(|w| (1..=MAX_IMAGE_DIMENSION).contains(w))
        .ok_or_else(|| reject(format!("width {width}")))?;
    let abs_height = height_signed.unsigned_abs();
    if !(1..=MAX_IMAGE_DIMENSION).contains(&abs_height) {
        return Err(reject(format!("height {height_signed}")));
    }
    let bytes_per_px = match bit_count {
        24 => 3,
        32 => 4,
        other => return Err(reject(format!("{other} bits per pixel"))),
    };

    let mut pixel_offset = header_size;
    match compression {
        BI_RGB => {}
        BI_BITFIELDS if bit_count == 32 => {
            let masks_at = INFO_HEADER_LEN;
            if header_size == INFO_HEADER_LEN {
                pixel_offset += MASKS_LEN;
            } else if header_size < MASKS_IN_HEADER_LEN {
                return Err(reject(format!(
                    "BI_BITFIELDS with header size {header_size}"
                )));
            }
            if dib.len() < masks_at + MASKS_LEN {
                return Err(reject("BI_BITFIELDS masks are truncated"));
            }
            let masks = [
                le_u32(dib, masks_at),
                le_u32(dib, masks_at + 4),
                le_u32(dib, masks_at + 8),
            ];
            if masks != BGRA_MASKS {
                return Err(reject(format!("channel masks {masks:08x?}")));
            }
        }
        other => return Err(reject(format!("compression {other}"))),
    }
    pixel_offset = colors_used
        .checked_mul(4)
        .and_then(|palette| pixel_offset.checked_add(palette))
        .ok_or_else(|| reject("colour table size overflow"))?;

    let (width, height) = (width as usize, abs_height as usize);
    let stride = (width * bytes_per_px).div_ceil(4) * 4;
    let required = stride
        .checked_mul(height)
        .and_then(|pixels| pixel_offset.checked_add(pixels))
        .ok_or_else(|| reject("pixel data size overflow"))?;
    if dib.len() < required {
        return Err(reject(format!(
            "{} bytes, needs {required} for {width}x{height}",
            dib.len()
        )));
    }

    Ok(Layout {
        width,
        height,
        top_down: height_signed < 0,
        bytes_per_px,
        pixel_offset,
        stride,
    })
}

/// Convert an uncompressed 24/32 bpp DIB (`BI_RGB`, or `BI_BITFIELDS` with BGRA masks) into PNG bytes.
///
/// Fails when the DIB is malformed or unsupported, or the PNG would exceed `max_png_bytes`.
/// 32 bpp images whose alpha channel is entirely zero are treated as opaque.
#[expect(
    clippy::cast_possible_truncation,
    reason = "`parse` limited both edges to MAX_IMAGE_DIMENSION, which fits u32"
)]
pub(super) fn dib_to_png(dib: &[u8], max_png_bytes: usize) -> SynkResult<Vec<u8>> {
    let layout = parse(dib)?;
    let row_bytes = layout.width * 4;
    let mut rgba = vec![0u8; row_bytes * layout.height];
    let mut has_alpha = false;

    for (y, out_row) in rgba.chunks_exact_mut(row_bytes).enumerate() {
        let src_y = if layout.top_down {
            y
        } else {
            layout.height - 1 - y
        };
        let start = layout.pixel_offset + src_y * layout.stride;
        let src = &dib[start..start + layout.width * layout.bytes_per_px];
        if layout.bytes_per_px == 4 {
            for (out, px) in out_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                *out = [px[2], px[1], px[0], px[3]];
                has_alpha |= px[3] != 0;
            }
        } else {
            for (out, px) in out_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<3>().0)
            {
                *out = [px[2], px[1], px[0], 255];
            }
        }
    }
    if layout.bytes_per_px == 4 && !has_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Sub)
        .write_image(
            &rgba,
            layout.width as u32,
            layout.height as u32,
            ExtendedColorType::Rgba8,
        )
        .map_err(|err| SynkError::Sanitize(format!("PNG encode failed: {err}")))?;
    if png.len() > max_png_bytes {
        return Err(SynkError::Sanitize(format!(
            "clipboard image PNG is {} bytes, over the {max_png_bytes} byte cap",
            png.len()
        )));
    }
    Ok(png)
}

/// Total size of the bottom-up 32 bpp `BI_RGB` DIB written by [`write_dib`].
pub(super) const fn dib_len(width: u32, height: u32) -> usize {
    INFO_HEADER_LEN + width as usize * height as usize * 4
}

/// Fill `dst` (exactly [`dib_len`] bytes) with a bottom-up 32 bpp BGRA DIB built from RGBA8 pixels.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "callers pass sanitised images, whose edges are at most MAX_IMAGE_DIMENSION, and the DIB is at most about 400 MB"
)]
pub(super) fn write_dib(dst: &mut [u8], width: u32, height: u32, rgba: &[u8]) {
    let row_bytes = width as usize * 4;
    let (header, body) = dst.split_at_mut(INFO_HEADER_LEN);
    header.fill(0);
    header[0..4].copy_from_slice(&(INFO_HEADER_LEN as u32).to_le_bytes());
    header[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    header[8..12].copy_from_slice(&(height as i32).to_le_bytes());
    header[12..14].copy_from_slice(&1u16.to_le_bytes());
    header[14..16].copy_from_slice(&32u16.to_le_bytes());
    header[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
    header[20..24].copy_from_slice(&(body.len() as u32).to_le_bytes());

    for (out_row, src_row) in body
        .chunks_exact_mut(row_bytes)
        .zip(rgba.chunks_exact(row_bytes).rev())
    {
        for (out, px) in out_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src_row.as_chunks::<4>().0)
        {
            *out = [px[2], px[1], px[0], px[3]];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(
        size: u32,
        width: i32,
        height: i32,
        bits: u16,
        compression: u32,
        colors_used: u32,
    ) -> Vec<u8> {
        let mut h = vec![0u8; INFO_HEADER_LEN];
        h[0..4].copy_from_slice(&size.to_le_bytes());
        h[4..8].copy_from_slice(&width.to_le_bytes());
        h[8..12].copy_from_slice(&height.to_le_bytes());
        h[12..14].copy_from_slice(&1u16.to_le_bytes());
        h[14..16].copy_from_slice(&bits.to_le_bytes());
        h[16..20].copy_from_slice(&compression.to_le_bytes());
        h[32..36].copy_from_slice(&colors_used.to_le_bytes());
        h
    }

    fn decode(png: &[u8]) -> image::RgbaImage {
        image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .expect("valid PNG")
            .to_rgba8()
    }

    #[test]
    fn write_dib_then_dib_to_png_round_trips_pixels() {
        let rgba: Vec<u8> = vec![
            1, 2, 3, 255, 4, 5, 6, 255, //
            7, 8, 9, 200, 10, 11, 12, 100,
        ];
        let mut dib = vec![0xAA; dib_len(2, 2)];
        write_dib(&mut dib, 2, 2, &rgba);
        let png = dib_to_png(&dib, 1 << 20).expect("convert");
        assert_eq!(decode(&png).into_raw(), rgba);
    }

    #[test]
    fn rejects_malformed_headers_without_panicking() {
        let ok_pixels = vec![0u8; 64];
        let with = |mut h: Vec<u8>| {
            h.extend_from_slice(&ok_pixels);
            h
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", vec![]),
            ("one byte", vec![40]),
            ("39 bytes", vec![40; 39]),
            (
                "header only, 2x2 pixels missing",
                header(40, 2, 2, 32, BI_RGB, 0),
            ),
            ("core header size", with(header(12, 2, 2, 32, BI_RGB, 0))),
            (
                "header size past the buffer",
                with(header(9000, 2, 2, 32, BI_RGB, 0)),
            ),
            ("zero width", with(header(40, 0, 2, 32, BI_RGB, 0))),
            ("negative width", with(header(40, -2, 2, 32, BI_RGB, 0))),
            ("zero height", with(header(40, 2, 0, 32, BI_RGB, 0))),
            (
                "i32::MIN height",
                with(header(40, 2, i32::MIN, 32, BI_RGB, 0)),
            ),
            (
                "width over the edge limit",
                with(header(40, 10_001, 1, 32, BI_RGB, 0)),
            ),
            (
                "height over the edge limit",
                with(header(40, 1, -10_001, 32, BI_RGB, 0)),
            ),
            ("8 bpp palette image", with(header(40, 2, 2, 8, BI_RGB, 0))),
            ("16 bpp", with(header(40, 2, 2, 16, BI_RGB, 0))),
            ("RLE8", with(header(40, 2, 2, 32, 1, 0))),
            (
                "BI_BITFIELDS 16 bpp",
                with(header(40, 2, 2, 16, BI_BITFIELDS, 0)),
            ),
            (
                "BI_BITFIELDS masks truncated",
                header(40, 1, 1, 32, BI_BITFIELDS, 0),
            ),
            (
                "BI_BITFIELDS all-zero masks",
                with(header(40, 2, 2, 32, BI_BITFIELDS, 0)),
            ),
            (
                "BI_BITFIELDS header size 44",
                with(header(44, 2, 2, 32, BI_BITFIELDS, 0)),
            ),
            (
                "colour table larger than the buffer",
                with(header(40, 2, 2, 32, BI_RGB, u32::MAX)),
            ),
            (
                "huge dims, tiny buffer",
                with(header(40, 10_000, 10_000, 32, BI_RGB, 0)),
            ),
        ];
        for (name, dib) in cases {
            assert!(
                dib_to_png(&dib, 1 << 20).is_err(),
                "{name} must be rejected"
            );
        }
    }

    #[test]
    fn accepts_bitfields_with_masks_after_a_40_byte_header() {
        let mut dib = header(40, 1, 1, 32, BI_BITFIELDS, 0);
        for mask in BGRA_MASKS {
            dib.extend_from_slice(&mask.to_le_bytes());
        }
        dib.extend_from_slice(&[30, 20, 10, 255]); // B G R A
        let png = dib_to_png(&dib, 1 << 20).expect("convert");
        assert_eq!(decode(&png).into_raw(), vec![10, 20, 30, 255]);
    }

    #[test]
    fn accepts_bitfields_with_masks_inside_a_larger_header() {
        let mut dib = header(108, 1, 1, 32, BI_BITFIELDS, 0);
        for mask in BGRA_MASKS {
            dib.extend_from_slice(&mask.to_le_bytes());
        }
        dib.resize(108, 0);
        dib.extend_from_slice(&[30, 20, 10, 255]);
        let png = dib_to_png(&dib, 1 << 20).expect("convert");
        assert_eq!(decode(&png).into_raw(), vec![10, 20, 30, 255]);
    }

    #[test]
    fn skips_the_colour_table_before_the_pixels() {
        let mut dib = header(40, 1, 1, 32, BI_RGB, 2);
        dib.extend_from_slice(&[9; 8]);
        dib.extend_from_slice(&[30, 20, 10, 255]);
        let png = dib_to_png(&dib, 1 << 20).expect("convert");
        assert_eq!(decode(&png).into_raw(), vec![10, 20, 30, 255]);
    }

    #[test]
    fn reads_top_down_and_padded_24_bpp_rows() {
        // 1 px wide, 2 rows, top-down; each row is 3 pixel bytes + 1 padding byte.
        let mut dib = header(40, 1, -2, 24, BI_RGB, 0);
        dib.extend_from_slice(&[3, 2, 1, 0xEE]); // top row  B G R pad
        dib.extend_from_slice(&[6, 5, 4, 0xEE]); // bottom row
        let png = dib_to_png(&dib, 1 << 20).expect("convert");
        assert_eq!(decode(&png).into_raw(), vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn all_zero_alpha_means_opaque_but_partial_alpha_is_kept() {
        let mut opaque = header(40, 2, 1, 32, BI_RGB, 0);
        opaque.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]);
        let png = decode(&dib_to_png(&opaque, 1 << 20).expect("convert"));
        assert!(png.pixels().all(|p| p.0[3] == 255));

        let mut translucent = header(40, 2, 1, 32, BI_RGB, 0);
        translucent.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 128]);
        let png = decode(&dib_to_png(&translucent, 1 << 20).expect("convert"));
        let alphas: Vec<u8> = png.pixels().map(|p| p.0[3]).collect();
        assert_eq!(alphas, vec![0, 128]);
    }

    #[test]
    fn rejects_a_png_over_the_cap() {
        let mut dib = header(40, 4, 4, 32, BI_RGB, 0);
        dib.extend_from_slice(&[255u8; 64]);
        assert!(dib_to_png(&dib, 8).is_err());
    }
}
