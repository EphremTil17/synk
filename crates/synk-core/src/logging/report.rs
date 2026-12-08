use std::fs;
use std::path::{Path, PathBuf};

use crate::error::SynkResult;

const MAX_REPORT_LOG_BYTES: usize = 64 * 1024;

/// Assemble a privacy-safe diagnostic bug report containing system metadata and recent logs.
///
/// Never includes private keys, session keys, or clipboard payloads.
pub fn write_bug_report(
    platform_label: &str,
    device_name: &str,
    extra_status: &str,
    log_file: Option<&Path>,
    output_path: &Path,
) -> SynkResult<PathBuf> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let log_tail = match log_file {
        Some(path) if path.exists() => read_tail_utf8(path, MAX_REPORT_LOG_BYTES),
        _ => "(no log file recorded yet)".to_string(),
    };

    let report = format!(
        "=== Synk Diagnostic Bug Report ===\n\
         Version: {version}\n\
         Platform: {platform_label}\n\
         Arch: {arch}\n\
         Device: {device_name}\n\
         Timestamp (Unix): {now_unix}\n\
         Status: {extra_status}\n\n\
         --- Recent Trace Log (tail up to 64 KB) ---\n\
         {log_tail}\n",
        version = env!("CARGO_PKG_VERSION"),
        arch = std::env::consts::ARCH,
    );

    fs::write(output_path, report)?;
    Ok(output_path.to_path_buf())
}

fn read_tail_utf8(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return "(failed to read log file)".to_string();
    };
    let slice = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        &bytes[..]
    };
    String::from_utf8_lossy(slice).into_owned()
}
