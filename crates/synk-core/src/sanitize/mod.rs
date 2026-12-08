//! Security sanitization branch for clipboard payloads and incoming files.

pub mod image_guard;
pub mod path_guard;
pub mod text_guard;

pub use image_guard::{detect_image_magic, sanitize_clipboard_image, DetectedImageFormat, SanitizedImage};
pub use path_guard::sanitize_filename;
pub use text_guard::sanitize_clipboard_text;
