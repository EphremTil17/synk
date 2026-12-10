use crate::error::{SynkError, SynkResult};

/// Maximum filename length in UTF-16 code units (NTFS allows 255; the rest is headroom for
/// callers that add a suffix such as `.part`).
const MAX_FILENAME_UNITS: usize = 200;

/// Longest extension (dot included, in UTF-16 units) preserved when a long name is shortened.
const MAX_EXTENSION_UNITS: usize = 32;

/// Windows reserved device names (case-insensitive, with or without extension).
const WINDOWS_RESERVED: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CONIN$",
    "CONOUT$",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

/// Bidi controls that can reorder the visible text of a name (extension spoofing).
const fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

const fn is_trailing_junk(ch: char) -> bool {
    ch == '.' || ch.is_whitespace()
}

/// Convert an untrusted remote filename into a safe single-segment Windows/POSIX filename.
///
/// Rejects path separators (`/`, `\`), NTFS alternate data streams (`:`), null bytes, empty names
/// and Windows reserved device names. Bidi override characters are dropped, other control
/// characters and `< > " | ? *` become `_`, surrounding whitespace and trailing dots are trimmed,
/// and names longer than 200 UTF-16 units are shortened keeping the extension.
pub fn sanitize_filename(raw: &str) -> SynkResult<String> {
    if raw.contains('\0') {
        return Err(SynkError::Sanitize(
            "filename contains null byte".to_string(),
        ));
    }
    if raw.contains(['/', '\\', ':']) {
        return Err(SynkError::Sanitize(format!(
            "filename contains forbidden path characters: {raw}"
        )));
    }

    let cleaned: String = raw
        .chars()
        .filter(|&ch| !is_bidi_control(ch))
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();

    let name = shorten(cleaned.trim_start().trim_end_matches(is_trailing_junk));
    if name.is_empty() {
        return Err(SynkError::Sanitize(
            "filename is empty after sanitization".to_string(),
        ));
    }

    let stem = name.split('.').next().unwrap_or("").trim_end();
    if WINDOWS_RESERVED
        .iter()
        .any(|r| stem.eq_ignore_ascii_case(r))
    {
        return Err(SynkError::Sanitize(format!(
            "filename uses Windows reserved device name: {name}"
        )));
    }

    Ok(name)
}

/// Cut `name` to `MAX_FILENAME_UNITS` UTF-16 units on a char boundary, keeping a short extension.
fn shorten(name: &str) -> String {
    if name.encode_utf16().count() <= MAX_FILENAME_UNITS {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && name[dot..].encode_utf16().count() <= MAX_EXTENSION_UNITS => {
            name.split_at(dot)
        }
        _ => (name, ""),
    };
    let budget = MAX_FILENAME_UNITS - ext.encode_utf16().count();
    let mut units = 0;
    let mut end = 0;
    for ch in stem.chars() {
        units += ch.len_utf16();
        if units > budget {
            break;
        }
        end += ch.len_utf8();
    }
    let stem = if ext.is_empty() {
        stem[..end].trim_end_matches(is_trailing_junk)
    } else {
        &stem[..end]
    };
    format!("{stem}{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(name: &str) -> String {
        sanitize_filename(name).unwrap_or_else(|e| panic!("`{name}` must be accepted: {e}"))
    }

    #[test]
    fn legitimate_names_pass_unchanged() {
        for name in [
            "vacation_2026.jpg",
            "report final.pdf",
            "r\u{e9}sum\u{e9} (1).pdf",
            "Q&A #3.docx",
            "photo_2026-12-08 10.15.33.jpg",
            "\u{65e5}\u{672c}\u{8a9e}.txt",
            ".gitignore",
            "a..b.txt",
            "wait...what.jpg",
            "archive.tar.gz",
            "noext",
            "x",
            "100%.txt",
            "[draft] v2 {final}.md",
            "it's mine; really,ok.txt",
            "icon@2x.png",
            "caf\u{e9}\u{301}.txt",
            "\u{1F600} smile.png",
            "console.log",
            "CONSOLE.txt",
            "COM10.txt",
            "LPT.txt",
            "a\u{200D}b.txt",
        ] {
            assert_eq!(ok(name), name, "`{name}` must pass unchanged");
        }
    }

    #[test]
    fn reserved_device_names_are_rejected_in_every_form() {
        for name in [
            "con",
            "CON",
            "CON.txt",
            "con.tar.gz",
            "Prn",
            "aux.png",
            "NUL",
            "nul.",
            "com1",
            "COM9.log",
            "COM0",
            "lpt0.txt",
            "LPT9",
            "com\u{b9}.log",
            "COM\u{b2}",
            "lpt\u{b3}.txt",
            "CONIN$",
            "conout$.txt",
            "CON .txt",
            " con",
            "con ",
        ] {
            assert!(
                sanitize_filename(name).is_err(),
                "`{name}` must be rejected"
            );
        }
        for stem in ["CON", "nul", "Aux"] {
            let name = format!("{stem}{}x", " ".repeat(300));
            assert!(
                sanitize_filename(&name).is_err(),
                "`{stem}` + 300 spaces + x must be rejected"
            );
        }
    }

    #[test]
    fn separators_streams_and_nul_are_rejected() {
        for name in [
            "..",
            ".",
            "...",
            "",
            "   ",
            "   ...   ",
            ". . .",
            "a/b",
            "a\\b",
            "/etc/passwd",
            "..\\..\\Windows\\System32\\cmd.exe",
            "../evil.exe",
            "a:b",
            "note.txt:hidden_stream",
            "photo.jpg:Zone.Identifier",
            "bad\0name.txt",
            "\0",
        ] {
            assert!(
                sanitize_filename(name).is_err(),
                "`{name:?}` must be rejected"
            );
        }
    }

    #[test]
    fn names_that_shorten_to_nothing_are_rejected() {
        let hollow = format!(".{}{}", " ".repeat(250), "x".repeat(40));
        assert!(sanitize_filename(&hollow).is_err());
    }

    #[test]
    fn trailing_dots_and_spaces_are_trimmed_in_any_order() {
        assert_eq!(ok("name."), "name");
        assert_eq!(ok("name .."), "name");
        assert_eq!(ok("name. . "), "name");
        assert_eq!(ok("name \u{a0}."), "name");
        assert_eq!(ok("  lead.txt"), "lead.txt");
        assert_eq!(ok("a. b"), "a. b");
    }

    #[test]
    fn control_and_wildcard_characters_become_underscores() {
        assert_eq!(ok("a\u{7}b.txt"), "a_b.txt");
        assert_eq!(ok("a\nb"), "a_b");
        assert_eq!(ok("what?.txt"), "what_.txt");
        assert_eq!(ok("<a>|\"b\"*.txt"), "_a___b__.txt");
    }

    #[test]
    fn bidi_spoofing_characters_are_dropped() {
        assert_eq!(ok("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
        assert_eq!(ok("\u{202E}gpj.exe"), "gpj.exe");
        assert_eq!(ok("a\u{200E}b\u{200F}c\u{061C}d"), "abcd");
        assert_eq!(ok("x\u{2066}y\u{2069}z"), "xyz");
        assert!(sanitize_filename("\u{202E}\u{202E}").is_err());
    }

    #[test]
    fn long_names_are_shortened_keeping_the_extension() {
        let long = format!("{}.pdf", "a".repeat(300));
        let out = ok(&long);
        assert_eq!(out.encode_utf16().count(), MAX_FILENAME_UNITS);
        assert!(out.ends_with("aaa.pdf"));

        let wide = format!("{}.jpg", "\u{65e5}".repeat(300));
        let out = ok(&wide);
        assert!(out.encode_utf16().count() <= MAX_FILENAME_UNITS);
        assert!(out.ends_with("\u{65e5}.jpg"));

        let astral = "\u{1F600}".repeat(150);
        let out = ok(&astral);
        assert_eq!(out.encode_utf16().count(), MAX_FILENAME_UNITS);
        assert!(out.chars().all(|c| c == '\u{1F600}'));

        let no_ext = "b".repeat(300);
        assert_eq!(ok(&no_ext), "b".repeat(MAX_FILENAME_UNITS));

        let long_ext = format!("x.{}", "e".repeat(300));
        assert_eq!(ok(&long_ext).encode_utf16().count(), MAX_FILENAME_UNITS);

        let spaced = format!("{} .txt", "c".repeat(199));
        assert!(std::path::Path::new(&ok(&spaced))
            .extension()
            .is_some_and(|ext| ext == "txt"));

        let exact = "d".repeat(MAX_FILENAME_UNITS);
        assert_eq!(ok(&exact), exact);
    }
}
