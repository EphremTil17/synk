//! Safe Windows `SendInput` micro-benchmark hook.
//!
//! Injects a real `(dx=0, dy=0)` relative mouse movement event so the full
//! Windows kernel input pipeline is exercised without moving the user's cursor.

#[cfg(windows)]
pub fn inject_zero_delta_mouse() -> bool {
    use std::mem::size_of;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };

    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let inserted = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    inserted == 1
}

#[cfg(not(windows))]
pub fn inject_zero_delta_mouse() -> bool {
    true
}
