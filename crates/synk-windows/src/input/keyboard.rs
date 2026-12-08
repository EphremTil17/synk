use std::mem::size_of;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
};

/// Inject an arbitrary UTF-8 string using Win32 `KEYEVENTF_UNICODE` key down/up pairs.
pub fn send_unicode_text(text: &str) {
    let mut events = Vec::with_capacity(text.len() * 2);

    for code_unit in text.encode_utf16() {
        events.push(make_key_input(0, code_unit, KEYEVENTF_UNICODE));
        events.push(make_key_input(
            0,
            code_unit,
            KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
        ));
    }

    if !events.is_empty() {
        unsafe {
            SendInput(
                events.len() as u32,
                events.as_ptr(),
                size_of::<INPUT>() as i32,
            );
        }
    }
}

/// Inject a Win32 virtual key press or release (e.g., Backspace=0x08, Enter=0x0D).
pub fn send_virtual_key(vk: u16, is_down: bool) {
    let flags = if is_down { 0 } else { KEYEVENTF_KEYUP };
    let input = make_key_input(vk, 0, flags);
    unsafe {
        SendInput(1, &input, size_of::<INPUT>() as i32);
    }
}

fn make_key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
