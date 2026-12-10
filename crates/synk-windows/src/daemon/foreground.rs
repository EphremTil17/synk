//! Whether the window in front belongs to an elevated process. Synk runs without elevation, so
//! Windows (UIPI) silently drops the input it injects while such a window has the focus: the call
//! still reports success, so this is the only way to know.

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, HWND,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

#[expect(
    clippy::cast_possible_truncation,
    reason = "the size of a small struct"
)]
const ELEVATION_SIZE: u32 = size_of::<TOKEN_ELEVATION>() as u32;

/// How often a notice about an elevated window in front may reach the activity list.
const NOTICE_EVERY: Duration = Duration::from_secs(30);

/// Remembers the answer for the window in front, so the process behind it is looked at only when
/// the foreground window changes.
#[derive(Default)]
pub(crate) struct ForegroundWatch {
    window: isize,
    elevated: bool,
}

impl ForegroundWatch {
    /// Whether the window `current` (0 for none) belongs to an elevated process. `check` is only
    /// called when `current` is not the window seen last time.
    pub(crate) fn is_elevated(
        &mut self,
        current: isize,
        check: impl FnOnce(isize) -> bool,
    ) -> bool {
        if current != self.window {
            self.window = current;
            self.elevated = current != 0 && check(current);
        }
        self.elevated
    }
}

/// The window that has the focus now; 0 when there is none.
pub(crate) fn foreground_window() -> isize {
    // SAFETY: a plain query with no arguments.
    unsafe { GetForegroundWindow() as isize }
}

/// True when the process that owns `window` runs elevated. A process that cannot be opened or
/// queried because access is denied is treated as elevated: Synk, at normal rights, is shut out of
/// exactly the processes that run at higher ones.
pub(crate) fn window_is_elevated(window: isize) -> bool {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window as HWND, &raw mut pid) };
    if pid == 0 {
        return false;
    }
    // SAFETY: a plain call; a null result is handled below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        // SAFETY: reads the calling thread's last error.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let elevated = token_is_elevated(process);
    // SAFETY: `process` was opened above and is closed once.
    unsafe { CloseHandle(process) };
    elevated
}

fn token_is_elevated(process: HANDLE) -> bool {
    let mut token: HANDLE = null_mut();
    // SAFETY: `token` is a valid out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) } == 0 {
        // SAFETY: reads the calling thread's last error.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    // SAFETY: TOKEN_ELEVATION is plain data for which all-zero is a valid value.
    let mut elevation: TOKEN_ELEVATION = unsafe { zeroed() };
    let mut written = 0u32;
    // SAFETY: the pointer and size describe `elevation`; `written` is a valid out-pointer.
    let queried = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast::<c_void>(),
            ELEVATION_SIZE,
            &raw mut written,
        )
    };
    // SAFETY: `token` was opened above and is closed once.
    unsafe { CloseHandle(token) };
    queried == 0 || elevation.TokenIsElevated != 0
}

/// Decides when an elevated window in front, while input is arriving, deserves a notice.
#[derive(Default)]
pub(crate) struct ElevatedNotice {
    last: Option<Instant>,
}

impl ElevatedNotice {
    pub(crate) fn should_notify(&mut self, elevated: bool, input_arriving: bool) -> bool {
        let due = self.last.is_none_or(|at| at.elapsed() >= NOTICE_EVERY);
        if elevated && input_arriving && due {
            self.last = Some(Instant::now());
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_process_is_only_looked_at_when_the_foreground_window_changes() {
        let mut watch = ForegroundWatch::default();
        let mut asked = Vec::new();
        let mut ask = |window: isize, elevated: bool| {
            watch.is_elevated(window, |w| {
                asked.push(w);
                elevated
            })
        };
        assert!(!ask(0, true), "no window in front is never elevated");
        assert!(ask(10, true));
        assert!(ask(10, false), "the same window keeps its answer");
        assert!(!ask(11, false));
        assert!(ask(10, true), "going back asks again");
        assert_eq!(asked, [10, 11, 10]);
    }

    #[test]
    fn a_notice_needs_an_elevated_window_and_input_and_comes_once_per_window() {
        let mut notice = ElevatedNotice::default();
        assert!(!notice.should_notify(false, true));
        assert!(!notice.should_notify(true, false));
        assert!(notice.should_notify(true, true));
        assert!(!notice.should_notify(true, true), "inside the window");
        notice.last = Instant::now().checked_sub(Duration::from_secs(31));
        assert!(notice.should_notify(true, true));
    }

    #[test]
    fn no_window_is_not_elevated() {
        assert!(!window_is_elevated(0));
    }
}
