use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::thread;

use tokio::sync::Notify;
use tracing::{debug, error};
use windows_sys::w;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, RegisterClassW, SetWindowLongPtrW, GWLP_USERDATA, HWND_MESSAGE, MSG,
    WM_CLIPBOARDUPDATE, WNDCLASSW,
};

/// Spawn a zero-polling hidden Win32 message-only window that signals whenever the clipboard changes.
///
/// The returned `Notify` coalesces: any number of updates between two `notified().await` calls wake the
/// waiter once. If the window cannot be created the error is logged and the signal never fires.
#[expect(
    clippy::expect_used,
    reason = "a process that cannot spawn one thread is out of resources and nothing can recover"
)]
pub(crate) fn spawn_clipboard_listener() -> Arc<Notify> {
    let notify = Arc::new(Notify::new());
    let thread_notify = Arc::clone(&notify);
    thread::Builder::new()
        .name("synk-clipboard-monitor".to_string())
        .spawn(move || run_message_loop(thread_notify))
        .expect("failed to spawn Windows clipboard listener thread");
    notify
}

fn run_message_loop(notify: Arc<Notify>) {
    // SAFETY: every pointer handed to Win32 below is a live local or a null the API accepts, and the window is created and destroyed on this thread. `raw` comes from `Arc::into_raw` and is reclaimed exactly once, after the window is destroyed, so `window_proc` never sees it freed.
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: w!("SynkClipboardWatcher"),
        };
        if RegisterClassW(&raw const wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            error!(
                code = GetLastError(),
                "RegisterClassW failed for the clipboard watcher"
            );
            return;
        }

        let hwnd = CreateWindowExW(
            0,
            w!("SynkClipboardWatcher"),
            w!("SynkClipboardWatcher"),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            error!(
                code = GetLastError(),
                "failed to create hidden clipboard watcher window"
            );
            return;
        }

        // The window procedure borrows the Notify through GWLP_USERDATA; this thread owns the Arc
        // behind that pointer until the window is destroyed below.
        let raw = Arc::into_raw(notify);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);

        if AddClipboardFormatListener(hwnd) == 0 {
            error!(code = GetLastError(), "AddClipboardFormatListener failed");
        } else {
            debug!("Win32 WM_CLIPBOARDUPDATE listener active");
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&raw const msg);
            }
            RemoveClipboardFormatListener(hwnd);
        }

        DestroyWindow(hwnd);
        drop(Arc::from_raw(raw));
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows calls this with the window this thread created, whose `GWLP_USERDATA` is null or the `Arc<Notify>` pointer stored by `run_message_loop`, which stays alive until the window is destroyed.
    unsafe {
        if msg == WM_CLIPBOARDUPDATE {
            let notify = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Notify;
            if !notify.is_null() {
                (*notify).notify_one();
            }
            return 0;
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
