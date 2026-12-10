use std::sync::{Arc, Mutex};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, VK_DOWN, VK_RCONTROL,
};

use super::*;

const L: u8 = 1;
const R: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ev {
    Move(i32, i32),
    Down(u32),
    Up(u32),
    Wheel(i32),
    HWheel(i32),
    Key {
        vk: u16,
        up: bool,
        extended: bool,
        scan: u16,
    },
    Unicode {
        unit: u16,
        up: bool,
    },
}

const LEFT: u32 = MOUSEEVENTF_LEFTDOWN;
const RIGHT: u32 = MOUSEEVENTF_RIGHTDOWN;
const MIDDLE: u32 = MOUSEEVENTF_MIDDLEDOWN;

#[expect(
    clippy::cast_possible_wrap,
    reason = "mouseData holds the signed wheel delta as two's-complement bits"
)]
const fn wheel_delta(data: u32) -> i32 {
    data as i32
}

fn decode(input: &INPUT) -> Ev {
    // SAFETY: the `type` field tells which union member was initialised.
    unsafe {
        if input.r#type == INPUT_KEYBOARD {
            let ki = input.Anonymous.ki;
            if ki.dwFlags & KEYEVENTF_UNICODE != 0 {
                return Ev::Unicode {
                    unit: ki.wScan,
                    up: ki.dwFlags & KEYEVENTF_KEYUP != 0,
                };
            }
            return Ev::Key {
                vk: ki.wVk,
                up: ki.dwFlags & KEYEVENTF_KEYUP != 0,
                extended: ki.dwFlags & KEYEVENTF_EXTENDEDKEY != 0,
                scan: ki.wScan,
            };
        }
        let mi = input.Anonymous.mi;
        match mi.dwFlags {
            MOUSEEVENTF_MOVE => Ev::Move(mi.dx, mi.dy),
            MOUSEEVENTF_WHEEL => Ev::Wheel(wheel_delta(mi.mouseData)),
            MOUSEEVENTF_HWHEEL => Ev::HWheel(wheel_delta(mi.mouseData)),
            MOUSEEVENTF_LEFTDOWN | MOUSEEVENTF_RIGHTDOWN | MOUSEEVENTF_MIDDLEDOWN => {
                Ev::Down(mi.dwFlags)
            }
            MOUSEEVENTF_LEFTUP => Ev::Up(LEFT),
            MOUSEEVENTF_RIGHTUP => Ev::Up(RIGHT),
            MOUSEEVENTF_MIDDLEUP => Ev::Up(MIDDLE),
            other => panic!("unexpected mouse flags {other:#x}"),
        }
    }
}

#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<Vec<Ev>>>>,
    refuse: Arc<Mutex<bool>>,
}

impl InputSink for Recorder {
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        self.calls
            .lock()
            .unwrap()
            .push(inputs.iter().map(decode).collect());
        if *self.refuse.lock().unwrap() {
            0
        } else {
            u32::try_from(inputs.len()).unwrap()
        }
    }
}

impl Recorder {
    fn take(&self) -> Vec<Vec<Ev>> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn flat(&self) -> Vec<Ev> {
        self.take().into_iter().flatten().collect()
    }
}

fn processor() -> (HostInputProcessor, Recorder) {
    let rec = Recorder::default();
    (HostInputProcessor::new(Box::new(rec.clone())), rec)
}

fn state(buttons: u8, press: [u8; 3]) -> InputState {
    InputState {
        buttons,
        press,
        ..Default::default()
    }
}

/// Apply one packet and flush it, like the input thread does for a batch of one.
fn feed(p: &mut HostInputProcessor, seq: u64, pkt: &InputState) {
    p.apply(seq, pkt, 1.0, true);
    p.flush();
}

#[test]
fn click_with_the_first_packet_lost_still_clicks_once() {
    let (mut p, rec) = processor();
    // seq 1 (down, press 1) never arrives; the repeat and the release do.
    feed(&mut p, 2, &state(L, [1, 0, 0]));
    feed(&mut p, 3, &state(L, [1, 0, 0]));
    feed(&mut p, 4, &state(0, [1, 0, 0]));
    assert_eq!(rec.flat(), [Ev::Down(LEFT), Ev::Up(LEFT)]);
}

#[test]
fn click_with_every_repeat_delivered_is_exactly_one_click() {
    let (mut p, rec) = processor();
    for (seq, pkt) in [
        (1, state(L, [1, 0, 0])),
        (2, state(L, [1, 0, 0])),
        (3, state(L, [1, 0, 0])),
        (4, state(0, [1, 0, 0])),
        (5, state(0, [1, 0, 0])),
    ] {
        feed(&mut p, seq, &pkt);
    }
    assert_eq!(rec.flat(), [Ev::Down(LEFT), Ev::Up(LEFT)]);
}

#[test]
fn a_press_and_release_inside_one_packet_still_clicks() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(0, [1, 0, 0]));
    assert_eq!(rec.flat(), [Ev::Down(LEFT), Ev::Up(LEFT)]);
}

#[test]
fn double_click_folded_into_one_packet_emits_both_clicks() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(0, [2, 0, 0]));
    assert_eq!(
        rec.flat(),
        [Ev::Down(LEFT), Ev::Up(LEFT), Ev::Down(LEFT), Ev::Up(LEFT)]
    );
}

#[test]
fn drag_is_down_then_moves_then_up() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    for seq in 2..5 {
        let pkt = InputState {
            dx: 16,
            dy: 8,
            ..state(L, [1, 0, 0])
        };
        p.apply(seq, &pkt, 1.0, true);
        p.flush();
    }
    feed(&mut p, 5, &state(0, [1, 0, 0]));
    let events = rec.flat();
    assert_eq!(events.first(), Some(&Ev::Down(LEFT)));
    assert_eq!(events.last(), Some(&Ev::Up(LEFT)));
    assert_eq!(
        events.iter().filter(|e| matches!(e, Ev::Move(..))).count(),
        3
    );
    assert_eq!(
        events.iter().filter(|e| matches!(e, Ev::Down(_))).count(),
        1
    );
    assert_eq!(events.iter().filter(|e| matches!(e, Ev::Up(_))).count(), 1);
}

#[test]
fn press_counter_wraps_from_255_to_0() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(0, [255, 0, 0]));
    rec.take();
    feed(&mut p, 2, &state(0, [0, 0, 0]));
    assert_eq!(rec.flat(), [Ev::Down(LEFT), Ev::Up(LEFT)]);
}

#[test]
fn a_reordered_older_packet_adds_motion_but_no_button_edge() {
    let (mut p, rec) = processor();
    feed(&mut p, 5, &state(0, [0, 0, 0]));
    // Seq 4 arrives late carrying a press and some motion.
    let late = InputState {
        dx: 8,
        ..state(L, [1, 0, 0])
    };
    p.apply(4, &late, 1.0, true);
    p.flush();
    assert_eq!(rec.flat(), [Ev::Move(2, 0)]);
    // The newer state still wins when its next packet shows the press.
    feed(&mut p, 6, &state(L, [1, 0, 0]));
    assert_eq!(rec.flat(), [Ev::Down(LEFT)]);
}

#[test]
fn a_press_counter_jump_of_128_or_more_is_ignored() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(0, [128, 0, 0]));
    assert_eq!(rec.flat(), []);
    // The counter resynchronised: the next real click is one step.
    feed(&mut p, 2, &state(0, [129, 0, 0]));
    assert_eq!(rec.flat(), [Ev::Down(LEFT), Ev::Up(LEFT)]);
    // 127 steps from 129 wraps around to 0.
    feed(&mut p, 3, &state(0, [0, 0, 0]));
    assert_eq!(rec.flat().len(), 127 * 2);
}

#[test]
fn disabled_input_ignores_new_presses_and_motion_but_releases_a_held_button() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    rec.take();

    let moving_up = InputState {
        dx: 80,
        wheel_y: 120,
        ..state(0, [1, 0, 0])
    };
    p.apply(2, &moving_up, 1.0, false);
    p.flush();
    assert_eq!(rec.flat(), [Ev::Up(LEFT)]);

    // A brand-new press while disabled does nothing at all.
    p.apply(3, &state(R, [1, 1, 0]), 1.0, false);
    p.flush();
    assert_eq!(rec.flat(), []);
    p.apply(4, &state(0, [1, 1, 0]), 1.0, false);
    p.flush();
    assert_eq!(rec.flat(), []);
}

#[test]
fn release_all_after_a_held_drag_emits_exactly_one_up() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    feed(
        &mut p,
        2,
        &InputState {
            dx: 8,
            ..state(L, [1, 0, 0])
        },
    );
    rec.take();
    p.release_all();
    assert_eq!(rec.take(), [vec![Ev::Up(LEFT)]]);
    p.release_all();
    assert_eq!(rec.take().len(), 0);
}

#[test]
fn nothing_is_injected_after_release_all() {
    // A late datagram of the ended session, in both button states and with a wild press counter.
    for buttons in [0, L] {
        let (mut p, rec) = processor();
        feed(&mut p, 50, &state(0, [9, 0, 0]));
        rec.take();
        p.release_all();
        feed(&mut p, 51, &state(buttons, [5, 0, 0]));
        feed(&mut p, 1, &state(buttons, [14, 0, 0]));
        p.key_event("x", 0, true, true);
        p.key_event("", 0x10, true, true);
        assert!(rec.take().is_empty(), "buttons {buttons}");
    }
}

#[test]
fn a_late_packet_after_release_all_cannot_leave_a_button_down() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    rec.take();
    p.release_all();
    assert_eq!(rec.take(), [vec![Ev::Up(LEFT)]]);
    p.apply(2, &state(L, [6, 0, 0]), 1.0, true);
    assert!(p.flush());
    assert_eq!(rec.take().len(), 0);
    p.release_all();
    assert_eq!(rec.take().len(), 0);
}

#[test]
fn motion_and_a_button_edge_in_one_packet_are_one_inject_call_with_motion_first() {
    let (mut p, rec) = processor();
    let pkt = InputState {
        dx: 16,
        dy: -16,
        wheel_y: 120,
        wheel_x: -120,
        ..state(L, [1, 0, 0])
    };
    feed(&mut p, 1, &pkt);
    assert_eq!(
        rec.take(),
        [vec![
            Ev::Move(5, -5),
            Ev::Wheel(120),
            Ev::HWheel(-120),
            Ev::Down(LEFT)
        ]]
    );
}

#[test]
fn several_packets_flush_as_one_call() {
    let (mut p, rec) = processor();
    for seq in 1..=4 {
        p.apply(
            seq,
            &InputState {
                dx: 8,
                ..Default::default()
            },
            1.0,
            true,
        );
    }
    assert_eq!(rec.take().len(), 0);
    p.flush();
    assert_eq!(rec.take().len(), 1);
}

#[test]
fn motion_scales_by_dp_to_px_and_sensitivity_and_keeps_the_remainder() {
    let (mut p, rec) = processor();
    // 1 unit = 2.5 / 8 px: three units are 0.9375 px, so nothing moves yet; the fourth crosses 1 px.
    for seq in 1..=3 {
        p.apply(
            seq,
            &InputState {
                dx: 1,
                ..Default::default()
            },
            1.0,
            true,
        );
        p.flush();
    }
    assert_eq!(rec.flat(), []);
    p.apply(
        4,
        &InputState {
            dx: 1,
            ..Default::default()
        },
        1.0,
        true,
    );
    p.flush();
    assert_eq!(rec.flat(), [Ev::Move(1, 0)]);

    // Sensitivity multiplies, and negative motion truncates toward zero.
    p.apply(
        5,
        &InputState {
            dx: -8,
            dy: 8,
            ..Default::default()
        },
        2.0,
        true,
    );
    p.flush();
    assert_eq!(rec.flat(), [Ev::Move(-4, 5)]);
}

#[test]
fn every_button_has_its_own_flags_and_counter() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(0, [0, 1, 1]));
    assert_eq!(
        rec.flat(),
        [
            Ev::Down(RIGHT),
            Ev::Up(RIGHT),
            Ev::Down(MIDDLE),
            Ev::Up(MIDDLE)
        ]
    );
}

#[test]
fn virtual_keys_carry_a_scan_code_and_the_extended_flag_where_needed() {
    let (mut p, rec) = processor();
    p.key_event("", 0x41, true, true);
    p.key_event("", 0x41, false, true);
    p.key_event("", VK_DOWN, true, true);
    p.key_event("", VK_RCONTROL, false, true);
    let events = rec.flat();
    assert_eq!(
        events[0],
        Ev::Key {
            vk: 0x41,
            up: false,
            extended: false,
            scan: 0x1E
        }
    );
    assert_eq!(
        events[1],
        Ev::Key {
            vk: 0x41,
            up: true,
            extended: false,
            scan: 0x1E
        }
    );
    assert!(matches!(events[2], Ev::Key { vk: VK_DOWN, extended: true, scan, .. } if scan != 0));
    assert!(matches!(
        events[3],
        Ev::Key {
            vk: VK_RCONTROL,
            up: true,
            extended: true,
            ..
        }
    ));
}

#[test]
fn unicode_text_is_one_batched_inject() {
    let (mut p, rec) = processor();
    p.key_event("a\u{1F600}", 0, true, true);
    let calls = rec.take();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0],
        [
            Ev::Unicode {
                unit: 0x61,
                up: false
            },
            Ev::Unicode {
                unit: 0x61,
                up: true
            },
            Ev::Unicode {
                unit: 0xD83D,
                up: false
            },
            Ev::Unicode {
                unit: 0xD83D,
                up: true
            },
            Ev::Unicode {
                unit: 0xDE00,
                up: false
            },
            Ev::Unicode {
                unit: 0xDE00,
                up: true
            },
        ]
    );
}

#[test]
fn held_keys_are_released_by_release_all_and_even_while_input_is_disabled() {
    let (mut p, rec) = processor();
    p.key_event("", 0x10, true, true);
    p.key_event("", 0x11, true, true);
    rec.take();

    // Disabled: a new press is dropped, the release of a held key goes through.
    p.key_event("", 0x12, true, false);
    p.key_event("", 0x10, false, false);
    assert_eq!(
        rec.flat(),
        [Ev::Key {
            vk: 0x10,
            up: true,
            extended: false,
            scan: rec_scan(0x10)
        }]
    );

    p.release_all();
    assert_eq!(
        rec.flat(),
        [Ev::Key {
            vk: 0x11,
            up: true,
            extended: false,
            scan: rec_scan(0x11)
        }]
    );
}

fn rec_scan(vk: u16) -> u16 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyW;
    // SAFETY: plain layout lookup.
    u16::try_from(unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) }).unwrap()
}

#[test]
fn out_of_range_virtual_keys_are_ignored() {
    let (mut p, rec) = processor();
    p.key_event("", 0, true, true);
    p.key_event("", 0x1FF, true, true);
    assert_eq!(rec.take().len(), 0);
}

#[test]
fn refused_batches_are_counted() {
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    feed(
        &mut p,
        1,
        &InputState {
            dx: 8,
            ..Default::default()
        },
    );
    feed(
        &mut p,
        2,
        &InputState {
            dx: 8,
            ..Default::default()
        },
    );
    assert_eq!(p.failures(), 2);
    *rec.refuse.lock().unwrap() = false;
    feed(
        &mut p,
        3,
        &InputState {
            dx: 8,
            ..Default::default()
        },
    );
    assert_eq!(p.failures(), 2);
}
