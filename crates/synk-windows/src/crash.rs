//! Build identity and crash capture: a panic hook that writes the message, the location and a
//! backtrace to `synk.log` and to a marker file next to it, which the next start reports.
//!
//! Release builds ship without their PDB, so the backtrace's names are `<unknown>` there; every
//! frame is also written as `<module>+0x<offset>` (its address minus the module's load base),
//! which the release's kept PDB resolves offline (`docs/decoding-crash-reports.md`).

use std::backtrace::Backtrace;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::{self, PanicHookInfo};
use std::path::{Path, PathBuf};

use serde::Serialize;
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};

/// The most frames written as module offsets (the call can capture at most 62 at once).
const MAX_FRAMES: usize = 62;

/// The marker a panic leaves next to `synk.log`; it stays until the user dismisses the notice.
pub(crate) const MARKER_FILE: &str = "synk-crash.txt";

/// The version and build commit this binary was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AppIdentity {
    pub version: &'static str,
    /// Short commit, or "" when the build did not name one.
    pub build_commit: &'static str,
}

/// This build's identity (`synk_core::APP_VERSION`, `synk_core::BUILD_COMMIT`).
pub(crate) const fn app_identity() -> AppIdentity {
    AppIdentity {
        version: synk_core::APP_VERSION,
        build_commit: synk_core::BUILD_COMMIT,
    }
}

/// Where the marker for `log_file` lives.
pub(crate) fn marker_for(log_file: &Path) -> PathBuf {
    log_file.with_file_name(MARKER_FILE)
}

/// Log every panic, on any thread, to `log_file` and its marker, then run the hook that was
/// there before. The hook opens its own handles and never goes through the logger, so a panic
/// raised while the logger holds its lock cannot deadlock here, and it ignores write errors so it
/// cannot panic a second time.
pub(crate) fn install(log_file: PathBuf) {
    let marker = marker_for(&log_file);
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let text = crash_text(info);
        let _ = append(&log_file, &text);
        let _ = fs::write(&marker, &text);
        previous(info);
    }));
}

fn append(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())
}

/// What a panic leaves in the log and the marker.
fn crash_text(info: &PanicHookInfo<'_>) -> String {
    let message = info
        .payload_as_str()
        .unwrap_or("(a panic without a message)");
    let location = info
        .location()
        .map_or_else(|| "unknown".to_owned(), ToString::to_string);
    let thread = std::thread::current();
    let identity = app_identity();
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!(
        "=== Synk crashed ===\n\
         Version: {} ({})\n\
         Timestamp (Unix): {unix}\n\
         Thread: {}\n\
         Panic: {message}\n\
         Location: {location}\n\
         Frames (module+offset; every frame but the first is a return address):\n{}\
         Backtrace:\n{}\n",
        identity.version,
        if identity.build_commit.is_empty() {
            "no build commit"
        } else {
            identity.build_commit
        },
        thread.name().unwrap_or("unnamed"),
        module_frames(),
        Backtrace::force_capture(),
    )
}

/// The calling thread's stack, one `  <module>+0x<offset>` line per frame.
fn module_frames() -> String {
    let mut frames = [std::ptr::null_mut(); MAX_FRAMES];
    // SAFETY: the pointer and count describe `frames`; the hash is not wanted.
    let captured = unsafe {
        RtlCaptureStackBackTrace(
            0,
            u32::try_from(MAX_FRAMES).unwrap_or(0),
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    let mut text = String::new();
    for &address in frames.iter().take(usize::from(captured)) {
        let (module, offset) = module_offset(address as usize);
        let _ = writeln!(text, "  {module}+{offset:#x}");
    }
    text
}

/// The file name of the module holding `address` and the address's offset from its load base;
/// `("?", address)` when no module holds it.
fn module_offset(address: usize) -> (String, usize) {
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: with FROM_ADDRESS the "name" is an address inside the module; UNCHANGED_REFCOUNT
    // leaves nothing to free; `module` is a valid out-pointer.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            address as *const u16,
            &raw mut module,
        )
    } != 0;
    if !found || module.is_null() {
        return ("?".to_owned(), address);
    }
    let mut path = [0u16; 512];
    // SAFETY: the pointer and length describe `path`.
    let len = unsafe {
        GetModuleFileNameW(
            module,
            path.as_mut_ptr(),
            u32::try_from(path.len()).unwrap_or(0),
        )
    };
    let offset = address.wrapping_sub(module as usize);
    if len == 0 {
        return ("?".to_owned(), offset);
    }
    let path = String::from_utf16_lossy(path.get(..len as usize).unwrap_or(&[]));
    let name = path
        .rsplit('\\')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("?")
        .to_owned();
    (name, offset)
}

/// Whether the run before this one left a crash marker.
pub(crate) fn crashed_last_run(marker: &Path) -> bool {
    marker.is_file()
}

/// Forget the last crash: remove its marker.
pub(crate) fn dismiss(marker: &Path) -> io::Result<()> {
    match fs::remove_file(marker) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    // The panic hook itself is tested in processes of its own: `tests/crash_main.rs`.

    #[test]
    fn the_identity_is_the_engines() {
        let identity = super::app_identity();
        assert_eq!(identity.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(identity.build_commit, synk_core::BUILD_COMMIT);
    }
}
