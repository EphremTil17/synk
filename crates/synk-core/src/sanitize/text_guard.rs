use crate::error::{SynkError, SynkResult};

/// Maximum plain text clipboard payload (2 MiB).
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// Validate clipboard text for size and null-byte safety, returning the same borrowed text.
pub fn sanitize_clipboard_text(text: &str) -> SynkResult<&str> {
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
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_null_bytes_in_clipboard_text() {
        assert!(sanitize_clipboard_text("hello\0world").is_err());
        assert_eq!(sanitize_clipboard_text("482910").unwrap(), "482910");
    }

    #[test]
    fn enforces_the_size_limit_without_copying() {
        let at_limit = "a".repeat(MAX_CLIPBOARD_TEXT_BYTES);
        let clean = sanitize_clipboard_text(&at_limit).unwrap();
        assert!(std::ptr::eq(clean.as_ptr(), at_limit.as_ptr()));
        assert!(sanitize_clipboard_text(&format!("{at_limit}a")).is_err());
    }
}
