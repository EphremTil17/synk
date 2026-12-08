use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::thread;

use tokio::sync::mpsc;
use tracing::{debug, error};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
    TranslateMessage, HWND_MESSAGE, MSG, WM_CLIPBOARDUPDATE, WNDCLASSW,
};

static NOTIFY_TX: OnceLock<mpsc::UnboundedSender<()>> = OnceLock::new();

/// Spawn a zero-polling hidden Win32 message-only window that fires whenever Windows clipboard changes.
pub fn spawn_clipboard_listener() -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = NOTIFY_TX.set(tx);

    thread::Builder::new()
        .name("synk-clipboard-monitor".to_string())
        .spawn(run_message_loop)
        .expect("failed to spawn Windows clipboard listener thread");

    rx
}

fn run_message_loop() {
    let class_name: Vec<u16> = "SynkClipboardWatcher\0".encode_utf16().collect();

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
            lpszClassName: class_name.as_ptr(),
        };

        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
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
            error!("failed to create hidden clipboard watcher window");
            return;
        }

        if AddClipboardFormatListener(hwnd) == 0 {
            error!("AddClipboardFormatListener failed");
            return;
        }

        debug!("Win32 WM_CLIPBOARDUPDATE listener active");

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        RemoveClipboardFormatListener(hwnd);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        if let Some(tx) = NOTIFY_TX.get() {
            let _ = tx.send(());
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
