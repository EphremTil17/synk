//! Security sanitization branch for clipboard payloads and incoming files.

pub mod image_guard;
pub mod path_guard;
pub mod text_guard;

pub use image_guard::{
    detect_image_magic, png_dimensions, DetectedImageFormat, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_IMAGE_DIMENSION, MAX_PIXELS,
};
#[cfg(feature = "image-sanitize")]
pub use image_guard::{sanitize_clipboard_image, sanitize_clipboard_image_rgba, SanitizedImage};
pub use path_guard::{sanitize_name, sanitize_relpath};
pub use text_guard::{sanitize_clipboard_text, MAX_CLIPBOARD_TEXT_BYTES};
