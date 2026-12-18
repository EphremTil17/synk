use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::SynkResult;

const MAX_REPORT_LOG_BYTES: usize = 64 * 1024;

/// Hex runs at least this long (SHA-256 fingerprints, keys) are cut to `KEPT_HEX_CHARS`.
const MIN_REDACTED_HEX_CHARS: usize = 32;
const KEPT_HEX_CHARS: usize = 8;

/// Assemble a diagnostic bug report containing system metadata and recent logs.
///
/// The log tail has IP addresses and long hex strings (fingerprints, keys) masked. Device names,
/// file names and other free text in log lines are NOT redacted, so users should skim the
/// report before sharing it.
pub fn write_bug_report(
    platform_label: &str,
    device_name: &str,
    extra_status: &str,
    log_file: Option<&Path>,
    output_path: &Path,
) -> SynkResult<PathBuf> {
    write_bug_report_with_crash(
        platform_label,
        device_name,
        extra_status,
        log_file,
        None,
        output_path,
    )
}

/// Like [`write_bug_report`], also appending a bounded `--- Last crash ---` section from
/// `crash_file` when present so a logged panic survives log growth or rotation.
pub fn write_bug_report_with_crash(
    platform_label: &str,
    device_name: &str,
    extra_status: &str,
    log_file: Option<&Path>,
    crash_file: Option<&Path>,
    output_path: &Path,
) -> SynkResult<PathBuf> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let log_tail = match log_file {
        Some(path) if path.exists() => redact(&read_tail_utf8(path, MAX_REPORT_LOG_BYTES)),
        _ => "(no log file recorded yet)".to_string(),
    };

    let mut report = format!(
        "=== Synk Diagnostic Bug Report ===\n\
         Version: {version}\n\
         Platform: {platform_label}\n\
         Arch: {arch}\n\
         Device: {device_name}\n\
         Timestamp (Unix): {now_unix}\n\
         Status: {extra_status}\n\n\
         --- Recent Trace Log (tail up to 64 KB; IP addresses and fingerprints masked) ---\n\
         {log_tail}\n",
        version = env!("CARGO_PKG_VERSION"),
        arch = std::env::consts::ARCH,
    );

    if let Some(path) = crash_file.filter(|p| p.is_file()) {
        let crash_body = redact(&read_head_utf8(path, MAX_REPORT_LOG_BYTES));
        if !crash_body.trim().is_empty() {
            report.push_str("\n--- Last crash ---\n");
            report.push_str(&crash_body);
            if !crash_body.ends_with('\n') {
                report.push('\n');
            }
        }
    }

    fs::write(output_path, report)?;
    Ok(output_path.to_path_buf())
}

fn read_head_utf8(path: &Path, max_bytes: usize) -> String {
    let Ok(file) = fs::File::open(path) else {
        return "(failed to read crash file)".to_string();
    };
    let mut bytes = Vec::new();
    if file.take(max_bytes as u64).read_to_end(&mut bytes).is_err() {
        return "(failed to read crash file)".to_string();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn read_tail_utf8(path: &Path, max_bytes: usize) -> String {
    let Ok((bytes, cut)) = read_tail(path, max_bytes as u64) else {
        return "(failed to read log file)".to_string();
    };
    let mut tail = &bytes[..];
    // Drop the partial first line when the read started mid-file.
    if cut {
        if let Some(newline) = tail.iter().position(|&b| b == b'\n') {
            tail = &tail[newline + 1..];
        }
    }
    String::from_utf8_lossy(tail).into_owned()
}

/// Read at most the last `max_bytes` of `path`; also report whether earlier bytes were skipped.
fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let mut file = fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    Ok((bytes, start > 0))
}

/// Mask IPv4/IPv6 addresses and shorten long hex strings in `text`.
fn redact(text: &str) -> String {
    let in_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let is_token_char = |c: char| c.is_ascii_hexdigit() || c == '.' || c == ':';
        match rest.find(is_token_char) {
            None => {
                out.push_str(rest);
                break;
            }
            Some(start) => {
                out.push_str(&rest[..start]);
                let token_len = rest[start..]
                    .find(|c: char| !is_token_char(c))
                    .unwrap_or(rest.len() - start);
                let end = start + token_len;
                // `ip:fe80::1`: a single leading colon is a separator, not part of the address.
                let (start, after_word) = if rest[start..end].starts_with(':')
                    && !rest[start..end].starts_with("::")
                    && token_len > 1
                {
                    out.push(':');
                    (start + 1, false)
                } else {
                    (
                        start,
                        rest[..start].chars().next_back().is_some_and(in_word),
                    )
                };
                // A run that begins or ends inside a word (`synk_core::crypto`, where `e::c` looks
                // like IPv6 groups) is not an IPv6 address.
                let mid_word = after_word || rest[end..].chars().next().is_some_and(in_word);
                redact_token(&rest[start..end], mid_word, &mut out);
                rest = &rest[end..];
            }
        }
    }
    out
}

/// `token` is a maximal run of hex digits, `.` and `:`; `mid_word` when a letter, digit or `_` touches it.
fn redact_token(token: &str, mid_word: bool, out: &mut String) {
    // Sentence punctuation can trail an address ("connected to 10.0.0.2.").
    let body_len = token.trim_end_matches(['.', ':']).len();
    let (body, tail) = token.split_at(body_len);

    let (addr, port) = match body.split_once(':') {
        Some((addr, port)) if is_ipv4(addr) && port.bytes().all(|b| b.is_ascii_digit()) => {
            (addr, &body[addr.len()..])
        }
        _ => (body, ""),
    };
    if is_ipv4(addr) {
        out.push_str("<ipv4>");
        out.push_str(port);
    } else if !mid_word && is_ipv6(body) {
        out.push_str("<ipv6>");
    } else if body.len() >= MIN_REDACTED_HEX_CHARS && body.bytes().all(|b| b.is_ascii_hexdigit()) {
        out.push_str(&body[..KEPT_HEX_CHARS]);
        out.push_str("...");
    } else {
        out.push_str(body);
    }
    out.push_str(tail);
}

fn is_ipv4(s: &str) -> bool {
    let mut parts = 0;
    for part in s.split('.') {
        parts += 1;
        if part.is_empty()
            || part.len() > 3
            || !part.bytes().all(|b| b.is_ascii_digit())
            || part.parse::<u16>().map_or(true, |n| n > 255)
        {
            return false;
        }
    }
    parts == 4
}

/// Colon-separated hex groups that either contain `::` or spell out all eight groups; plain
/// clock times like `10:15:33` do neither. A trailing dotted IPv4 (`::ffff:10.0.0.2`) counts as
/// two groups.
fn is_ipv6(s: &str) -> bool {
    let mut groups: Vec<&str> = s.split(':').collect();
    let mut count = groups.len();
    if groups.last().is_some_and(|last| is_ipv4(last)) {
        groups.pop();
        count += 1;
    }
    (s.contains("::") || count == 8)
        && count <= 9
        && groups
            .iter()
            .all(|g| g.len() <= 4 && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_addresses_and_fingerprints_but_keeps_everything_else() {
        let fp = "3f2a9c41d8e7b6a5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a2b1";
        let line = format!(
            "2026-12-08T10:15:33.123456Z INFO connected to 192.168.1.20:41721 peer [fe80::1c2:3ff:fe4:5]:41721 \
             via ::1 mapped ::ffff:192.168.1.20 pinned {fp} id 0123456789abcdef0123456789abcdef ok 10.0.0.2."
        );
        let out = redact(&line);
        assert_eq!(
            out,
            "2026-12-08T10:15:33.123456Z INFO connected to <ipv4>:41721 peer [<ipv6>]:41721 \
             via <ipv6> mapped <ipv6> pinned 3f2a9c41... id 01234567... ok <ipv4>."
        );
    }

    #[test]
    fn log_targets_are_not_mistaken_for_ipv6_addresses() {
        let line =
            "2026-12-08T10:15:33Z  INFO synk_windows::daemon::server: src/daemon/server.rs:12: \
                    peer=192.168.1.20:41721 synk_core::crypto::tls synk_ffi::engine face::foo \
                    from [fe80::1]:41721 ip:fe80::1 to:2001:db8::1";
        assert_eq!(
            redact(line),
            "2026-12-08T10:15:33Z  INFO synk_windows::daemon::server: src/daemon/server.rs:12: \
             peer=<ipv4>:41721 synk_core::crypto::tls synk_ffi::engine face::foo \
             from [<ipv6>]:41721 ip:<ipv6> to:<ipv6>"
        );
    }

    #[test]
    fn leaves_timestamps_versions_and_short_hex_alone() {
        for text in [
            "10:15:33 version 0.2.0 build deadbeef port 41722",
            "1.2.3 and 1.2.3.4.5 and 999.1.1.1 and 256.0.0.1",
            "abcd:ef01 deadbeefdeadbeef",
            "",
        ] {
            assert_eq!(redact(text), text);
        }
    }

    #[test]
    fn tail_starts_on_a_line_boundary_when_truncated() {
        let dir = std::env::temp_dir().join(format!("synk-report-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("synk.log");
        fs::write(&log, "first line\nsecond line\nthird line\n").unwrap();
        assert_eq!(
            read_tail_utf8(&log, 1000),
            "first line\nsecond line\nthird line\n"
        );
        assert_eq!(read_tail_utf8(&log, 15), "third line\n");

        let report = dir.join("report.txt");
        fs::write(&log, "peer 192.168.0.7 ok\n").unwrap();
        write_bug_report("test", "PC", "idle", Some(&log), &report).unwrap();
        let text = fs::read_to_string(&report).unwrap();
        assert!(text.contains("peer <ipv4> ok") && !text.contains("192.168.0.7"));
        let _ = fs::remove_dir_all(&dir);
    }
}
