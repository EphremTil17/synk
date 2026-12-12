//! File and folder names from the other device, made safe for both platforms.

/// Maximum name length in UTF-16 code units (NTFS allows 255; the rest is headroom for callers
/// that add a suffix such as ` (2)` or `.part`).
const MAX_FILENAME_UNITS: usize = 200;
/// Maximum name length in UTF-8 bytes (Android's file systems allow 255).
const MAX_FILENAME_BYTES: usize = 240;

/// Longest extension (dot included) preserved when a long name is shortened.
const MAX_EXTENSION_UNITS: usize = 32;
const MAX_EXTENSION_BYTES: usize = 64;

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

/// Characters a file name may not hold on Windows (NTFS) or Android (FAT-style public storage).
const fn is_invalid(ch: char) -> bool {
    ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
}

/// Turn an untrusted name into one that is valid on both Windows and Android. Never refuses.
///
/// Bidi override characters are dropped; control characters and `< > : " / \ | ? *` become `_`;
/// leading whitespace and trailing dots and spaces go; a Windows reserved device name (`CON`,
/// `NUL`, `COM1`, ...) gets a `_` prefix; an empty result becomes `file`; and a name longer than
/// 200 UTF-16 units or 240 UTF-8 bytes is shortened keeping its extension.
pub fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&ch| !is_bidi_control(ch))
        .map(|ch| if is_invalid(ch) { '_' } else { ch })
        .collect();
    let mut name = shorten(cleaned.trim_start().trim_end_matches(is_trailing_junk));
    if name.is_empty() {
        return "file".to_owned();
    }
    let stem = name.split('.').next().unwrap_or("").trim_end();
    if WINDOWS_RESERVED
        .iter()
        .any(|r| stem.eq_ignore_ascii_case(r))
    {
        // Shortened again so the prefix never takes the name past the limits.
        name = shorten(&format!("_{name}"));
    }
    name
}

/// Split an untrusted `/`- or `\\`-separated relative path into sanitized components.
///
/// Components made only of dots and spaces (`.`, `..`, `...`) are dropped, so the result never
/// leaves the folder it is placed in; an absolute path or a drive prefix becomes an ordinary
/// relative one. May be empty.
pub fn sanitize_relpath(raw: &str) -> Vec<String> {
    raw.split(['/', '\\'])
        .filter(|part| !part.chars().all(is_trailing_junk))
        .map(sanitize_name)
        .collect()
}

fn fits(name: &str) -> bool {
    name.len() <= MAX_FILENAME_BYTES && name.encode_utf16().count() <= MAX_FILENAME_UNITS
}

/// Cut `name` to the length limits on a char boundary, keeping a short extension.
fn shorten(name: &str) -> String {
    if fits(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(dot)
            if dot > 0
                && name.len() - dot <= MAX_EXTENSION_BYTES
                && name[dot..].encode_utf16().count() <= MAX_EXTENSION_UNITS =>
        {
            name.split_at(dot)
        }
        _ => (name, ""),
    };
    let unit_budget = MAX_FILENAME_UNITS - ext.encode_utf16().count();
    let byte_budget = MAX_FILENAME_BYTES - ext.len();
    let (mut units, mut end) = (0, 0);
    for ch in stem.chars() {
        if units + ch.len_utf16() > unit_budget || end + ch.len_utf8() > byte_budget {
            break;
        }
        units += ch.len_utf16();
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
            "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}.docx",
            "console.log",
            "CONSOLE.txt",
            "COM10.txt",
            "LPT.txt",
            "a\u{200D}b.txt",
        ] {
            assert_eq!(sanitize_name(name), name, "`{name}` must pass unchanged");
        }
    }

    /// A8: the table from the spec, plus the cases the old refusing sanitizer covered.
    #[test]
    fn the_sanitizer_table() {
        for (raw, clean) in [
            ("a:b.txt", "a_b.txt"),
            ("CON.txt", "_CON.txt"),
            ("con", "_con"),
            ("con.tar.gz", "_con.tar.gz"),
            ("Prn", "_Prn"),
            ("nul.", "_nul"),
            ("COM9.log", "_COM9.log"),
            ("lpt\u{b3}.txt", "_lpt\u{b3}.txt"),
            ("conout$.txt", "_conout$.txt"),
            ("CON .txt", "_CON .txt"),
            (" con", "_con"),
            ("name. ", "name"),
            ("name.", "name"),
            ("name .. ", "name"),
            ("name \u{a0}.", "name"),
            ("  lead.txt", "lead.txt"),
            ("a. b", "a. b"),
            ("", "file"),
            ("   ", "file"),
            ("...", "file"),
            (". . .", "file"),
            ("..", "file"),
            ("a/b", "a_b"),
            ("a\\b", "a_b"),
            ("note.txt:hidden_stream", "note.txt_hidden_stream"),
            ("bad\0name.txt", "bad_name.txt"),
            ("a\u{7}b.txt", "a_b.txt"),
            ("what?.txt", "what_.txt"),
            ("<a>|\"b\"*.txt", "_a___b__.txt"),
            ("invoice\u{202E}fdp.exe", "invoicefdp.exe"),
            ("\u{202E}\u{202E}", "file"),
            ("x\u{2066}y\u{2069}z", "xyz"),
            ("a\u{7f}b", "a_b"),
        ] {
            assert_eq!(sanitize_name(raw), clean, "{raw:?}");
        }
    }

    #[test]
    fn relative_paths_never_escape_the_folder() {
        let parts = |raw: &str| sanitize_relpath(raw);
        assert_eq!(parts("../../x"), ["x"]);
        assert_eq!(
            parts("..\\..\\Windows\\System32\\cmd.exe"),
            ["Windows", "System32", "cmd.exe"]
        );
        assert_eq!(parts("/etc/passwd"), ["etc", "passwd"]);
        assert_eq!(parts("C:\\x\\y.txt"), ["C_", "x", "y.txt"]);
        assert_eq!(parts("a/./b//c."), ["a", "b", "c"]);
        assert_eq!(parts("sub/CON/aux.txt"), ["sub", "_CON", "_aux.txt"]);
        assert_eq!(parts(".."), Vec::<String>::new());
        assert_eq!(parts(""), Vec::<String>::new());
        assert_eq!(parts(" .. /x"), ["x"]);
        assert_eq!(parts("a/.../b/. ./c"), ["a", "b", "c"]);
    }

    #[test]
    fn long_names_are_shortened_keeping_the_extension() {
        let long = format!("{}.pdf", "a".repeat(296));
        assert_eq!(long.len(), 300);
        let out = sanitize_name(&long);
        assert_eq!(out.encode_utf16().count(), MAX_FILENAME_UNITS);
        assert!(out.ends_with("aaa.pdf"));

        let wide = format!("{}.jpg", "\u{65e5}".repeat(300));
        let out = sanitize_name(&wide);
        assert!(
            out.len() <= MAX_FILENAME_BYTES && out.encode_utf16().count() <= MAX_FILENAME_UNITS
        );
        assert!(out.ends_with("\u{65e5}.jpg"));

        let astral = "\u{1F600}".repeat(150);
        let out = sanitize_name(&astral);
        assert_eq!(out.len(), MAX_FILENAME_BYTES);
        assert!(out.chars().all(|c| c == '\u{1F600}'));

        assert_eq!(
            sanitize_name(&"b".repeat(300)),
            "b".repeat(MAX_FILENAME_UNITS)
        );
        assert_eq!(
            sanitize_name(&format!("x.{}", "e".repeat(300)))
                .encode_utf16()
                .count(),
            MAX_FILENAME_UNITS
        );
        let spaced = format!("{} .txt", "c".repeat(199));
        assert!(std::path::Path::new(&sanitize_name(&spaced))
            .extension()
            .is_some_and(|ext| ext == "txt"));
        let exact = "d".repeat(MAX_FILENAME_UNITS);
        assert_eq!(sanitize_name(&exact), exact);
        // A reserved stem padded far past the limit still ends up prefixed, never bare.
        let padded = sanitize_name(&format!("CON{}x", " ".repeat(300)));
        assert!(padded.starts_with("_CON"), "{padded}");
        let reserved_long = sanitize_name(&format!("CON{}.txt", " ".repeat(300)));
        assert!(reserved_long.starts_with("_CON"), "{reserved_long}");
        assert!(
            reserved_long.encode_utf16().count() <= MAX_FILENAME_UNITS,
            "{} units",
            reserved_long.encode_utf16().count()
        );
    }
}
