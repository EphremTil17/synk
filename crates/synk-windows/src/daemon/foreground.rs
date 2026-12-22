//! Whether the window in front belongs to a process Windows ranks above Synk. User Interface
//! Privilege Isolation lets a program inject input only into programs at an equal or lower
//! integrity level, and `SendInput` reports neither in its return value nor in `GetLastError` that
//! UIPI dropped the input; comparing integrity levels is the only way to know. Integrity, not
//! elevation, is compared: a `UIAccess` program runs above Synk without being elevated.

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, HWND,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Remembers the answer for the window in front, so the process behind it is looked at only when
/// the foreground window changes.
#[derive(Default)]
pub(crate) struct ForegroundWatch {
    window: isize,
    outranks: bool,
}

impl ForegroundWatch {
    /// Whether the window `current` (0 for none) belongs to a process above Synk. `check` is only
    /// called when `current` is not the window seen last time.
    pub(crate) fn outranks(&mut self, current: isize, check: impl FnOnce(isize) -> bool) -> bool {
        if current != self.window {
            self.window = current;
            self.outranks = current != 0 && check(current);
        }
        self.outranks
    }
}

/// The window that has the focus now; 0 when there is none.
pub(crate) fn foreground_window() -> isize {
    // SAFETY: a plain query with no arguments.
    unsafe { GetForegroundWindow() as isize }
}

/// The program that owns the window in front; `None` when there is none or it cannot be asked.
pub(crate) fn front_program() -> Option<PathBuf> {
    let mut pid = 0u32;
    let mut path = [0u16; 1024];
    let mut len = u32::try_from(path.len()).ok()?;
    // SAFETY: the out-pointers are valid, `len` is the size of `path`, and `process` is closed once.
    let named = unsafe {
        GetWindowThreadProcessId(foreground_window() as HWND, &raw mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let named = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &raw mut len);
        CloseHandle(process);
        named
    };
    let path = path.get(..usize::try_from(len).ok()?)?;
    (named != 0).then(|| OsString::from_wide(path).into())
}

/// The integrity level of a normal program.
const MEDIUM: u32 = 0x2000;

/// What a token's integrity level is, or why it is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Integrity {
    Level(u32),
    Denied,
    Unknown,
}

/// True when the process that owns `window` runs at a higher integrity level than Synk. A process
/// that cannot be opened or queried because access is denied counts as higher: Synk is shut out of
/// exactly the processes that run above it.
pub(crate) fn window_outranks_synk(window: isize) -> bool {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window as HWND, &raw mut pid) };
    if pid == 0 {
        return false;
    }
    // SAFETY: a plain call; a null result is handled below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let theirs = if process.is_null() {
        // SAFETY: reads the calling thread's last error.
        if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            Integrity::Denied
        } else {
            Integrity::Unknown
        }
    } else {
        let level = process_integrity(process);
        // SAFETY: `process` was opened above and is closed once.
        unsafe { CloseHandle(process) };
        level
    };
    outranks(theirs, own_integrity())
}

/// True when this process runs above the level normal programs have.
pub(crate) fn synk_is_above_normal() -> bool {
    matches!(own_integrity(), Integrity::Level(level) if level > MEDIUM)
}

/// True when this process runs at a higher integrity level than the process `pid`.
pub(crate) fn synk_outranks_process(pid: u32) -> bool {
    // SAFETY: a plain call; a null result is handled below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let theirs = process_integrity(process);
    // SAFETY: `process` was opened above and is closed once.
    unsafe { CloseHandle(process) };
    matches!(theirs, Integrity::Level(_)) && outranks(own_integrity(), theirs)
}

/// Whether `theirs` is above `ours`; an unknown level of Synk's own compares as medium.
const fn outranks(theirs: Integrity, ours: Integrity) -> bool {
    let ours = match ours {
        Integrity::Level(level) => level,
        Integrity::Denied | Integrity::Unknown => MEDIUM,
    };
    match theirs {
        Integrity::Level(level) => level > ours,
        Integrity::Denied => true,
        Integrity::Unknown => false,
    }
}

fn own_integrity() -> Integrity {
    static OWN: OnceLock<Integrity> = OnceLock::new();
    // SAFETY: the pseudo handle of the current process needs no closing.
    *OWN.get_or_init(|| process_integrity(unsafe { GetCurrentProcess() }))
}

/// The integrity level (the mandatory label's RID, e.g. 0x2000 medium, 0x3000 high) of `process`.
fn process_integrity(process: HANDLE) -> Integrity {
    let mut token: HANDLE = null_mut();
    // SAFETY: `token` is a valid out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) } == 0 {
        // SAFETY: reads the calling thread's last error.
        return if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            Integrity::Denied
        } else {
            Integrity::Unknown
        };
    }
    // 8-byte aligned room for the label and the SID it points into.
    let mut buffer = [0u64; 16];
    let mut written = 0u32;
    // SAFETY: the pointer and size describe `buffer`; `written` is a valid out-pointer.
    let queried = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buffer.as_mut_ptr().cast::<c_void>(),
            size_of_val(&buffer).try_into().unwrap_or(0),
            &raw mut written,
        )
    };
    // SAFETY: `token` was opened above and is closed once.
    unsafe { CloseHandle(token) };
    if queried == 0 {
        return Integrity::Unknown;
    }
    // SAFETY: on success the buffer starts with a TOKEN_MANDATORY_LABEL whose SID lies inside the
    // buffer; the SID has at least one sub-authority (the level).
    unsafe {
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let sid = label.Label.Sid;
        if sid.is_null() {
            return Integrity::Unknown;
        }
        let count = GetSidSubAuthorityCount(sid);
        if count.is_null() || *count == 0 {
            return Integrity::Unknown;
        }
        Integrity::Level(*GetSidSubAuthority(sid, u32::from(*count - 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_process_is_only_looked_at_when_the_foreground_window_changes() {
        let mut watch = ForegroundWatch::default();
        let mut asked = Vec::new();
        let mut ask = |window: isize, higher: bool| {
            watch.outranks(window, |w| {
                asked.push(w);
                higher
            })
        };
        assert!(!ask(0, true), "no window in front never outranks Synk");
        assert!(ask(10, true));
        assert!(ask(10, false), "the same window keeps its answer");
        assert!(!ask(11, false));
        assert!(ask(10, true), "going back asks again");
        assert_eq!(asked, [10, 11, 10]);
    }

    #[test]
    fn only_a_higher_or_hidden_integrity_level_outranks_synk() {
        use Integrity::{Denied, Level, Unknown};
        let medium = Level(0x2000);
        assert!(outranks(Level(0x3000), medium), "elevated");
        assert!(outranks(Level(0x2010), medium), "UIAccess (medium plus)");
        assert!(outranks(Level(0x4000), medium), "system");
        assert!(!outranks(Level(0x2000), medium), "same level");
        assert!(!outranks(Level(0x1000), medium), "low");
        assert!(outranks(Denied, medium));
        assert!(!outranks(Unknown, medium));
        assert!(!outranks(Level(0x3000), Level(0x3000)), "Synk elevated too");
        assert!(
            outranks(Level(0x3000), Unknown),
            "own level unknown counts as medium"
        );
    }

    #[test]
    fn synk_does_not_outrank_itself_or_a_process_it_cannot_ask() {
        assert!(!synk_outranks_process(std::process::id()));
        // Process 0 cannot be opened.
        assert!(!synk_outranks_process(0));
    }

    #[test]
    fn synk_knows_its_own_level_and_no_window_does_not_outrank_it() {
        assert!(matches!(own_integrity(), Integrity::Level(_)));
        assert!(!window_outranks_synk(0));
    }
}
