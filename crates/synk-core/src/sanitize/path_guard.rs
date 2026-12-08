use crate::error::{SynkError, SynkResult};

const MAX_FILENAME_LEN: usize = 180;

/// Windows NTFS reserved device names (case-insensitive, with or without extension).
const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Convert an untrusted remote filename into a safe single-segment Windows/POSIX filename.
///
/// Defends against path traversal (`..`, `/`, `\`), NTFS alternate data streams (`:`),
/// control characters, trailing dots/spaces, and Windows reserved device names.
pub fn sanitize_filename(raw: &str) -> SynkResult<String> {
    if raw.contains('\0') {
        return Err(SynkError::Sanitize("filename contains null byte".to_string()));
    }

    // Reject path traversal or alternate data streams outright instead of silently mutating paths.
    if raw.contains('/') || raw.contains('\\') || raw.contains("..") || raw.contains(':') {
        return Err(SynkError::Sanitize(format!(
            "filename contains forbidden path characters: {raw}"
        )));
    }

    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
        .collect();

    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return Err(SynkError::Sanitize(
            "filename is empty after sanitization".to_string(),
        ));
    }

    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if WINDOWS_RESERVED.contains(&stem.as_str()) {
        return Err(SynkError::Sanitize(format!(
            "filename uses Windows reserved device name: {trimmed}"
        )));
    }

    if trimmed.len() > MAX_FILENAME_LEN {
        return Err(SynkError::Sanitize(format!(
            "filename exceeds max length of {MAX_FILENAME_LEN} bytes"
        )));
    }

    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_clean_filenames() {
        assert_eq!(sanitize_filename("vacation_2026.jpg").unwrap(), "vacation_2026.jpg");
        assert_eq!(sanitize_filename("report final.pdf").unwrap(), "report final.pdf");
    }

    #[test]
    fn blocks_traversal_ads_and_reserved_names() {
        assert!(sanitize_filename("../evil.exe").is_err());
        assert!(sanitize_filename("foo\\bar.txt").is_err());
        assert!(sanitize_filename("note.txt:hidden_stream").is_err());
        assert!(sanitize_filename("CON.txt").is_err());
        assert!(sanitize_filename("nul").is_err());
    }
}
