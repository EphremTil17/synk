//! What goes over the pipe: input events and nothing else.
//!
//! A frame is a count of 1..=[`MAX_RECORDS`] as a little-endian `u16`, then that many records of
//! [`RECORD_LEN`] bytes: `kind u8, flags u8, code u16, a i32, b i32`. Every field a kind does not
//! use must be 0. The answer to a frame is the number of its events Windows accepted, a `u16`.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
};

pub const RECORD_LEN: usize = 12;

/// The most events one frame holds; a longer batch goes as several frames.
pub const MAX_RECORDS: usize = 64;

/// The bytes of the count before the records.
pub const HEAD_LEN: usize = 2;

pub const MAX_FRAME: usize = HEAD_LEN + MAX_RECORDS * RECORD_LEN;

const KIND_MOVE: u8 = 1;
const KIND_WHEEL: u8 = 2;
const KIND_HWHEEL: u8 = 3;
const KIND_BUTTON: u8 = 4;
const KIND_UNICODE: u8 = 5;
const KIND_KEY: u8 = 6;

const FLAG_UP: u8 = 1;
const FLAG_EXTENDED: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    const ALL: [Self; 3] = [Self::Left, Self::Right, Self::Middle];

    const fn code(self) -> u16 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 3,
        }
    }

    const fn mouse_flag(self, up: bool) -> u32 {
        match (self, up) {
            (Self::Left, false) => MOUSEEVENTF_LEFTDOWN,
            (Self::Left, true) => MOUSEEVENTF_LEFTUP,
            (Self::Right, false) => MOUSEEVENTF_RIGHTDOWN,
            (Self::Right, true) => MOUSEEVENTF_RIGHTUP,
            (Self::Middle, false) => MOUSEEVENTF_MIDDLEDOWN,
            (Self::Middle, true) => MOUSEEVENTF_MIDDLEUP,
        }
    }
}

/// One input event the pipe can carry: everything Synk's input path produces, and no more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Relative pointer motion.
    Move {
        dx: i32,
        dy: i32,
    },
    /// Vertical wheel.
    Wheel(i32),
    /// Horizontal wheel.
    HWheel(i32),
    Button {
        button: Button,
        up: bool,
    },
    /// One UTF-16 unit of typed text.
    Unicode {
        unit: u16,
        up: bool,
    },
    /// A virtual key; never 0.
    Key {
        vk: u8,
        scan: u8,
        extended: bool,
        up: bool,
    },
}

impl Event {
    /// The event `input` stands for; `None` when the pipe cannot carry it exactly.
    pub fn from_input(input: &INPUT) -> Option<Self> {
        match input.r#type {
            // SAFETY: the `type` field says that `mi` is the initialised member.
            INPUT_MOUSE => Self::from_mouse(unsafe { &input.Anonymous.mi }),
            // SAFETY: as above, for `ki`.
            INPUT_KEYBOARD => Self::from_keyboard(unsafe { &input.Anonymous.ki }),
            _ => None,
        }
    }

    fn from_mouse(mi: &MOUSEINPUT) -> Option<Self> {
        if mi.time != 0 || mi.dwExtraInfo != 0 {
            return None;
        }
        if mi.dwFlags == MOUSEEVENTF_MOVE {
            return (mi.mouseData == 0).then_some(Self::Move {
                dx: mi.dx,
                dy: mi.dy,
            });
        }
        if mi.dx != 0 || mi.dy != 0 {
            return None;
        }
        let delta = mi.mouseData.cast_signed();
        match mi.dwFlags {
            MOUSEEVENTF_WHEEL => Some(Self::Wheel(delta)),
            MOUSEEVENTF_HWHEEL => Some(Self::HWheel(delta)),
            flags if delta == 0 => Button::ALL.into_iter().find_map(|button| {
                [false, true]
                    .into_iter()
                    .find(|&up| flags == button.mouse_flag(up))
                    .map(|up| Self::Button { button, up })
            }),
            _ => None,
        }
    }

    fn from_keyboard(ki: &KEYBDINPUT) -> Option<Self> {
        if ki.time != 0 || ki.dwExtraInfo != 0 {
            return None;
        }
        let up = ki.dwFlags & KEYEVENTF_KEYUP != 0;
        let flags = ki.dwFlags & !KEYEVENTF_KEYUP;
        if flags == KEYEVENTF_UNICODE {
            return (ki.wVk == 0).then_some(Self::Unicode { unit: ki.wScan, up });
        }
        if flags & !KEYEVENTF_EXTENDEDKEY != 0 {
            return None;
        }
        Some(Self::Key {
            vk: u8::try_from(ki.wVk).ok().filter(|&vk| vk != 0)?,
            scan: u8::try_from(ki.wScan).ok()?,
            extended: flags != 0,
            up,
        })
    }

    /// True when this lets a button or key go.
    pub(crate) const fn is_release(self) -> bool {
        match self {
            Self::Button { up, .. } | Self::Unicode { up, .. } | Self::Key { up, .. } => up,
            Self::Move { .. } | Self::Wheel(_) | Self::HWheel(_) => false,
        }
    }

    /// True when this presses a button or key.
    pub(crate) const fn is_press(self) -> bool {
        match self {
            Self::Button { up, .. } | Self::Unicode { up, .. } | Self::Key { up, .. } => !up,
            Self::Move { .. } | Self::Wheel(_) | Self::HWheel(_) => false,
        }
    }

    /// True when both act on the same button or key, whichever way. A key is its virtual-key code:
    /// the scan code follows the keyboard layout, which may change while it is held.
    pub(crate) fn same_target(self, other: Self) -> bool {
        match (self, other) {
            (Self::Button { button: a, .. }, Self::Button { button: b, .. }) => a == b,
            (Self::Unicode { unit: a, .. }, Self::Unicode { unit: b, .. }) => a == b,
            (Self::Key { vk: a, .. }, Self::Key { vk: b, .. }) => a == b,
            _ => false,
        }
    }

    /// The release of this press; anything that holds nothing stays as it is.
    pub(crate) const fn released(mut self) -> Self {
        match &mut self {
            Self::Button { up, .. } | Self::Unicode { up, .. } | Self::Key { up, .. } => *up = true,
            Self::Move { .. } | Self::Wheel(_) | Self::HWheel(_) => {}
        }
        self
    }

    /// The `INPUT` for `SendInput`, built field by field: nothing in it comes from the other side
    /// but the values of this event.
    pub fn to_input(self) -> INPUT {
        match self {
            Self::Move { dx, dy } => mouse(dx, dy, 0, MOUSEEVENTF_MOVE),
            Self::Wheel(delta) => mouse(0, 0, delta, MOUSEEVENTF_WHEEL),
            Self::HWheel(delta) => mouse(0, 0, delta, MOUSEEVENTF_HWHEEL),
            Self::Button { button, up } => mouse(0, 0, 0, button.mouse_flag(up)),
            Self::Unicode { unit, up } => keyboard(0, unit, KEYEVENTF_UNICODE | key_up(up)),
            Self::Key {
                vk,
                scan,
                extended,
                up,
            } => {
                let extended = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
                keyboard(u16::from(vk), u16::from(scan), extended | key_up(up))
            }
        }
    }

    pub fn encode(self) -> [u8; RECORD_LEN] {
        let up_flag = |up| if up { FLAG_UP } else { 0 };
        let (kind, flags, code, a, b) = match self {
            Self::Move { dx, dy } => (KIND_MOVE, 0, 0, dx, dy),
            Self::Wheel(delta) => (KIND_WHEEL, 0, 0, delta, 0),
            Self::HWheel(delta) => (KIND_HWHEEL, 0, 0, delta, 0),
            Self::Button { button, up } => (KIND_BUTTON, up_flag(up), button.code(), 0, 0),
            Self::Unicode { unit, up } => (KIND_UNICODE, up_flag(up), unit, 0, 0),
            Self::Key {
                vk,
                scan,
                extended,
                up,
            } => {
                let extended = if extended { FLAG_EXTENDED } else { 0 };
                let flags = up_flag(up) | extended;
                (KIND_KEY, flags, u16::from(vk), i32::from(scan), 0)
            }
        };
        let ([c0, c1], [a0, a1, a2, a3]) = (code.to_le_bytes(), a.to_le_bytes());
        let [b0, b1, b2, b3] = b.to_le_bytes();
        [kind, flags, c0, c1, a0, a1, a2, a3, b0, b1, b2, b3]
    }

    /// The event in one record; `None` for anything that [`Event::encode`] does not write.
    pub fn decode(record: &[u8; RECORD_LEN]) -> Option<Self> {
        let [kind, flags, c0, c1, a0, a1, a2, a3, b0, b1, b2, b3] = *record;
        let code = u16::from_le_bytes([c0, c1]);
        let a = i32::from_le_bytes([a0, a1, a2, a3]);
        let b = i32::from_le_bytes([b0, b1, b2, b3]);
        let up = flags & FLAG_UP != 0;
        let event = match kind {
            KIND_MOVE => Self::Move { dx: a, dy: b },
            KIND_WHEEL => Self::Wheel(a),
            KIND_HWHEEL => Self::HWheel(a),
            KIND_BUTTON => Self::Button {
                button: Button::ALL
                    .into_iter()
                    .find(|button| button.code() == code)?,
                up,
            },
            KIND_UNICODE => Self::Unicode { unit: code, up },
            KIND_KEY => Self::Key {
                vk: u8::try_from(code).ok().filter(|&vk| vk != 0)?,
                scan: u8::try_from(a).ok()?,
                extended: flags & FLAG_EXTENDED != 0,
                up,
            },
            _ => return None,
        };
        // Whatever the kind does not use was dropped above, so a record that is not the event's
        // own encoding had something in it.
        (event.encode() == *record).then_some(event)
    }
}

/// Write `inputs` into `frame` and return the frame's length in bytes; `None` when there are none
/// or more than [`MAX_RECORDS`], or the pipe cannot carry one of them.
pub fn encode_frame(inputs: &[INPUT], frame: &mut [u8; MAX_FRAME]) -> Option<usize> {
    if inputs.is_empty() || inputs.len() > MAX_RECORDS {
        return None;
    }
    let (head, records) = frame.split_at_mut(HEAD_LEN);
    head.copy_from_slice(&u16::try_from(inputs.len()).ok()?.to_le_bytes());
    for (input, record) in inputs.iter().zip(records.as_chunks_mut::<RECORD_LEN>().0) {
        *record = Event::from_input(input)?.encode();
    }
    Some(HEAD_LEN + inputs.len() * RECORD_LEN)
}

/// The number of records after this frame head; `None` when it is not one a frame may have.
pub fn record_count(head: [u8; HEAD_LEN]) -> Option<usize> {
    let count = usize::from(u16::from_le_bytes(head));
    (1..=MAX_RECORDS).contains(&count).then_some(count)
}

const fn key_up(up: bool) -> u32 {
    if up {
        KEYEVENTF_KEYUP
    } else {
        0
    }
}

const fn mouse(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data.cast_unsigned(),
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

const fn keyboard(vk: u16, scan: u16, flags: u32) -> INPUT {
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

#[cfg(test)]
mod tests {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT_HARDWARE, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_XDOWN,
    };

    use super::*;

    /// Every kind, with the edges of every field it uses.
    fn events() -> Vec<Event> {
        let mut all = Vec::new();
        let edges = [i32::MIN, -120, -1, 0, 1, 120, i32::MAX];
        for a in edges {
            all.extend([Event::Wheel(a), Event::HWheel(a)]);
            all.extend(edges.map(|b| Event::Move { dx: a, dy: b }));
        }
        for up in [false, true] {
            all.extend(Button::ALL.map(|button| Event::Button { button, up }));
            all.extend([0, 1, 0x41, 0xD83D, u16::MAX].map(|unit| Event::Unicode { unit, up }));
            for vk in 1..=255 {
                for scan in [0, 1, 0x45, 255] {
                    all.extend([false, true].map(|extended| Event::Key {
                        vk,
                        scan,
                        extended,
                        up,
                    }));
                }
            }
        }
        all
    }

    fn record(kind: u8, flags: u8, code: u16, a: i32, b: i32) -> [u8; RECORD_LEN] {
        let mut out = [0; RECORD_LEN];
        out[0] = kind;
        out[1] = flags;
        out[2..4].copy_from_slice(&code.to_le_bytes());
        out[4..8].copy_from_slice(&a.to_le_bytes());
        out[8..].copy_from_slice(&b.to_le_bytes());
        out
    }

    #[test]
    fn every_kind_survives_the_record_and_the_input() {
        for event in events() {
            assert_eq!(Event::decode(&event.encode()), Some(event));
            assert_eq!(Event::from_input(&event.to_input()), Some(event));
        }
    }

    /// The bytes themselves: both ends change together, so a round trip alone would not notice.
    #[test]
    fn records_have_the_documented_bytes() {
        let up_left = Event::Button {
            button: Button::Left,
            up: true,
        };
        let key = Event::Key {
            vk: 0x25,
            scan: 0x4B,
            extended: true,
            up: true,
        };
        for (event, bytes) in [
            (Event::Move { dx: 1, dy: -2 }, record(1, 0, 0, 1, -2)),
            (Event::Wheel(-120), record(2, 0, 0, -120, 0)),
            (Event::HWheel(120), record(3, 0, 0, 120, 0)),
            (up_left, record(4, 1, 1, 0, 0)),
            (
                Event::Unicode {
                    unit: 0x20AC,
                    up: false,
                },
                record(5, 0, 0x20AC, 0, 0),
            ),
            (key, record(6, 3, 0x25, 0x4B, 0)),
        ] {
            assert_eq!(event.encode(), bytes, "{event:?}");
        }
    }

    #[test]
    fn invalid_records_are_refused() {
        for (why, bytes) in [
            ("kind 0", record(0, 0, 0, 0, 0)),
            ("kind 7", record(7, 0, 0, 0, 0)),
            ("move with flags", record(1, 1, 0, 1, 1)),
            ("move with a code", record(1, 0, 1, 1, 1)),
            ("wheel with flags", record(2, 1, 0, 120, 0)),
            ("wheel with a code", record(2, 0, 1, 120, 0)),
            ("wheel with b", record(2, 0, 0, 120, 1)),
            ("hwheel with flags", record(3, 2, 0, 120, 0)),
            ("hwheel with a code", record(3, 0, 1, 120, 0)),
            ("hwheel with b", record(3, 0, 0, 120, 1)),
            ("button 0", record(4, 0, 0, 0, 0)),
            ("button 4", record(4, 0, 4, 0, 0)),
            ("button with the extended flag", record(4, 2, 1, 0, 0)),
            ("button with a", record(4, 0, 1, 1, 0)),
            ("button with b", record(4, 0, 1, 0, 1)),
            ("text with the extended flag", record(5, 2, 0x41, 0, 0)),
            ("text with a", record(5, 0, 0x41, 1, 0)),
            ("text with b", record(5, 0, 0x41, 0, 1)),
            ("key 0", record(6, 0, 0, 0, 0)),
            ("key 256", record(6, 0, 256, 0, 0)),
            ("key with an unknown flag", record(6, 4, 0x41, 0, 0)),
            ("scan code 256", record(6, 0, 0x41, 256, 0)),
            ("negative scan code", record(6, 0, 0x41, -1, 0)),
            ("key with b", record(6, 0, 0x41, 0x1E, 1)),
        ] {
            assert_eq!(Event::decode(&bytes), None, "{why}");
        }
    }

    #[test]
    fn a_frame_holds_1_to_64_records() {
        for (count, valid) in [
            (0u16, false),
            (1, true),
            (64, true),
            (65, false),
            (u16::MAX, false),
        ] {
            let got = record_count(count.to_le_bytes());
            assert_eq!(got, valid.then_some(usize::from(count)));
        }
        let mut frame = [0xEE; MAX_FRAME];
        assert_eq!(encode_frame(&[], &mut frame), None);
        let moves = |count| vec![Event::Move { dx: 3, dy: 4 }.to_input(); count];
        assert_eq!(encode_frame(&moves(65), &mut frame), None);
        assert_eq!(encode_frame(&moves(64), &mut frame), Some(MAX_FRAME));
        assert_eq!(encode_frame(&moves(2), &mut frame), Some(26));
        assert_eq!(frame[..2], [2, 0]);
        assert_eq!(frame[2..14], Event::Move { dx: 3, dy: 4 }.encode());
        assert_eq!(frame[14..26], Event::Move { dx: 3, dy: 4 }.encode());
    }

    #[test]
    fn an_input_the_pipe_cannot_carry_exactly_is_refused() {
        let time = |mut input: INPUT| {
            input.Anonymous.mi.time = 1;
            input
        };
        let extra = |mut input: INPUT| {
            input.Anonymous.ki.dwExtraInfo = 1;
            input
        };
        let mut hardware = mouse(0, 0, 0, MOUSEEVENTF_MOVE);
        hardware.r#type = INPUT_HARDWARE;
        for (why, input) in [
            ("hardware", hardware),
            (
                "absolute move",
                mouse(1, 1, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE),
            ),
            ("move with data", mouse(1, 1, 1, MOUSEEVENTF_MOVE)),
            ("x button", mouse(0, 0, 1, MOUSEEVENTF_XDOWN)),
            (
                "move and button in one",
                mouse(1, 0, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_LEFTDOWN),
            ),
            ("button with motion", mouse(1, 0, 0, MOUSEEVENTF_LEFTDOWN)),
            ("button with data", mouse(0, 0, 1, MOUSEEVENTF_LEFTDOWN)),
            ("wheel with motion", mouse(0, 1, 120, MOUSEEVENTF_WHEEL)),
            ("a mouse time", time(mouse(1, 1, 0, MOUSEEVENTF_MOVE))),
            ("key 0", keyboard(0, 0x1E, 0)),
            ("key 256", keyboard(256, 0x1E, 0)),
            ("scan code 256", keyboard(0x41, 256, 0)),
            ("scan code only", keyboard(0x41, 0x1E, KEYEVENTF_SCANCODE)),
            ("text with a key", keyboard(1, 0x41, KEYEVENTF_UNICODE)),
            ("extra info", extra(keyboard(0x41, 0x1E, 0))),
        ] {
            assert_eq!(Event::from_input(&input), None, "{why}");
            assert_eq!(encode_frame(&[input], &mut [0; MAX_FRAME]), None, "{why}");
        }
    }
}
