//! The desktop that receives input, and whether the session is locked.

use std::io;
use std::ptr::null_mut;

use windows_sys::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, HDESK, UOI_NAME,
};

/// The desktop that received input when it was opened, closed on drop.
#[derive(Debug)]
pub struct InputDesktop(HDESK);

impl InputDesktop {
    /// Open it with `access` (`DESKTOP_*`). Access is denied to a normal program while the secure
    /// desktop (UAC prompt, lock and sign-in screens) receives input.
    pub fn open(access: u32) -> io::Result<Self> {
        // SAFETY: a plain call; a null handle is handled below.
        let desktop = unsafe { OpenInputDesktop(0, 0, access) };
        if desktop.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(desktop))
    }

    /// `Default` is the user's own desktop, `Winlogon` the secure one.
    pub fn name(&self) -> io::Result<String> {
        let mut name = [0u16; 64];
        let mut needed = 0u32;
        // SAFETY: the pointer and byte size describe `name`; `needed` is a valid out-pointer.
        let named = unsafe {
            GetUserObjectInformationW(
                self.0,
                UOI_NAME,
                name.as_mut_ptr().cast(),
                size_of_val(&name).try_into().unwrap_or(0),
                &raw mut needed,
            )
        };
        if named == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        Ok(String::from_utf16_lossy(&name[..len]))
    }

    /// Make it the calling thread's desktop: `SendInput` and `GetForegroundWindow` then act on it.
    /// Fails for a thread that has a window or a hook. The desktop must outlive that use.
    pub(crate) fn make_current(&self) -> io::Result<()> {
        // SAFETY: an open desktop handle; the call acts on this thread only.
        if unsafe { SetThreadDesktop(self.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for InputDesktop {
    fn drop(&mut self) {
        // SAFETY: opened in `open` and closed once.
        unsafe { CloseDesktop(self.0) };
    }
}

/// Whether this session is locked (`WTSINFOEX_LEVEL1_W.SessionFlags`); `None` when not known.
pub fn session_locked() -> Option<bool> {
    let mut buffer: *mut u16 = null_mut();
    let mut bytes = 0u32;
    // SAFETY: both out-pointers are valid; on success the buffer is freed below.
    let queried = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &raw mut buffer,
            &raw mut bytes,
        )
    } != 0;
    if !queried || buffer.is_null() {
        return None;
    }
    let enough = usize::try_from(bytes).is_ok_and(|n| n >= size_of::<WTSINFOEXW>());
    // SAFETY: Windows returned a WTSINFOEXW of `bytes` bytes, checked to be large enough; level 1
    // is the only level and its union member is the one read.
    let flags = enough.then(|| unsafe {
        let info = buffer.cast::<WTSINFOEXW>().read_unaligned();
        (info.Level == 1).then_some(info.Data.WTSInfoExLevel1.SessionFlags)
    });
    // SAFETY: frees the buffer Windows allocated above, once.
    unsafe { WTSFreeMemory(buffer.cast()) };
    match flags.flatten().map(i32::cast_unsigned) {
        Some(WTS_SESSIONSTATE_LOCK) => Some(true),
        Some(WTS_SESSIONSTATE_UNLOCK) => Some(false),
        _ => None,
    }
}
