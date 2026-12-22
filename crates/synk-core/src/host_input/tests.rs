use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, VK_BACK, VK_CONTROL, VK_DOWN, VK_RCONTROL,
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

/// What Windows holds from the events it accepted, every release it got for something it did not
/// hold, and every wheel it accepted with whether Ctrl was down.
#[derive(Default)]
struct Desktop {
    held: Vec<Ev>,
    stray: Vec<Ev>,
    wheels: Vec<(i32, bool)>,
}

impl Desktop {
    fn accept(&mut self, ev: Ev) {
        let press = match ev {
            Ev::Up(button) => Ev::Down(button),
            Ev::Key {
                vk,
                up: true,
                extended,
                scan,
            } => Ev::Key {
                vk,
                up: false,
                extended,
                scan,
            },
            Ev::Unicode { unit, up: true } => Ev::Unicode { unit, up: false },
            Ev::Down(_) | Ev::Key { .. } | Ev::Unicode { .. } => {
                if !self.held.contains(&ev) {
                    self.held.push(ev);
                }
                return;
            }
            Ev::Wheel(delta) => {
                self.wheels.push((delta, self.held.contains(&ctrl(false))));
                return;
            }
            Ev::Move(..) | Ev::HWheel(_) => return,
        };
        match self.held.iter().position(|&held| held == press) {
            Some(at) => {
                self.held.remove(at);
            }
            None => self.stray.push(ev),
        }
    }
}

#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<Vec<Ev>>>>,
    refuse: Arc<Mutex<bool>>,
    next_limit: Arc<Mutex<Option<usize>>>,
    desktop: Arc<Mutex<Desktop>>,
}

impl InputSink for Recorder {
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        let events: Vec<Ev> = inputs.iter().map(decode).collect();
        let accepted = if *self.refuse.lock().unwrap() {
            0
        } else {
            let limit = self.next_limit.lock().unwrap().take().unwrap_or(usize::MAX);
            inputs.len().min(limit)
        };
        {
            let mut desktop = self.desktop.lock().unwrap();
            for &ev in &events[..accepted] {
                desktop.accept(ev);
            }
        }
        self.calls.lock().unwrap().push(events);
        u32::try_from(accepted).unwrap()
    }
}

impl Recorder {
    fn take(&self) -> Vec<Vec<Ev>> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn flat(&self) -> Vec<Ev> {
        self.take().into_iter().flatten().collect()
    }

    /// What Windows still holds down from Synk.
    fn held(&self) -> Vec<Ev> {
        self.desktop.lock().unwrap().held.clone()
    }

    /// Releases Windows got for something it did not hold.
    fn stray(&self) -> Vec<Ev> {
        self.desktop.lock().unwrap().stray.clone()
    }

    /// Every accepted vertical wheel and whether Ctrl was down for it.
    fn wheels(&self) -> Vec<(i32, bool)> {
        self.desktop.lock().unwrap().wheels.clone()
    }

    /// Windows holds nothing from Synk and never got a release for something it did not hold.
    fn assert_settled(&self) {
        assert_eq!(self.held(), [], "still held");
        assert_eq!(self.stray(), [], "released without a press");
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
fn the_pointer_speed_table_matches_windows() {
    for (speed, expected) in [
        (8, 0.75),
        (10, 1.0),
        (20, 3.5),
        (1, 0.03125),
        (4, 0.25),
        (14, 2.0),
    ] {
        assert_eq!(
            windows_pointer_multiplier(speed),
            expected,
            "slider {speed}"
        );
    }
    assert_eq!(windows_pointer_multiplier(0), 0.03125);
    assert_eq!(windows_pointer_multiplier(21), 3.5);
    assert_eq!(windows_pointer_multiplier(i32::MIN), 0.03125);
}

#[test]
fn compensation_at_slider_8_turns_24_units_into_10_counts() {
    let scale = pointer_compensation(8, false);
    assert!((scale - 1.0 / 0.75).abs() < 1e-6);
    let (mut p, rec) = processor();
    p.apply(
        1,
        &InputState {
            dx: 24,
            ..Default::default()
        },
        scale,
        true,
    );
    p.flush();
    assert_eq!(rec.flat(), [Ev::Move(10, 0)]);
}

/// Moves the cursor like Windows does for injected relative motion: the slider multiplier, with the
/// fraction carried across events.
fn windows_screen_px(counts: &[(i32, i32)], multiplier: f32) -> (f64, f64) {
    let (mut carry_x, mut carry_y) = (0.0f64, 0.0f64);
    let (mut px, mut py) = (0.0f64, 0.0f64);
    for &(dx, dy) in counts {
        carry_x = f64::from(dx).mul_add(f64::from(multiplier), carry_x);
        carry_y = f64::from(dy).mul_add(f64::from(multiplier), carry_y);
        let (whole_x, whole_y) = (carry_x.trunc(), carry_y.trunc());
        carry_x -= whole_x;
        carry_y -= whole_y;
        px += whole_x;
        py += whole_y;
    }
    (px, py)
}

#[test]
fn compensation_makes_the_screen_move_what_was_requested_at_any_slider_position() {
    for speed in [4, 8, 10, 14] {
        let (mut p, rec) = processor();
        let scale = pointer_compensation(speed, false);
        let (mut units_x, mut units_y) = (0i32, 0i32);
        for seq in 1..=3000u64 {
            let wobble = i16::try_from(seq % 5).unwrap();
            let (dx, dy) = (7 + wobble, -3 - wobble);
            units_x += i32::from(dx);
            units_y += i32::from(dy);
            p.apply(
                seq,
                &InputState {
                    dx,
                    dy,
                    ..Default::default()
                },
                scale,
                true,
            );
            p.flush();
        }
        let counts: Vec<_> = rec
            .flat()
            .into_iter()
            .map(|ev| match ev {
                Ev::Move(x, y) => (x, y),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        let (px, py) = windows_screen_px(&counts, windows_pointer_multiplier(speed));
        // Short by under one count (the processor's remainder, worth `multiplier` px) plus
        // under one px (the fraction Windows still carries).
        let slack = 1.0 + f64::from(windows_pointer_multiplier(speed));
        let wanted = |units: i32| f64::from(units) * f64::from(HOST_DP_TO_PX / UNITS_PER_DP);
        assert!(
            (px - wanted(units_x)).abs() <= slack,
            "slider {speed}: x {px} px"
        );
        assert!(
            (py - wanted(units_y)).abs() <= slack,
            "slider {speed}: y {py} px"
        );
    }
}

#[test]
fn the_designs_wire_unit_totals_become_its_pc_counts_at_slider_8() {
    let scale = pointer_compensation(8, false);
    for (units, counts) in [
        (35, 14),
        (278, 115),
        (950, 395),
        (2192, 913),
        (9022, 3759),
        (8943, 3726),
        (8835, 3681),
        (8939, 3724),
        (6174, 2572),
        (6242, 2600),
    ] {
        let (mut p, rec) = processor();
        let mut left = units;
        for seq in 1.. {
            let dx = left.min(37);
            p.apply(
                seq,
                &InputState {
                    dx,
                    ..Default::default()
                },
                scale,
                true,
            );
            p.flush();
            left -= dx;
            if left == 0 {
                break;
            }
        }
        let total: i32 = rec
            .flat()
            .into_iter()
            .map(|ev| match ev {
                Ev::Move(x, 0) => x,
                other => panic!("unexpected event {other:?}"),
            })
            .sum();
        assert_eq!(total, counts, "{units} units");
    }
}

#[test]
fn enhance_pointer_precision_leaves_moves_unscaled() {
    for speed in [1, 8, 20] {
        assert_eq!(pointer_compensation(speed, true), 1.0);
    }
    let (mut p, rec) = processor();
    p.apply(
        1,
        &InputState {
            dx: 24,
            ..Default::default()
        },
        pointer_compensation(8, true),
        true,
    );
    p.flush();
    assert_eq!(rec.flat(), [Ev::Move(7, 0)]);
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
    p.key_event("", VK_RCONTROL, true, true);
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
        events[4],
        Ev::Key {
            vk: VK_RCONTROL,
            up: true,
            extended: true,
            ..
        }
    ));
}

/// One batch, so a refusal takes all of it or nothing and no other input lands inside.
#[test]
fn a_line_break_in_a_text_is_one_batch_of_shift_enter() {
    let (mut p, rec) = processor();
    p.key_event("\n", 0, true, true);
    let batches = rec.take();
    let keys: Vec<(u16, bool)> = batches[0]
        .iter()
        .map(|ev| match ev {
            Ev::Key { vk, up, .. } => (*vk, *up),
            other => panic!("not a key: {other:?}"),
        })
        .collect();
    assert_eq!(batches.len(), 1);
    assert_eq!(
        keys,
        [(0x10, false), (0x0D, false), (0x0D, true), (0x10, true)]
    );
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

fn pinch(wheel_y: i16) -> InputState {
    InputState {
        modifiers: MODIFIER_CTRL,
        wheel_y,
        ..Default::default()
    }
}

fn ctrl(up: bool) -> Ev {
    Ev::Key {
        vk: VK_CONTROL,
        up,
        extended: false,
        scan: rec_scan(VK_CONTROL),
    }
}

fn feed_at(p: &mut HostInputProcessor, seq: u64, pkt: &InputState, at: Instant) {
    p.apply_at(seq, pkt, 1.0, true, at);
    p.tick(at);
    p.flush();
}

#[test]
fn a_pinch_holds_ctrl_once_from_before_the_first_wheel_until_a_clear_packet() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    let ms = Duration::from_millis;
    feed_at(&mut p, 1, &pinch(0), t);
    feed_at(&mut p, 2, &pinch(30), t + ms(10));
    feed_at(&mut p, 3, &pinch(0), t + ms(20));
    feed_at(&mut p, 4, &pinch(-60), t + ms(30));
    feed_at(&mut p, 5, &InputState::default(), t + ms(40));
    feed_at(
        &mut p,
        6,
        &InputState {
            wheel_y: 120,
            ..Default::default()
        },
        t + ms(50),
    );
    assert_eq!(
        rec.flat(),
        [
            ctrl(false),
            Ev::Wheel(30),
            Ev::Wheel(-60),
            ctrl(true),
            Ev::Wheel(120)
        ]
    );
}

#[test]
fn packets_with_the_ctrl_bit_and_no_wheel_inject_nothing() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    for seq in 1..10 {
        feed_at(&mut p, seq, &pinch(0), t);
    }
    feed_at(&mut p, 10, &InputState::default(), t);
    p.tick(t + Duration::from_secs(5));
    assert_eq!(rec.take(), Vec::<Vec<Ev>>::new());
}

#[test]
fn a_lost_clear_packet_releases_ctrl_after_300_ms_without_the_bit() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    let ms = Duration::from_millis;
    feed_at(&mut p, 1, &pinch(30), t);
    feed_at(&mut p, 2, &pinch(0), t + ms(100));
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30)]);
    p.tick(t + ms(399));
    assert!(
        rec.take().is_empty(),
        "the hold counts from the last set packet"
    );
    p.tick(t + ms(400));
    assert_eq!(rec.take(), [vec![ctrl(true)]], "one batch of its own");
    p.tick(t + ms(800));
    assert_eq!(rec.take(), Vec::<Vec<Ev>>::new());
}

#[test]
fn session_end_releases_the_pinch_ctrl() {
    let (mut p, rec) = processor();
    feed_at(&mut p, 1, &pinch(30), Instant::now());
    rec.take();
    p.release_all();
    assert_eq!(rec.flat(), [ctrl(true)]);
}

/// Decided: Ctrl is down while either the pinch or a phone `KeyEvent` holds it. The rule never
/// releases a Ctrl a `KeyEvent` holds, and presses none while one does; a `KeyEvent` press of a Ctrl
/// Windows already holds sends nothing.
#[test]
fn a_ctrl_key_event_during_a_pinch_is_not_released_by_the_rule() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    p.key_event("", VK_CONTROL, true, true);
    feed_at(&mut p, 2, &InputState::default(), t);
    p.tick(t + Duration::from_secs(1));
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30)]);
    p.key_event("", VK_CONTROL, false, true);
    assert_eq!(rec.flat(), [ctrl(true)]);

    // Held by a KeyEvent before the pinch: the rule adds no press and no release.
    p.key_event("", VK_CONTROL, true, true);
    feed_at(&mut p, 3, &pinch(30), t);
    feed_at(&mut p, 4, &InputState::default(), t);
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30)]);
}

/// A text still being typed while the user pinches is not typed with Ctrl; the zoom goes on with it.
#[test]
fn keys_during_a_pinch_come_without_its_ctrl() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    p.key_event("", VK_BACK, true, true);
    p.key_event("", VK_BACK, false, true);
    feed_at(&mut p, 2, &pinch(60), t);
    p.key_event("a", 0, true, true);
    feed_at(&mut p, 3, &InputState::default(), t);
    let back = |up| Ev::Key {
        vk: VK_BACK,
        up,
        extended: false,
        scan: rec_scan(VK_BACK),
    };
    let a = |up| Ev::Unicode { unit: 97, up };
    assert_eq!(
        rec.flat(),
        [
            ctrl(false),
            Ev::Wheel(30),
            ctrl(true),
            back(false),
            back(true),
            ctrl(false),
            Ev::Wheel(60),
            ctrl(true),
            a(false),
            a(true),
        ]
    );
}

#[test]
fn a_ctrl_key_up_mid_pinch_defers_release_until_the_pinch_ends() {
    // Case A: KeyEvent pressed Ctrl before the pinch and released it mid-pinch.
    let (mut p, rec) = processor();
    let t = Instant::now();
    p.key_event("", VK_CONTROL, true, true);
    feed_at(&mut p, 1, &pinch(30), t);
    assert!(p.has_active_pinch());
    p.key_event("", VK_CONTROL, false, true);
    assert!(p.has_active_pinch());
    feed_at(&mut p, 2, &pinch(60), t);
    feed_at(&mut p, 3, &InputState::default(), t);
    assert!(!p.has_active_pinch());
    assert_eq!(
        rec.flat(),
        [ctrl(false), Ev::Wheel(30), Ev::Wheel(60), ctrl(true)]
    );

    // Case B: Pinch started first, then KeyEvent pressed and released Ctrl mid-pinch.
    feed_at(&mut p, 4, &pinch(30), t);
    p.key_event("", VK_CONTROL, true, true);
    p.key_event("", VK_CONTROL, false, true);
    feed_at(&mut p, 5, &pinch(60), t);
    feed_at(&mut p, 6, &InputState::default(), t);
    assert!(!p.has_active_pinch());
    assert_eq!(
        rec.flat(),
        [ctrl(false), Ev::Wheel(30), Ev::Wheel(60), ctrl(true)]
    );
}

#[test]
fn disabling_input_mid_pinch_releases_pinch_ctrl() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    let ms = Duration::from_millis;

    feed_at(&mut p, 1, &pinch(30), t);
    assert!(p.has_active_pinch());
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30)]);

    // Toggling input off while MODIFIER_CTRL packets keep arriving releases Ctrl immediately
    // instead of refreshing `last_set`.
    p.apply_at(2, &pinch(30), 1.0, false, t + ms(100));
    p.flush();
    assert!(!p.has_active_pinch());
    assert_eq!(rec.flat(), [ctrl(true)]);

    p.apply_at(3, &pinch(30), 1.0, false, t + ms(200));
    p.flush();
    p.tick(t + ms(1000));
    assert_eq!(rec.take(), Vec::<Vec<Ev>>::new());

    // If a KeyEvent held Ctrl for the pinch and input is disabled as that key is released,
    // Ctrl releases once immediately and the pinch does not linger.
    p.key_event("", VK_CONTROL, true, true);
    feed_at(&mut p, 4, &pinch(30), t + ms(1100));
    assert!(p.has_active_pinch());
    rec.take();
    p.key_event("", VK_CONTROL, false, false);
    assert!(!p.has_active_pinch());
    assert_eq!(rec.flat(), [ctrl(true)]);
}

#[test]
fn disabled_input_starts_no_pinch() {
    let (mut p, rec) = processor();
    p.apply_at(1, &pinch(30), 1.0, false, Instant::now());
    p.flush();
    p.tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(rec.take(), Vec::<Vec<Ev>>::new());
}

#[test]
fn media_and_volume_keys_are_extended_keys_with_their_consumer_scan_codes() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_VOLUME_DOWN,
        VK_VOLUME_MUTE, VK_VOLUME_UP,
    };
    // Scan 1 Make codes from Microsoft's "Keyboard Input Overview" table, all 0xE0-prefixed.
    let expected = [
        (VK_MEDIA_PREV_TRACK, 0x10),
        (VK_MEDIA_PLAY_PAUSE, 0x22),
        (VK_MEDIA_NEXT_TRACK, 0x19),
        (VK_VOLUME_DOWN, 0x2E),
        (VK_VOLUME_MUTE, 0x20),
        (VK_VOLUME_UP, 0x30),
    ];
    assert_eq!(
        expected.map(|(vk, _)| vk),
        [0xB1, 0xB3, 0xB0, 0xAE, 0xAD, 0xAF]
    );
    let (mut p, rec) = processor();
    for (vk, scan) in expected {
        p.key_event("", vk, true, true);
        p.key_event("", vk, false, true);
        assert_eq!(
            rec.flat(),
            [
                Ev::Key {
                    vk,
                    up: false,
                    extended: true,
                    scan
                },
                Ev::Key {
                    vk,
                    up: true,
                    extended: true,
                    scan
                }
            ]
        );
    }
}

#[test]
fn a_reordered_older_pinch_packet_cannot_press_or_extend_ctrl() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    let ms = Duration::from_millis;

    // AC-1: seq 10 (flag), 11 (flag), 12 (clear), then a late seq 11 (flag).
    feed_at(&mut p, 10, &pinch(30), t);
    feed_at(&mut p, 11, &pinch(30), t + ms(10));
    feed_at(&mut p, 12, &InputState::default(), t + ms(20));
    assert_eq!(
        rec.flat(),
        [ctrl(false), Ev::Wheel(30), Ev::Wheel(30), ctrl(true)]
    );

    feed_at(&mut p, 11, &pinch(30), t + ms(30));
    assert!(!p.has_active_pinch());
    assert_eq!(rec.flat(), [], "late pinch packet must inject nothing");

    // Stale pinch packet while a newer pinch is active must not extend its 300 ms hold.
    feed_at(&mut p, 20, &pinch(30), t + ms(100));
    feed_at(&mut p, 22, &pinch(30), t + ms(200));
    rec.take();
    feed_at(&mut p, 21, &pinch(30), t + ms(450));
    assert_eq!(rec.flat(), [], "stale pinch packet must inject nothing");
    p.tick(t + ms(500));
    assert!(!p.has_active_pinch());
    assert_eq!(rec.flat(), [ctrl(true)]);
}

#[test]
fn stale_scroll_during_pinch_keeps_motion_but_never_zooms() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    let scroll = InputState {
        wheel_y: 120,
        wheel_x: -60,
        ..Default::default()
    };
    feed_at(&mut p, 2, &pinch(30), t);
    let late = InputState { dx: 8, ..scroll };
    feed_at(&mut p, 1, &late, t + Duration::from_millis(100));
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30), Ev::Move(2, 0)]);
    let expiry = t + PINCH_CTRL_HOLD;
    p.tick(expiry);
    assert_eq!(rec.flat(), [ctrl(true)]);

    feed_at(&mut p, 4, &InputState::default(), expiry);
    feed_at(&mut p, 3, &scroll, expiry);
    assert_eq!(rec.flat(), [Ev::Wheel(120), Ev::HWheel(-60)]);
    feed_at(&mut p, 5, &pinch(30), expiry);
    rec.take();
    feed_at(&mut p, 6, &scroll, expiry);
    assert_eq!(rec.flat(), [ctrl(true), Ev::Wheel(120), Ev::HWheel(-60)]);
}

#[test]
fn pinch_retries_only_an_unaccepted_ctrl_down() {
    for accepted in 0..=2 {
        let (mut p, rec) = processor();
        let t = Instant::now();
        *rec.next_limit.lock().unwrap() = Some(accepted);
        p.apply_at(
            1,
            &InputState {
                dx: 8,
                ..Default::default()
            },
            1.0,
            true,
            t,
        );
        p.apply_at(2, &pinch(30), 1.0, true, t);
        p.apply_at(3, &pinch(40), 1.0, true, t);
        assert!(!p.flush());
        assert_eq!(
            rec.flat(),
            [Ev::Move(2, 0), ctrl(false), Ev::Wheel(30), Ev::Wheel(40)]
        );
        feed_at(&mut p, 4, &pinch(60), t);
        if accepted < 2 {
            assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(60)]);
        } else {
            assert_eq!(rec.flat(), [Ev::Wheel(60)]);
        }
        feed_at(&mut p, 5, &InputState::default(), t);
        p.release_all();
        assert_eq!(rec.flat(), [ctrl(true)]);
    }
}

#[test]
fn a_partial_pinch_batch_retries_only_the_missing_release() {
    for accepted in 1..=3 {
        let (mut p, rec) = processor();
        *rec.next_limit.lock().unwrap() = Some(accepted);
        p.apply(1, &pinch(30), 1.0, true);
        p.apply(2, &InputState::default(), 1.0, true);
        p.apply(3, &pinch(60), 1.0, true);
        assert!(!p.flush());
        assert_eq!(
            rec.flat(),
            [
                ctrl(false),
                Ev::Wheel(30),
                ctrl(true),
                ctrl(false),
                Ev::Wheel(60)
            ]
        );
        p.tick(Instant::now());
        p.release_all();
        if accepted < 3 {
            assert_eq!(rec.flat(), [ctrl(true)]);
        } else {
            assert_eq!(rec.flat(), []);
        }
    }
}

#[test]
fn pinch_never_releases_an_unaccepted_ctrl_down() {
    for clear_in_batch in [false, true] {
        let (mut p, rec) = processor();
        *rec.refuse.lock().unwrap() = true;
        p.apply(1, &pinch(30), 1.0, true);
        if clear_in_batch {
            p.apply(2, &InputState::default(), 1.0, true);
        }
        assert!(!p.flush());
        rec.take();
        *rec.refuse.lock().unwrap() = false;
        p.release_all();
        assert_eq!(rec.flat(), []);
    }
}

#[test]
fn refused_pinch_release_precedes_scroll_and_new_pinch_in_one_batch() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30)]);
    *rec.next_limit.lock().unwrap() = Some(0);
    p.apply_at(2, &InputState::default(), 1.0, true, t);
    assert!(!p.flush());
    assert_eq!(rec.flat(), [ctrl(true)]);

    let scroll = InputState {
        wheel_y: 120,
        ..Default::default()
    };
    p.apply_at(3, &scroll, 1.0, true, t);
    p.apply_at(4, &pinch(60), 1.0, true, t);
    assert!(p.flush());
    assert_eq!(
        rec.take(),
        [vec![ctrl(true), Ev::Wheel(120), ctrl(false), Ev::Wheel(60)]]
    );
    p.tick(t + PINCH_CTRL_HOLD);
    assert_eq!(rec.flat(), [ctrl(true)]);
}

#[test]
fn a_refused_pinch_ctrl_release_is_retried_by_the_next_flush_and_tick() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    let ms = Duration::from_millis;

    // Start pinch: accepted.
    feed_at(&mut p, 1, &pinch(30), t);
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30)]);

    // Clear packet arrives while Windows refuses SendInput (e.g. UAC prompt).
    *rec.refuse.lock().unwrap() = true;
    p.apply_at(2, &InputState::default(), 1.0, true, t + ms(10));
    assert!(!p.flush(), "refused batch reports false");
    // Discard the refused attempt; Windows did not accept it.
    let refused = rec.flat();
    assert_eq!(refused, [ctrl(true)]);

    // Windows accepts again: the very next flush must inject the owed Ctrl up, with no second Ctrl down.
    *rec.refuse.lock().unwrap() = false;
    assert!(p.flush());
    let retry = rec.flat();
    assert_eq!(retry, [ctrl(true)], "next flush must retry owed Ctrl up");
    assert!(
        !retry.contains(&ctrl(false)),
        "must not emit a second Ctrl down"
    );

    // Once accepted, another flush injects nothing.
    assert!(p.flush());
    assert_eq!(rec.flat(), []);

    // Same if a tick retries after timeout-triggered Ctrl up was refused.
    feed_at(&mut p, 3, &pinch(30), t + ms(50));
    rec.take();
    *rec.refuse.lock().unwrap() = true;
    p.tick(t + ms(400));
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(t + ms(450));
    assert_eq!(rec.flat(), [ctrl(true)], "tick must retry owed Ctrl up");
}

#[test]
fn release_all_retries_a_previously_refused_pinch_ctrl_release() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    let ms = Duration::from_millis;

    feed_at(&mut p, 1, &pinch(30), t);
    assert_eq!(rec.flat(), [ctrl(false), Ev::Wheel(30)]);

    // Sink refuses the batch holding Ctrl up.
    *rec.refuse.lock().unwrap() = true;
    p.apply_at(2, &InputState::default(), 1.0, true, t + ms(10));
    assert!(!p.flush());
    rec.take();

    // Sink accepts again, then the session ends: release_all must still release Ctrl.
    *rec.refuse.lock().unwrap() = false;
    p.release_all();
    assert_eq!(
        rec.flat(),
        [ctrl(true)],
        "release_all must inject the owed Ctrl up"
    );
}

#[test]
fn a_refused_flush_is_blocked_until_a_later_one_goes_through() {
    let (mut p, rec) = processor();
    let moved = InputState {
        dx: 8,
        ..Default::default()
    };
    assert!(!p.is_blocked());
    feed(&mut p, 1, &moved);
    assert!(!p.is_blocked());
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 2, &moved);
    assert!(p.is_blocked());
    *rec.refuse.lock().unwrap() = false;
    feed(&mut p, 3, &moved);
    assert!(!p.is_blocked());
}

/// AC-29 (FAILURE-2): when `release_all` is refused (lock screen / UAC) while a key and a button
/// are held, those releases stay pending and are retried by `tick` until accepted.
#[test]
fn refused_release_all_keeps_key_and_button_releases_owed_until_tick_accepts() {
    const VK_SHIFT: u16 = 0x10;
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(1, [1, 0, 0]));
    p.key_event("", VK_SHIFT, true, true);
    rec.take();

    // Lock screen / UAC: SendInput refuses the teardown release batch.
    *rec.refuse.lock().unwrap() = true;
    p.release_all();
    rec.take();

    // Still refused on an early tick: nothing accepted yet.
    p.tick(Instant::now());
    rec.take();

    // Unlocked: the next tick injects both the left button up and Shift key up.
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    let injected = rec.flat();
    assert!(
        injected.contains(&Ev::Up(LEFT)),
        "owed left-button up must be injected on tick, got {injected:?}"
    );
    assert!(
        injected.iter().any(|e| matches!(
            e,
            Ev::Key {
                vk: VK_SHIFT,
                up: true,
                ..
            }
        )),
        "owed Shift key-up must be injected on tick, got {injected:?}"
    );

    // Once accepted, subsequent ticks inject nothing.
    p.tick(Instant::now());
    assert_eq!(rec.flat(), []);
}

/// VERIFY A: a button-up Windows refuses mid-session (lock screen or UAC during a drag) stays owed:
/// the next tick or flush retries it once Windows accepts input again.
#[test]
fn a_button_up_refused_mid_session_is_retried_by_the_next_tick() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 2, &state(0, [1, 0, 0]));
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    assert_eq!(rec.flat(), [Ev::Up(LEFT)]);
    assert!(!p.has_owed_releases());
    p.tick(Instant::now());
    p.release_all();
    assert_eq!(rec.flat(), []);
}

/// VERIFY A: an owed release goes out ahead of the next batch, and `release_all` still sends it
/// when the session ends before Windows accepts it.
#[test]
fn a_key_up_refused_mid_session_leads_the_next_flush_and_is_owed_by_release_all() {
    const VK_SHIFT: u16 = 0x10;
    let shift_up = Ev::Key {
        vk: VK_SHIFT,
        up: true,
        extended: false,
        scan: rec_scan(VK_SHIFT),
    };
    let moved = InputState {
        dx: 8,
        ..Default::default()
    };
    let (mut p, rec) = processor();
    p.key_event("", VK_SHIFT, true, true);
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_SHIFT, false, true);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    feed(&mut p, 1, &moved);
    assert_eq!(rec.flat(), [shift_up, Ev::Move(2, 0)]);

    p.key_event("", VK_SHIFT, true, true);
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_SHIFT, false, true);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.release_all();
    assert_eq!(rec.flat(), [shift_up]);
}

/// A press refused together with its release leaves nothing held, so no release is owed.
#[test]
fn a_click_refused_whole_owes_no_release() {
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 1, &state(0, [1, 0, 0]));
    assert!(!p.has_owed_releases());
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.release_all();
    assert_eq!(rec.flat(), []);
}

#[test]
fn a_twice_refused_pinch_release_is_still_owed() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    rec.take();
    *rec.refuse.lock().unwrap() = true;
    p.apply_at(2, &InputState::default(), 1.0, true, t);
    assert!(!p.flush());
    assert!(!p.flush());
    p.tick(t);
    // The clear packet's flush, the second flush and the tick each tried the Ctrl up again.
    assert_eq!(rec.flat(), [ctrl(true), ctrl(true), ctrl(true)]);
    *rec.refuse.lock().unwrap() = false;
    p.tick(t);
    assert_eq!(rec.flat(), [ctrl(true)]);
}

/// A key tapped on the phone while the PC is locked arrives as two frames, each refused on its
/// own: Windows never took the press, so nothing is owed once it accepts input again.
#[test]
fn a_key_tapped_while_locked_owes_no_release() {
    const VK_A: u16 = 0x41;
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_A, true, true);
    p.key_event("", VK_A, false, true);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    assert_eq!(rec.flat(), [], "a key-up for a press Windows never took");
}

/// A drag pressed and released while locked, in two refused packets, owes nothing either.
#[test]
fn a_drag_refused_whole_while_locked_owes_no_release() {
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    feed(&mut p, 2, &state(0, [1, 0, 0]));
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    assert_eq!(rec.flat(), [], "a button-up for a press Windows never took");
}

/// A key pressed while locked and still down when the session ends: `release_all` owes no
/// release for a press Windows never took.
#[test]
fn release_all_owes_nothing_for_a_press_windows_refused() {
    const VK_SHIFT: u16 = 0x10;
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_SHIFT, true, true);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.release_all();
    assert_eq!(rec.flat(), []);
}

/// The user's own Ctrl key-up refused, then a pinch while still refused, then accepted: Windows
/// ends with Ctrl released once the pinch ends.
#[test]
fn an_owed_ctrl_up_then_a_pinch_never_leaves_ctrl_down() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    p.key_event("", VK_CONTROL, true, true);
    rec.take();
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_CONTROL, false, true);
    feed_at(&mut p, 1, &pinch(30), t);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    feed_at(&mut p, 2, &pinch(30), t);
    p.apply_at(3, &InputState::default(), 1.0, true, t);
    p.flush();
    p.tick(t + PINCH_CTRL_HOLD * 2);
    p.release_all();
    let ctrl_edges: Vec<_> = rec
        .flat()
        .into_iter()
        .filter(|e| matches!(e, Ev::Key { vk: VK_CONTROL, .. }))
        .collect();
    assert_eq!(ctrl_edges.last(), Some(&ctrl(true)), "{ctrl_edges:?}");
}

/// A press refused while locked and pressed again once Windows accepts: Windows now holds the
/// key, so a refused release of it is owed again.
#[test]
fn a_press_accepted_after_a_refused_one_owes_its_release() {
    const VK_A: u16 = 0x41;
    let a_up = Ev::Key {
        vk: VK_A,
        up: true,
        extended: false,
        scan: rec_scan(VK_A),
    };
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_A, true, true);
    *rec.refuse.lock().unwrap() = false;
    p.key_event("", VK_A, true, true);
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_A, false, true);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    assert_eq!(rec.flat(), [a_up]);
}

/// A button-up refused by many flushes in a row goes out once when Windows accepts again.
#[test]
fn a_refused_release_is_sent_once_however_many_flushes_refuse_it() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 2, &state(0, [1, 0, 0]));
    for seq in 3..8 {
        feed(
            &mut p,
            seq,
            &InputState {
                dx: 8,
                press: [1, 0, 0],
                ..Default::default()
            },
        );
        p.tick(Instant::now());
    }
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    assert_eq!(rec.flat(), [Ev::Up(LEFT)]);
    rec.assert_settled();
}

/// A double click [down, up, down, up] that Windows accepts only part of: what it holds is
/// released once, and nothing it does not hold.
#[test]
fn a_partly_accepted_double_click_releases_only_what_windows_holds() {
    for (accepted, releases) in [(1, 1), (2, 0), (3, 1), (4, 0)] {
        let (mut p, rec) = processor();
        *rec.next_limit.lock().unwrap() = Some(accepted);
        feed(&mut p, 1, &state(0, [2, 0, 0]));
        assert_eq!(
            rec.flat(),
            [Ev::Down(LEFT), Ev::Up(LEFT), Ev::Down(LEFT), Ev::Up(LEFT)]
        );
        p.tick(Instant::now());
        assert_eq!(rec.flat().len(), releases, "accepted {accepted}");
        p.release_all();
        assert_eq!(rec.flat(), [], "accepted {accepted}");
        rec.assert_settled();
    }
}

/// A tap (one packet) and a drag (down, move, up) made while the PC is locked: Windows took
/// none of it, so after unlock only the next tap goes out.
#[test]
fn a_tap_and_a_drag_while_locked_send_nothing_after_unlock() {
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 1, &state(0, [1, 0, 0]));
    feed(&mut p, 2, &state(L, [2, 0, 0]));
    feed(
        &mut p,
        3,
        &InputState {
            dx: 8,
            ..state(L, [2, 0, 0])
        },
    );
    feed(&mut p, 4, &state(0, [2, 0, 0]));
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    feed(&mut p, 5, &state(0, [3, 0, 0]));
    p.release_all();
    assert_eq!(rec.flat(), [Ev::Down(LEFT), Ev::Up(LEFT)]);
    rec.assert_settled();
}

/// A drag held when the PC locks, lifted while locked: the button-up goes out after unlock.
#[test]
fn a_drag_held_across_a_lock_is_released_after_unlock() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 2, &state(0, [1, 0, 0]));
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    assert_eq!(rec.flat(), [Ev::Down(LEFT), Ev::Up(LEFT), Ev::Up(LEFT)]);
    p.release_all();
    assert_eq!(rec.flat(), []);
    rec.assert_settled();
}

/// A drag held when the PC locks, lifted and pressed again while locked, a brief unlock, locked
/// again, lifted: Windows ends with the button up and never gets an up it did not need.
#[test]
fn a_drag_across_lock_brief_unlock_and_lock_ends_released() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 2, &state(0, [1, 0, 0]));
    feed(&mut p, 3, &state(L, [2, 0, 0]));
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 4, &state(0, [2, 0, 0]));
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    p.tick(Instant::now());
    p.release_all();
    rec.assert_settled();
}

/// The same with a key: held, locked, lifted and pressed again while locked, a brief unlock,
/// locked again, lifted.
#[test]
fn a_key_pressed_again_while_locked_ends_released_without_a_stray_release() {
    const VK_A: u16 = 0x41;
    let (mut p, rec) = processor();
    p.key_event("", VK_A, true, true);
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_A, false, true);
    p.key_event("", VK_A, true, true);
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_A, false, true);
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    p.tick(Instant::now());
    p.release_all();
    rec.assert_settled();
}

/// A key held, locked, lifted and pressed again while locked; after unlock the phone lifts it
/// while Windows accepts only the first event of the batch.
#[test]
fn a_key_lifted_while_its_earlier_release_is_retried_is_released_once() {
    const VK_A: u16 = 0x41;
    let (mut p, rec) = processor();
    p.key_event("", VK_A, true, true);
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_A, false, true);
    p.key_event("", VK_A, true, true);
    *rec.refuse.lock().unwrap() = false;
    *rec.next_limit.lock().unwrap() = Some(1);
    p.key_event("", VK_A, false, true);
    p.tick(Instant::now());
    p.release_all();
    rec.assert_settled();
}

/// A key pressed while locked whose release comes after unlock: Windows never took the press,
/// so the release is not sent either.
#[test]
fn a_refused_press_sends_no_release_when_the_phone_lets_go_after_unlock() {
    const VK_A: u16 = 0x41;
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    p.key_event("", VK_A, true, true);
    *rec.refuse.lock().unwrap() = false;
    rec.take();
    p.key_event("", VK_A, false, true);
    assert_eq!(rec.flat(), []);

    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    *rec.refuse.lock().unwrap() = false;
    rec.take();
    feed(&mut p, 2, &state(0, [1, 0, 0]));
    assert_eq!(rec.flat(), []);
    rec.assert_settled();
}

/// Taps and text typed many times while locked leave nothing to send after unlock.
#[test]
fn taps_refused_while_locked_leave_nothing_owed() {
    const VK_A: u16 = 0x41;
    let (mut p, rec) = processor();
    *rec.refuse.lock().unwrap() = true;
    for _ in 0..50 {
        p.key_event("", VK_A, true, true);
        p.key_event("", VK_A, false, true);
        p.key_event("x", 0, true, true);
    }
    assert!(!p.has_owed_releases());
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(Instant::now());
    p.release_all();
    assert_eq!(rec.flat(), []);
}

/// A pinch zooming when the PC locks, its Ctrl-up refused, pinched again while locked, then a
/// pinch after unlock: the zoom goes out with Ctrl down and Ctrl ends released.
#[test]
fn a_pinch_across_a_refusal_zooms_with_ctrl_and_ends_released() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    *rec.refuse.lock().unwrap() = true;
    p.apply_at(2, &InputState::default(), 1.0, true, t);
    p.flush();
    feed_at(&mut p, 3, &pinch(40), t);
    *rec.refuse.lock().unwrap() = false;
    feed_at(&mut p, 4, &pinch(50), t);
    p.tick(t + PINCH_CTRL_HOLD * 2);
    assert_eq!(rec.wheels(), [(30, true), (50, true)]);
    assert!(!p.has_owed_releases() && !p.has_active_pinch());
    rec.assert_settled();
}

/// A pinch whose Ctrl down is refused and that ends while refused: nothing after unlock.
#[test]
fn a_pinch_refused_whole_sends_nothing_after_unlock() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    *rec.refuse.lock().unwrap() = true;
    feed_at(&mut p, 1, &pinch(30), t);
    feed_at(&mut p, 2, &pinch(30), t);
    p.apply_at(3, &InputState::default(), 1.0, true, t);
    p.flush();
    p.tick(t + PINCH_CTRL_HOLD * 2);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(t + PINCH_CTRL_HOLD * 3);
    p.release_all();
    assert_eq!(rec.flat(), []);
}

/// A pinch zooming when the PC locks: its Ctrl-up is refused, the phone pinches again while
/// locked and stops. Windows still holds the first pinch's Ctrl, so it is released after unlock.
#[test]
fn a_second_pinch_while_locked_leaves_ctrl_released_after_unlock() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    *rec.refuse.lock().unwrap() = true;
    p.apply_at(2, &InputState::default(), 1.0, true, t);
    p.flush();
    feed_at(&mut p, 3, &pinch(30), t);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.tick(t + PINCH_CTRL_HOLD * 2);
    p.tick(t + PINCH_CTRL_HOLD * 3);
    assert_eq!(rec.flat(), [ctrl(true)]);
    rec.assert_settled();
}

/// The same, with the session ending after unlock instead of a tick.
#[test]
fn a_second_pinch_while_locked_then_session_end_releases_ctrl() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    *rec.refuse.lock().unwrap() = true;
    p.apply_at(2, &InputState::default(), 1.0, true, t);
    p.flush();
    feed_at(&mut p, 3, &pinch(30), t);
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    p.release_all();
    assert_eq!(rec.flat(), [ctrl(true)]);
    rec.assert_settled();
}

/// A plain scroll that arrives late, after a refused pinch Ctrl-up and before a new pinch in the
/// same batch, never goes out with Ctrl down.
#[test]
fn a_late_scroll_before_a_new_pinch_never_scrolls_with_ctrl_held() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 2, &pinch(30), t);
    *rec.next_limit.lock().unwrap() = Some(0);
    p.apply_at(3, &InputState::default(), 1.0, true, t);
    p.flush();
    let scroll = InputState {
        wheel_y: 120,
        ..Default::default()
    };
    p.apply_at(1, &scroll, 1.0, true, t);
    p.apply_at(4, &pinch(60), 1.0, true, t);
    p.flush();
    p.release_all();
    assert_eq!(rec.wheels(), [(30, true), (120, false), (60, true)]);
    rec.assert_settled();
}

/// A drag lifted in a packet that also moves: the drop lands after the motion.
#[test]
fn a_drag_lifted_in_a_moving_packet_drops_after_the_motion() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    rec.take();
    feed(
        &mut p,
        2,
        &InputState {
            dx: 16,
            ..state(0, [1, 0, 0])
        },
    );
    assert_eq!(rec.flat(), [Ev::Move(5, 0), Ev::Up(LEFT)]);
}

/// A drag's last motion and its lift flushed in one batch: the drop lands after the motion.
#[test]
fn a_drags_last_motion_and_lift_in_one_batch_drop_after_the_motion() {
    let (mut p, rec) = processor();
    feed(&mut p, 1, &state(L, [1, 0, 0]));
    rec.take();
    let drag = InputState {
        dx: 16,
        ..state(L, [1, 0, 0])
    };
    p.apply(2, &drag, 1.0, true);
    p.apply(3, &state(0, [1, 0, 0]), 1.0, true);
    p.flush();
    assert_eq!(rec.flat(), [Ev::Move(5, 0), Ev::Up(LEFT)]);
}

/// A pinch's last zoom step and its clear packet flushed in one batch: the step still zooms.
#[test]
fn a_pinchs_last_zoom_step_and_clear_packet_in_one_batch_zoom_with_ctrl() {
    let (mut p, rec) = processor();
    let t = Instant::now();
    feed_at(&mut p, 1, &pinch(30), t);
    p.apply_at(2, &pinch(60), 1.0, true, t);
    p.apply_at(3, &InputState::default(), 1.0, true, t);
    p.tick(t);
    p.flush();
    assert_eq!(
        rec.flat(),
        [ctrl(false), Ev::Wheel(30), Ev::Wheel(60), ctrl(true)]
    );
    assert_eq!(rec.wheels(), [(30, true), (60, true)]);
    rec.assert_settled();
}

/// A press of something Windows already holds sends nothing: a key the phone presses again, and
/// a drag lifted while locked and pressed again after unlock before any tick retried the lift.
#[test]
fn a_press_of_what_windows_already_holds_sends_nothing() {
    const VK_A: u16 = 0x41;
    let a = |up| Ev::Key {
        vk: VK_A,
        up,
        extended: false,
        scan: rec_scan(VK_A),
    };
    let (mut p, rec) = processor();
    p.key_event("", VK_A, true, true);
    p.key_event("", VK_A, true, true);
    p.key_event("", VK_A, false, true);
    assert_eq!(rec.flat(), [a(false), a(true)]);

    feed(&mut p, 1, &state(L, [1, 0, 0]));
    *rec.refuse.lock().unwrap() = true;
    feed(&mut p, 2, &state(0, [1, 0, 0]));
    rec.take();
    *rec.refuse.lock().unwrap() = false;
    feed(&mut p, 3, &state(L, [2, 0, 0]));
    feed(&mut p, 4, &state(0, [2, 0, 0]));
    let downs = rec.flat().into_iter().filter(|&ev| ev == Ev::Down(LEFT));
    assert_eq!(downs.count(), 1);
    rec.assert_settled();
}

/// A Shift-up or a pinch's Ctrl-up refused while locked goes out before the character typed right
/// after unlock, which would otherwise arrive as a shortcut.
#[test]
fn an_owed_modifier_release_goes_out_before_the_next_typed_key() {
    const VK_SHIFT: u16 = 0x10;
    let typed = |up| Ev::Unicode { unit: 0x78, up };
    let check = |hold: fn(&mut HostInputProcessor), let_go: fn(&mut HostInputProcessor), up| {
        let (mut p, rec) = processor();
        hold(&mut p);
        *rec.refuse.lock().unwrap() = true;
        let_go(&mut p);
        *rec.refuse.lock().unwrap() = false;
        rec.take();
        p.key_event("x", 0, true, true);
        assert_eq!(rec.flat(), [up, typed(false), typed(true)]);
        rec.assert_settled();
    };
    check(
        |p| p.key_event("", VK_SHIFT, true, true),
        |p| p.key_event("", VK_SHIFT, false, true),
        Ev::Key {
            vk: VK_SHIFT,
            up: true,
            extended: false,
            scan: rec_scan(VK_SHIFT),
        },
    );
    check(
        |p| feed(p, 1, &pinch(30)),
        |p| feed(p, 2, &InputState::default()),
        ctrl(true),
    );
}

/// Windows takes only the press of a typed character: its release is owed, retried and sent once.
#[test]
fn the_release_of_half_accepted_text_is_owed_until_windows_takes_it() {
    let (mut p, rec) = processor();
    *rec.next_limit.lock().unwrap() = Some(1);
    p.key_event("x", 0, true, true);
    assert!(p.has_owed_releases());
    rec.take();
    p.tick(Instant::now());
    assert_eq!(
        rec.flat(),
        [Ev::Unicode {
            unit: 0x78,
            up: true
        }]
    );
    assert!(!p.has_owed_releases());
    rec.assert_settled();
}

/// A small deterministic random generator (xorshift) for the model check.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap()
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

/// Plain scrolls are at least this, zoom steps below it, so a recorded wheel tells which it was.
const PLAIN_SCROLL: i16 = 1000;

/// One random session: a phone that presses and lifts buttons and keys, pinches and scrolls, in
/// bursts of up to 8 packets flushed in one batch, with packets lost and replayed, input
/// toggled, and Windows locking or accepting only part of a batch. After every step no release may
/// have gone out without a press, and every wheel must carry Ctrl exactly when it zooms. At the
/// end Windows accepts again and the phone lets go or the session ends: nothing may stay held.
fn check_random_session(seed: u64) -> Result<(), String> {
    const KEYS: [u16; 3] = [0x41, 0x10, VK_CONTROL];
    let (mut p, rec) = processor();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let t = Instant::now();
    let mut now = t;
    let (mut seq, mut buttons, mut press) = (0u64, 0u8, [0u8; 3]);
    let (mut pinching, mut keys, mut sent) = (false, Vec::new(), Vec::new());
    let mut wheels_checked = 0;
    for step in 0..120 {
        now += Duration::from_millis(u64::try_from(rng.below(60)).unwrap());
        match rng.below(10) {
            0 => *rec.refuse.lock().unwrap() = rng.chance(2),
            1 => *rec.next_limit.lock().unwrap() = Some(rng.below(4)),
            2 => {
                let vk = KEYS[rng.below(KEYS.len())];
                let enabled = !rng.chance(8);
                if let Some(at) = keys.iter().position(|&held| held == vk) {
                    keys.remove(at);
                    p.key_event("", vk, false, enabled);
                } else if enabled {
                    keys.push(vk);
                    p.key_event("", vk, true, true);
                }
            }
            3 => p.tick(now),
            _ => {
                for _ in 0..=rng.below(8) {
                    if !sent.is_empty() && rng.chance(6) {
                        let (old_seq, old) = sent[rng.below(sent.len())];
                        p.apply_at(old_seq, &old, 1.0, true, now);
                        continue;
                    }
                    for (button, count) in press.iter_mut().enumerate() {
                        let bit = 1 << button;
                        match rng.below(8) {
                            0 if buttons & bit == 0 => {
                                *count = count.wrapping_add(1);
                                buttons |= bit;
                            }
                            1 => buttons &= !bit,
                            2 => {
                                *count = count.wrapping_add(1);
                                buttons &= !bit;
                            }
                            _ => {}
                        }
                    }
                    pinching = if pinching {
                        !rng.chance(4)
                    } else {
                        rng.chance(5)
                    };
                    let mut pkt = state(buttons, press);
                    pkt.dx = i16::try_from(rng.below(16)).unwrap();
                    let step_size = i16::try_from(1 + rng.below(90)).unwrap();
                    if pinching {
                        pkt.modifiers = MODIFIER_CTRL;
                        if !rng.chance(3) {
                            pkt.wheel_y = step_size;
                        }
                    } else if rng.chance(3) {
                        pkt.wheel_y = PLAIN_SCROLL + step_size;
                    }
                    seq += 1;
                    sent.push((seq, pkt));
                    if !rng.chance(8) {
                        p.apply_at(seq, &pkt, 1.0, !rng.chance(12), now);
                    }
                }
                p.tick(now);
                p.flush();
            }
        }
        let stray = rec.stray();
        if !stray.is_empty() {
            return Err(format!("step {step}: released without a press {stray:?}"));
        }
        let wheels = rec.wheels();
        for &(delta, ctrl) in &wheels[wheels_checked..] {
            let plain = delta >= i32::from(PLAIN_SCROLL);
            if plain && ctrl && !keys.contains(&VK_CONTROL) {
                return Err(format!("step {step}: scroll {delta} with Ctrl"));
            }
            if !plain && !ctrl {
                return Err(format!("step {step}: zoom {delta} without Ctrl"));
            }
        }
        wheels_checked = wheels.len();
    }
    *rec.next_limit.lock().unwrap() = None;
    let later = now + Duration::from_secs(1);
    if rng.chance(3) {
        *rec.refuse.lock().unwrap() = true;
        p.release_all();
        *rec.refuse.lock().unwrap() = false;
    } else {
        *rec.refuse.lock().unwrap() = false;
        for vk in keys {
            p.key_event("", vk, false, true);
        }
        p.apply_at(seq + 1, &state(0, press), 1.0, true, now);
        p.flush();
    }
    p.tick(later);
    let (held, stray) = (rec.held(), rec.stray());
    if !held.is_empty() || !stray.is_empty() {
        return Err(format!(
            "at the end: held {held:?}, released without a press {stray:?}"
        ));
    }
    Ok(())
}

#[test]
fn random_sessions_never_release_without_a_press_leave_anything_held_or_mix_up_ctrl() {
    for seed in 1..=400 {
        if let Err(failure) = check_random_session(seed) {
            panic!("seed {seed}: {failure}");
        }
    }
}
