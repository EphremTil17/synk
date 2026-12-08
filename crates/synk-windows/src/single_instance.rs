//! Windows single-instance enforcement using a named Win32 kernel mutex.
//!
//! Prevents launching duplicate `synk-windows` daemons that would fight over
//! TCP/UDP ports (`41720-41722`) or cause stale pairing states.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

const MUTEX_NAME: &str = "Local\\SynkWindowsDaemon_SingleInstance_v1";

/// RAII owner of the global session mutex; released automatically when Synk exits.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    /// Attempt to claim the single-instance lock.
    ///
    /// Returns `None` (after notifying the user) if another Synk instance is already running.
    pub fn acquire_or_notify() -> Option<Self> {
        let wide_name = to_wide_null(MUTEX_NAME);
        let handle = unsafe { CreateMutexW(null(), 0, wide_name.as_ptr()) };
        if handle.is_null() {
            return None;
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            show_already_running_dialog();
            return None;
        }

        Some(Self { handle })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

fn show_already_running_dialog() {
    let title = to_wide_null("Synk");
    let body = to_wide_null(
        "Synk is already running.\n\nOpen it from the Windows system tray icon in the bottom-right corner.",
    );
    unsafe {
        MessageBoxW(
            null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    let mut out: Vec<u16> = s.encode_utf16().collect();
    out.push(0);
    out
}
