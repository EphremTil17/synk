use crate::error::{SynkError, SynkResult};

/// Maximum plain text clipboard payload (2 MiB).
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// Validate clipboard text for size and null-byte safety.
pub fn sanitize_clipboard_text(text: &str) -> SynkResult<String> {
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(SynkError::Sanitize(format!(
            "clipboard text {} bytes exceeds limit of {MAX_CLIPBOARD_TEXT_BYTES}",
            text.len()
        )));
    }
    if text.contains('\0') {
        return Err(SynkError::Sanitize(
            "clipboard text contains embedded null bytes".to_string(),
        ));
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_null_bytes_in_clipboard_text() {
        assert!(sanitize_clipboard_text("hello\0world").is_err());
        assert_eq!(sanitize_clipboard_text("482910").unwrap(), "482910");
    }
}
