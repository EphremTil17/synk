//! Whether Windows is keeping the phone's input out, and why: the value `input_block` carries
//! (0 flows, 1 an administrator window is in front, 2 a UAC prompt is up, 3 the PC is locked and
//! refuses input, 4 remote input is off), decided once a second from what the daemon can see, with one notice per
//! episode.

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS, UOI_NAME,
};

use super::foreground::{foreground_window, window_outranks_synk, ForegroundWatch};

pub(crate) const FLOWS: u8 = 0;
pub(crate) const ADMIN_WINDOW: u8 = 1;
pub(crate) const UAC_PROMPT: u8 = 2;
pub(crate) const LOCKED: u8 = 3;
pub(crate) const REMOTE_INPUT_OFF: u8 = 4;

/// Which desktop receives input now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputDesktop {
    /// The user's own desktop ("Default").
    User,
    /// Another desktop: the secure desktop of a UAC prompt or of the sign-in and lock screens.
    /// Synk cannot even open it.
    Secure,
    /// It could not be told.
    Unknown,
}

/// What the system says, looked at once a second while a phone is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SystemView {
    /// The window in front belongs to a process above Synk's integrity level.
    pub outranked: bool,
    pub desktop: InputDesktop,
    /// The session is locked; `None` when Windows did not say.
    pub locked: Option<bool>,
}

impl SystemView {
    /// Nothing known: what tests and a daemon without the system look see.
    pub(crate) const UNKNOWN: Self = Self {
        outranked: false,
        desktop: InputDesktop::Unknown,
        locked: None,
    };
}

/// Why input would not reach Windows now, 0 when nothing stands in the way. `refused` is
/// detector A: `SendInput` inserted fewer events than it was given since the last look, which
/// happens when the input desktop is not the user's (secure desktop, lock screen); UIPI never
/// shows there, so an administrator window is told from the integrity levels alone.
pub(crate) const fn block_cause(refused: bool, view: SystemView) -> u8 {
    if matches!(view.locked, Some(true)) {
        // Input can still reach the lock screen itself: only a refusal says that it is blocked.
        return if refused { LOCKED } else { FLOWS };
    }
    if matches!(view.desktop, InputDesktop::Secure) {
        // A secure desktop while unlocked is a UAC prompt; when the lock state is unknown it may
        // be the sign-in screen, which the contract also reports as 2.
        return UAC_PROMPT;
    }
    if view.outranked {
        return ADMIN_WINDOW;
    }
    if refused {
        // Refused on the user's desktop with nothing above Synk in front: a cause Synk cannot
        // name, reported as 2 (the contract's value when 2 and 3 cannot be told apart).
        return UAC_PROMPT;
    }
    FLOWS
}

/// One block episode: it starts when input arrives while something blocks it, keeps the cause's
/// current value while it lasts, and ends as soon as the cause is gone, whether or not more input
/// arrives.
#[derive(Debug, Default)]
pub(crate) struct BlockEpisode {
    value: u8,
}

impl BlockEpisode {
    /// Take the cause seen now and whether input is arriving. Returns the value when this starts
    /// a new episode (the moment for its one notice).
    pub(crate) const fn update(&mut self, cause: u8, flowing: bool) -> Option<u8> {
        if self.value == FLOWS {
            if cause != FLOWS && flowing {
                self.value = cause;
                return Some(cause);
            }
            return None;
        }
        self.value = cause;
        None
    }

    pub(crate) const fn value(&self) -> u8 {
        self.value
    }

    /// The session ended: no episode carries over to the next one.
    pub(crate) const fn reset(&mut self) {
        self.value = FLOWS;
    }
}

/// The Windows notification for an episode that starts with `value`.
pub(crate) const fn notification(value: u8) -> &'static str {
    match value {
        ADMIN_WINDOW => "Windows is blocking Synk: an administrator window is in front.",
        LOCKED => "Windows is blocking Synk: the PC is locked.",
        _ => "Windows is blocking Synk: a UAC prompt is up.",
    }
}

/// The "Other activity" entry for an episode that starts with `value`.
pub(crate) const fn activity(value: u8) -> &'static str {
    match value {
        ADMIN_WINDOW => "Input is blocked while an administrator window is in front",
        LOCKED => "Windows blocked remote input (the PC is locked)",
        _ => "Windows blocked remote input (the lock screen or a UAC prompt has focus)",
    }
}

/// Looks at the real system: the window in front, the input desktop and the lock state.
#[derive(Default)]
pub(crate) struct SystemLook {
    foreground: ForegroundWatch,
}

impl SystemLook {
    pub(crate) fn look(&mut self) -> SystemView {
        SystemView {
            outranked: self
                .foreground
                .outranks(foreground_window(), window_outranks_synk),
            desktop: input_desktop(),
            locked: session_locked(),
        }
    }
}

/// Which desktop receives input. A desktop Synk is not allowed to open is a secure one.
pub(crate) fn input_desktop() -> InputDesktop {
    // SAFETY: a plain call; a null handle is handled below.
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        // SAFETY: reads the calling thread's last error.
        return if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            InputDesktop::Secure
        } else {
            InputDesktop::Unknown
        };
    }
    let mut name = [0u16; 64];
    let mut needed = 0u32;
    // SAFETY: the pointer and byte size describe `name`; `needed` is a valid out-pointer.
    let named = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name).try_into().unwrap_or(0),
            &raw mut needed,
        )
    } != 0;
    // SAFETY: `desktop` was opened above and is closed once.
    unsafe { CloseDesktop(desktop) };
    if !named {
        return InputDesktop::Unknown;
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    if String::from_utf16_lossy(&name[..len]).eq_ignore_ascii_case("Default") {
        InputDesktop::User
    } else {
        InputDesktop::Secure
    }
}

/// Whether this session is locked (`WTSINFOEX_LEVEL1_W.SessionFlags`); `None` when not known.
pub(crate) fn session_locked() -> Option<bool> {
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

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOPS: [InputDesktop; 3] = [
        InputDesktop::User,
        InputDesktop::Secure,
        InputDesktop::Unknown,
    ];
    const LOCK_STATES: [Option<bool>; 3] = [Some(false), Some(true), None];

    /// What the documentation of `input_block` says each combination means.
    fn documented(
        refused: bool,
        outranked: bool,
        desktop: InputDesktop,
        locked: Option<bool>,
    ) -> u8 {
        if locked == Some(true) {
            if refused {
                3
            } else {
                0
            }
        } else if desktop == InputDesktop::Secure {
            2
        } else if outranked {
            1
        } else if refused {
            2
        } else {
            0
        }
    }

    /// P4: every combination of (detector A, window above Synk in front, input desktop, lock
    /// state, input flowing) gives the documented value for a fresh episode.
    #[test]
    fn every_combination_maps_to_its_documented_value() {
        let mut rows = 0;
        for refused in [false, true] {
            for outranked in [false, true] {
                for desktop in DESKTOPS {
                    for locked in LOCK_STATES {
                        for flowing in [false, true] {
                            let view = SystemView {
                                outranked,
                                desktop,
                                locked,
                            };
                            let cause = block_cause(refused, view);
                            let mut episode = BlockEpisode::default();
                            let started = episode.update(cause, flowing);
                            let want = if flowing {
                                documented(refused, outranked, desktop, locked)
                            } else {
                                0
                            };
                            assert_eq!(
                                episode.value(),
                                want,
                                "{refused} {outranked} {desktop:?} {locked:?} {flowing}"
                            );
                            assert_eq!(started, (want != 0).then_some(want));
                            rows += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(rows, 72);
    }

    /// P4: one start per episode however long it lasts and however its cause changes; back to 0
    /// on the first look after the cause ends, with no input arriving.
    #[test]
    fn an_episode_starts_once_and_ends_with_its_cause() {
        let mut episode = BlockEpisode::default();
        assert_eq!(
            episode.update(ADMIN_WINDOW, false),
            None,
            "no input, no episode"
        );
        assert_eq!(episode.value(), 0);
        assert_eq!(episode.update(ADMIN_WINDOW, true), Some(ADMIN_WINDOW));
        assert_eq!(episode.update(ADMIN_WINDOW, true), None);
        assert_eq!(episode.update(UAC_PROMPT, true), None, "same episode");
        assert_eq!(episode.value(), UAC_PROMPT);
        assert_eq!(episode.update(UAC_PROMPT, false), None);
        assert_eq!(episode.value(), UAC_PROMPT, "lasts while the cause does");
        assert_eq!(episode.update(FLOWS, false), None);
        assert_eq!(episode.value(), 0, "ends with the cause, no input needed");
        assert_eq!(episode.update(LOCKED, true), Some(LOCKED), "a new episode");
        episode.reset();
        assert_eq!(episode.value(), 0);
    }

    #[test]
    fn each_value_has_the_contracts_notification() {
        assert_eq!(
            notification(1),
            "Windows is blocking Synk: an administrator window is in front."
        );
        assert_eq!(
            notification(2),
            "Windows is blocking Synk: a UAC prompt is up."
        );
        assert_eq!(
            notification(3),
            "Windows is blocking Synk: the PC is locked."
        );
    }

    /// The real look answers on the machine the tests run on, locked or not.
    #[test]
    #[ignore = "needs an interactive desktop"]
    fn the_system_look_answers() {
        let view = SystemLook::default().look();
        assert!(view.locked.is_some(), "Windows names the lock state");
        assert_ne!(view.desktop, InputDesktop::Unknown);
    }
}
