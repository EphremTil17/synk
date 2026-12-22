//! The real desktop. The only call of `SendInput` in the helper is here.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows_sys::Win32::System::StationsAndDesktops::{
    DESKTOP_JOURNALPLAYBACK, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::System;
use crate::desktop::{session_locked, InputDesktop};
use crate::eventlog::{self, Entry, Log};
use crate::len_u32;

/// Without journal playback `SendInput` reports success on the secure desktop and does nothing.
const ACCESS: u32 = DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_JOURNALPLAYBACK;

pub(super) struct Windows {
    /// This thread's desktop and its name; `None` while it is the one the process started on.
    current: Option<(InputDesktop, String)>,
    log: Log,
}

impl Windows {
    pub(super) fn new() -> Self {
        Self {
            current: None,
            log: Log::new(eventlog::write),
        }
    }
}

impl System for Windows {
    fn follow_input_desktop(&mut self) -> io::Result<String> {
        let desktop = InputDesktop::open(ACCESS)?;
        let name = desktop.name()?;
        if self.current.as_ref().is_none_or(|(_, now)| *now != name) {
            desktop.make_current()?;
            self.current = Some((desktop, name.clone()));
        }
        Ok(name)
    }

    fn program_in_front(&mut self) -> Option<String> {
        let mut process = 0;
        // SAFETY: plain calls and a valid out-pointer; no window gives no process.
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &raw mut process) };
        if process == 0 {
            return None;
        }
        // SAFETY: a plain call; a null handle is handled below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process) };
        if process.is_null() {
            return None;
        }
        // SAFETY: just opened, and owned by nothing else.
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let mut path = [0u16; 1024];
        let mut len = len_u32(path.len());
        // SAFETY: an open process handle; `path` has the length passed.
        let ok = unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &raw mut len)
        };
        (ok != 0).then(|| String::from_utf16_lossy(&path[..len as usize]))
    }

    fn locked(&mut self) -> Option<bool> {
        session_locked()
    }

    fn send(&mut self, inputs: &[INPUT]) -> usize {
        let size = i32::try_from(size_of::<INPUT>()).unwrap_or(0);
        // SAFETY: the pointer and length describe `inputs`, all fully initialised.
        unsafe { SendInput(len_u32(inputs.len()), inputs.as_ptr(), size) as usize }
    }

    fn note(&mut self, entry: Entry<'static>) {
        self.log.note(entry);
    }
}
