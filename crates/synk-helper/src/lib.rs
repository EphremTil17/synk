//! Synk's admin helper: what lets the phone's pointer and keys reach administrator windows and UAC
//! prompts, for people who turn that on in Settings.
//!
//! This library holds all of the helper's logic and also what `synk-windows` shares with it, so
//! that every such function exists once: the names below, the [`wire`] format, timed [`pipe`]
//! input and output, the installed [`state`], [`security`] descriptors and SIDs, and the look at
//! the input [`desktop`].
//!
//! `synk-helper.exe` is [`run`] and nothing else. It is the setup step (`--install`,
//! `--uninstall`), the service (`--service`) and the injector (`--inject`), one process each.

mod cli;
pub mod desktop;
mod eventlog;
mod injector;
pub mod pipe;
pub mod security;
mod service;
mod setup;
pub mod speed;
pub mod state;
pub mod wire;

pub use cli::run;

use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

/// Raised whenever the helper's behaviour changes; the install step records it. Synk offers an
/// update when the installed one is lower than its own.
pub const REVISION: u32 = 1;

/// Changes only when an older Synk or helper could not talk to the new one. Both sides send it as
/// their first byte.
pub const PROTOCOL: u8 = 1;

/// The service, as the service manager knows it.
pub const SERVICE_NAME: &str = "SynkHelper";

/// The name people see: the service's display name, the installed folder, the entry in Settings >
/// Apps and the Event Log source.
pub const DISPLAY_NAME: &str = "Synk Helper";

/// Only administrators and the system can create a pipe under this prefix, so nobody else can
/// pose as the helper.
pub const PIPE_NAME: &str = r"\\.\pipe\ProtectedPrefix\Administrators\SynkHelper";

/// The helper's file name, beside Synk's own exe and in the installed folder.
pub const EXE_NAME: &str = "synk-helper.exe";

/// Installs, updates or repairs the helper: followed by the SID of the user it is turned on for.
/// Needs administrator rights.
pub const INSTALL_ARG: &str = "--install";

/// Removes the helper for every user of the PC. Asks for administrator rights if it has none.
pub const UNINSTALL_ARG: &str = "--uninstall";

/// `text` as the NUL-terminated UTF-16 string Windows takes.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// # Safety
/// `text` must point to a NUL-terminated UTF-16 string.
unsafe fn from_wide_ptr(text: *const u16) -> String {
    let mut len = 0;
    // SAFETY: the caller promises a NUL terminator.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` units were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) })
}

/// `%SystemRoot%\System32`, asked from Windows rather than taken from the environment.
fn system_dir() -> std::io::Result<String> {
    let mut path = [0u16; 260];
    // SAFETY: `path` has the length passed.
    let len = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), len_u32(path.len())) } as usize;
    if len == 0 || len >= path.len() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(String::from_utf16_lossy(&path[..len]))
}

fn len_u32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// A Win32 error code as an [`std::io::Error`].
fn win32_error(code: u32) -> std::io::Error {
    std::io::Error::from_raw_os_error(code.cast_signed())
}
