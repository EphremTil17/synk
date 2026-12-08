//! Windows native input injection branch (`SendInput`).

pub mod keyboard;
pub mod mouse;

use synk_core::protocol::{InputDatagram, KeyEventFrame, MouseButtonFrame};

/// Stateful Win32 input injector that preserves sub-pixel precision across sensitivity scaling.
#[derive(Debug, Default)]
pub struct WindowsInputInjector {
    rem_x: f32,
    rem_y: f32,
}

impl WindowsInputInjector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply a real-time UDP pointer delta and/or scroll packet.
    pub fn apply_datagram(&mut self, pkt: &InputDatagram, sensitivity: f32) {
        if pkt.dx != 0 || pkt.dy != 0 {
            let scaled_x = (pkt.dx as f32) * sensitivity + self.rem_x;
            let scaled_y = (pkt.dy as f32) * sensitivity + self.rem_y;

            let move_x = scaled_x.trunc() as i32;
            let move_y = scaled_y.trunc() as i32;

            self.rem_x = scaled_x - (move_x as f32);
            self.rem_y = scaled_y - (move_y as f32);

            if move_x != 0 || move_y != 0 {
                mouse::send_relative_move(move_x, move_y);
            }
        }

        if pkt.scroll_y != 0 {
            mouse::send_vertical_scroll(i32::from(pkt.scroll_y));
        }
        if pkt.scroll_x != 0 {
            mouse::send_horizontal_scroll(i32::from(pkt.scroll_x));
        }
    }

    /// Apply a reliable TCP mouse click/release event.
    pub fn apply_button(&self, frame: &MouseButtonFrame) {
        mouse::send_button(frame.action);
    }

    /// Apply a reliable TCP keyboard event (Unicode text or Win32 virtual key).
    pub fn apply_key(&self, frame: &KeyEventFrame) {
        if !frame.text.is_empty() {
            keyboard::send_unicode_text(&frame.text);
        } else if frame.virtual_key != 0 {
            keyboard::send_virtual_key(frame.virtual_key, frame.is_down);
        }
    }
}
