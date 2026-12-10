//! Windows single-instance enforcement: a named mutex decides who is first, a named event lets a
//! second launch ask the first to show its window.
//!
//! Prevents duplicate `synk-windows` daemons fighting over TCP/UDP ports (`41720-41722`).

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

const MUTEX_NAME: &str = "Local\\SynkWindowsDaemon_SingleInstance_v1";
const WAKE_EVENT_NAME: &str = "Local\\SynkShowMainWindow";

/// RAII owner of the session mutex and the wake event; released automatically when Synk exits.
pub(crate) struct SingleInstanceGuard {
    mutex: HANDLE,
    wake: HANDLE,
}

/// How a launch ended up: the first instance, or a later one.
enum Launch {
    First(SingleInstanceGuard),
    /// The mutex could not be created, and not because another process holds it.
    LockFailed,
    /// Another process holds the mutex. `signalled` is true only when a running Synk was woken: it
    /// listens on the wake event, which already existed. An older Synk that holds the mutex but never
    /// creates the event cannot be woken.
    AlreadyRunning {
        signalled: bool,
    },
}

impl SingleInstanceGuard {
    /// Claim the single-instance lock.
    ///
    /// When another Synk is already running this signals it to show its window (unless this launch is
    /// the silent `--minimized` autostart) and returns `None`. A dialog explains how to quit it when the
    /// running instance could not be woken, for example an older version.
    pub(crate) fn acquire_or_notify(start_minimized: bool) -> Option<Self> {
        match Self::acquire_named(MUTEX_NAME, WAKE_EVENT_NAME, !start_minimized) {
            Launch::First(guard) => Some(guard),
            Launch::AlreadyRunning { signalled } => {
                if !start_minimized && !signalled {
                    show_dialog(NO_ANSWER_TEXT);
                }
                None
            }
            Launch::LockFailed => {
                tracing::warn!("could not create the single-instance lock");
                if !start_minimized {
                    show_dialog(LOCK_FAILED_TEXT);
                }
                None
            }
        }
    }

    fn acquire_named(mutex_name: &str, event_name: &str, wake_existing: bool) -> Launch {
        let event_name = to_wide_null(event_name);
        let mutex_name = to_wide_null(mutex_name);
        // Event first: a second instance that finds the mutex then always finds the event too.
        // SAFETY: the name is a NUL-terminated UTF-16 string that outlives the call; the attributes are null.
        let wake = unsafe { CreateEventW(null(), 0, 0, event_name.as_ptr()) };
        // SAFETY: reads the calling thread's last error; nothing ran between it and `CreateEventW`.
        let event_existed = !wake.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        // SAFETY: as for `CreateEventW` above.
        let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
        // SAFETY: reads the calling thread's last error, set by `CreateMutexW`.
        let last_error = unsafe { GetLastError() };

        let already_running = last_error == ERROR_ALREADY_EXISTS
            || (mutex.is_null() && last_error == ERROR_ACCESS_DENIED);
        if already_running {
            // Only an event that already existed has a listener behind it.
            let signalled = wake_existing
                && event_existed
                // SAFETY: `event_existed` implies `wake` is a live event handle owned by this function.
                && unsafe { SetEvent(wake) } != 0;
            close(mutex);
            close(wake);
            return Launch::AlreadyRunning { signalled };
        }
        if mutex.is_null() {
            close(wake);
            return Launch::LockFailed;
        }
        Launch::First(Self { mutex, wake })
    }

    /// Raw wake-event handle for [`spawn_wake_listener`]; `0` when the event could not be created.
    pub(crate) fn wake_event(&self) -> usize {
        self.wake as usize
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        close(self.mutex);
        close(self.wake);
    }
}

/// Run `on_wake` on a small thread each time a second launch signals `event` (from
/// [`SingleInstanceGuard::wake_event`]). The thread ends when the event handle is closed or fails.
pub(crate) fn spawn_wake_listener(event: usize, on_wake: impl Fn() + Send + 'static) {
    if event == 0 {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("synk-wake-listener".to_string())
        .spawn(move || {
            // SAFETY: `event` is the wake-event handle from `SingleInstanceGuard::wake_event`; waiting on a handle that was closed only fails, which ends the loop.
            while unsafe { WaitForSingleObject(event as HANDLE, INFINITE) } == WAIT_OBJECT_0 {
                on_wake();
            }
        });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "could not start the second-launch listener");
    }
}

fn close(handle: HANDLE) {
    if !handle.is_null() {
        // SAFETY: `handle` is non-null and every caller owns it and does not use it after this call.
        unsafe {
            CloseHandle(handle);
        }
    }
}

const NO_ANSWER_TEXT: &str = "Synk is already running, but it did not answer. An older version may still be running.\n\n\
     To quit it, find the Synk icon in the system tray (bottom-right corner; it may be under the ^ arrow), right-click it and choose Quit. Then start Synk again.";
const LOCK_FAILED_TEXT: &str =
    "Synk could not start: Windows refused to create its single-instance lock.\n\n\
     Check the Synk log for details, then start Synk again.";

fn show_dialog(text: &str) {
    let title = to_wide_null("Synk");
    let body = to_wide_null(text);
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call; there is no owner window.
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

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Names unique to this test run, so a real running Synk is never touched.
    fn names(tag: &str) -> (String, String) {
        let pid = std::process::id();
        (
            format!("Local\\SynkTest_{tag}_{pid}_mutex"),
            format!("Local\\SynkTest_{tag}_{pid}_event"),
        )
    }

    fn first(launch: Launch) -> SingleInstanceGuard {
        match launch {
            Launch::First(guard) => guard,
            Launch::AlreadyRunning { .. } | Launch::LockFailed => {
                panic!("expected to be the first instance")
            }
        }
    }

    fn signalled(launch: &Launch) -> bool {
        match *launch {
            Launch::AlreadyRunning { signalled } => signalled,
            Launch::First(_) | Launch::LockFailed => {
                panic!("expected another instance to be running")
            }
        }
    }

    #[test]
    fn second_launch_signals_the_first_and_does_not_start() {
        let (mutex, event) = names("wake");
        let first = first(SingleInstanceGuard::acquire_named(&mutex, &event, true));

        let (tx, rx) = mpsc::channel();
        spawn_wake_listener(first.wake_event(), move || {
            let _ = tx.send(());
        });

        assert!(signalled(&SingleInstanceGuard::acquire_named(
            &mutex, &event, true
        )));
        rx.recv_timeout(Duration::from_secs(2))
            .expect("first instance must be woken");
    }

    #[test]
    fn silent_autostart_launch_does_not_wake_the_first_instance() {
        let (mutex, event) = names("silent");
        let first = first(SingleInstanceGuard::acquire_named(&mutex, &event, true));

        let (tx, rx) = mpsc::channel();
        spawn_wake_listener(first.wake_event(), move || {
            let _ = tx.send(());
        });

        assert!(!signalled(&SingleInstanceGuard::acquire_named(
            &mutex, &event, false
        )));
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "no wake expected"
        );
    }

    #[test]
    fn a_mutex_holder_that_never_listens_is_not_counted_as_woken() {
        let (mutex, event) = names("old");
        // What an older Synk does: it holds the mutex and never creates the wake event.
        // SAFETY: the name is a NUL-terminated UTF-16 string that outlives the call; the attributes are null.
        let old_mutex = unsafe { CreateMutexW(null(), 0, to_wide_null(&mutex).as_ptr()) };
        assert!(!old_mutex.is_null());

        assert!(
            !signalled(&SingleInstanceGuard::acquire_named(&mutex, &event, true)),
            "the launch must tell the user instead of exiting silently"
        );
        close(old_mutex);
    }

    #[test]
    fn a_name_taken_by_another_kind_of_object_is_a_lock_failure_not_a_running_instance() {
        let (mutex, event) = names("clash");
        // SAFETY: the name is a NUL-terminated UTF-16 string that outlives the call; the attributes are null.
        let squatter = unsafe { CreateEventW(null(), 0, 0, to_wide_null(&mutex).as_ptr()) };
        assert!(!squatter.is_null());

        assert!(matches!(
            SingleInstanceGuard::acquire_named(&mutex, &event, true),
            Launch::LockFailed
        ));
        close(squatter);
    }

    #[test]
    fn mutex_is_released_when_the_guard_drops() {
        let (mutex, event) = names("drop");
        drop(first(SingleInstanceGuard::acquire_named(
            &mutex, &event, false,
        )));
        let _again = first(SingleInstanceGuard::acquire_named(&mutex, &event, false));
    }
}
