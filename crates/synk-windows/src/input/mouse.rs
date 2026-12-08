use std::mem::size_of;

use synk_core::protocol::MouseButtonAction;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
};

pub fn send_relative_move(dx: i32, dy: i32) {
    dispatch_mouse(dx, dy, 0, MOUSEEVENTF_MOVE);
}

pub fn send_vertical_scroll(delta: i32) {
    dispatch_mouse(0, 0, delta as u32, MOUSEEVENTF_WHEEL);
}

pub fn send_horizontal_scroll(delta: i32) {
    dispatch_mouse(0, 0, delta as u32, MOUSEEVENTF_HWHEEL);
}

pub fn send_button(action: MouseButtonAction) {
    let flag = match action {
        MouseButtonAction::LeftDown => MOUSEEVENTF_LEFTDOWN,
        MouseButtonAction::LeftUp => MOUSEEVENTF_LEFTUP,
        MouseButtonAction::RightDown => MOUSEEVENTF_RIGHTDOWN,
        MouseButtonAction::RightUp => MOUSEEVENTF_RIGHTUP,
        MouseButtonAction::MiddleDown => MOUSEEVENTF_MIDDLEDOWN,
        MouseButtonAction::MiddleUp => MOUSEEVENTF_MIDDLEUP,
    };
    dispatch_mouse(0, 0, 0, flag);
}

fn dispatch_mouse(dx: i32, dy: i32, mouse_data: u32, flags: u32) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    unsafe {
        SendInput(1, &input, size_of::<INPUT>() as i32);
    }
}
