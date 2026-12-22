//! Host-side input injection (Windows): the `SendInput` injector and the state machine that turns
//! phone input packets into mouse and keyboard events. The daemon and `synk-bench` run the same code.
//!
//! `HostInputProcessor` collects the events of any number of packets into one batch and hands it to
//! the `InputSink` in a single call (`flush`). Nothing here allocates once the batch buffer has grown
//! to the largest batch seen.

use std::mem::size_of;
use std::time::{Duration, Instant};

use tracing::warn;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    VK_APPS, VK_CONTROL, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_HOME, VK_INSERT, VK_LEFT,
    VK_LWIN, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_NEXT, VK_NUMLOCK,
    VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RWIN, VK_SHIFT, VK_UP, VK_VOLUME_DOWN,
    VK_VOLUME_MUTE, VK_VOLUME_UP,
};

use crate::protocol::{InputState, MODIFIER_CTRL};

#[cfg(test)]
mod tests;

/// Host pixels per density-independent pixel of phone motion (CONTRACT section 3).
pub const HOST_DP_TO_PX: f32 = 2.5;

/// Motion units on the wire per dp.
const UNITS_PER_DP: f32 = 8.0;

/// Slider position the Windows pointer-speed setting has when it is untouched (multiplier 1).
pub const DEFAULT_POINTER_SPEED: i32 = 10;

/// What Windows multiplies injected relative motion by at pointer-speed slider position `speed`
/// (1..=20, clamped) with "Enhance pointer precision" off.
#[expect(
    clippy::cast_precision_loss,
    reason = "a slider position of 1..=20 is exact in f32"
)]
pub fn windows_pointer_multiplier(speed: i32) -> f32 {
    let speed = speed.clamp(1, 20);
    match speed {
        1 => 1.0 / 32.0,
        2 => 1.0 / 16.0,
        3..=10 => (speed - 2) as f32 / 8.0,
        _ => (speed - 6) as f32 / 4.0,
    }
}

/// The factor that cancels the Windows pointer-speed slider, to multiply into the sensitivity. With
/// "Enhance pointer precision" on it is 1: that curve cannot be undone per event.
pub fn pointer_compensation(speed: i32, enhance_precision: bool) -> f32 {
    if enhance_precision {
        1.0
    } else {
        1.0 / windows_pointer_multiplier(speed)
    }
}

/// A press-counter step of this size or more cannot be a real burst of clicks: it is a stale or
/// wrapped counter and is ignored.
const MAX_PRESS_STEP: u8 = 128;

/// Typed as Shift+Enter: many programs ignore a line break as a character, and in a chat Enter alone
/// would send half of the text.
const LINE_BREAK: u16 = b'\n' as u16;

/// At most one `SendInput` failure warning per this long.
const FAILURE_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Ctrl held for a pinch is released when no packet with `MODIFIER_CTRL` came for this long.
pub const PINCH_CTRL_HOLD: Duration = Duration::from_millis(300);

/// Button index -> (down flag, up flag), in `InputState` order: left, right, middle.
const BUTTON_FLAGS: [(u32, u32); 3] = [
    (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
    (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
];

/// Where finished batches of events go. The real one calls `SendInput`; tests record instead.
pub trait InputSink: Send {
    /// Inject `inputs` in order and return how many were accepted.
    fn inject(&mut self, inputs: &[INPUT]) -> u32;
}

/// Injects into the interactive desktop with `SendInput`.
pub struct SendInputSink;

impl InputSink for SendInputSink {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "a batch holds a handful of events and INPUT is 40 bytes"
    )]
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        // SAFETY: `inputs` is a valid slice of fully initialised `INPUT` structs and the size matches.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        }
    }
}

/// Per-session input state: sub-pixel remainders, the button state machine and what is held down.
/// One processor serves one session: after `release_all` it ignores everything.
///
/// Windows holds a button or key when it accepted Synk's press of it and not yet its release
/// (`windows_holds`). A release is sent only for something Windows holds; one the phone no longer
/// wants held is sent again by every `flush` and `tick` until Windows accepts it.
pub struct HostInputProcessor {
    sink: Box<dyn InputSink>,
    batch: Vec<INPUT>,
    remainder: [f32; 2],
    /// Bit per button (left, right, middle) that the phone holds down.
    down: u8,
    applied_press: [u8; 3],
    /// Highest sequence number that has updated button state.
    button_seq: u64,
    /// Bitset of virtual keys the phone holds down with `KeyEvent` frames.
    held_keys: [u64; 4],
    /// While a pinch runs: when the last newer packet with `MODIFIER_CTRL` came. The pinch wants
    /// Ctrl held.
    pinch: Option<Instant>,
    /// Buttons and keys Windows holds down because it accepted Synk's press.
    windows_holds: Vec<Target>,
    /// Set by `release_all`: the session is over and nothing new may be pressed.
    ended: bool,
    failures: u64,
    last_warn: Option<Instant>,
    /// The last batch handed to the sink was refused (fully or partly).
    blocked: bool,
}

impl HostInputProcessor {
    pub fn new(sink: Box<dyn InputSink>) -> Self {
        Self {
            sink,
            batch: Vec::with_capacity(512),
            remainder: [0.0; 2],
            down: 0,
            applied_press: [0; 3],
            button_seq: 0,
            held_keys: [0; 4],
            pinch: None,
            windows_holds: Vec::with_capacity(8),
            ended: false,
            failures: 0,
            last_warn: None,
            blocked: false,
        }
    }

    /// Number of batches the OS refused (fully or partly), typically because the secure desktop (the
    /// lock screen or a UAC prompt) has the input focus. An elevated window does not show up here:
    /// `SendInput` reports success while UIPI silently drops the input.
    pub const fn failures(&self) -> u64 {
        self.failures
    }

    /// True when the last batch Windows was given was refused, fully or partly; false again once a
    /// later batch goes through.
    pub const fn is_blocked(&self) -> bool {
        self.blocked
    }

    /// True while a pinch runs (so its Ctrl may still need a timeout release).
    pub const fn has_active_pinch(&self) -> bool {
        self.pinch.is_some()
    }

    /// True while Windows holds a button or key the phone no longer wants held: its release was
    /// refused and must be retried.
    pub fn has_owed_releases(&self) -> bool {
        self.windows_holds.iter().any(|&target| !self.wants(target))
    }

    /// Queue the events of one authenticated packet; call `flush` after the last queued packet.
    ///
    /// Motion and wheel are queued first, then button edges, so a click lands where the pointer
    /// moved to. Late ordinary wheel events are skipped during a pinch. Button state only applies
    /// to packets newer than the last update. With `enabled` false nothing new is pressed or moved, but a
    /// button or pinch Ctrl the host still holds is released.
    ///
    /// Pinch rule: a newer packet with `MODIFIER_CTRL` and a wheel starts or continues a pinch and
    /// presses Ctrl before that wheel unless Windows already holds it; a newer packet without the
    /// bit (or any packet with `enabled` false) ends the pinch, and outside a pinch Ctrl is released
    /// before anything else of the packet unless a `KeyEvent` holds it. An older packet with
    /// `MODIFIER_CTRL` cannot start or extend a pinch and its wheel is ignored. Call `tick`
    /// regularly so the pinch also ends `PINCH_CTRL_HOLD` after the last packet with the bit, when
    /// the final clear packet was lost.
    pub fn apply(&mut self, seq: u64, pkt: &InputState, sensitivity: f32, enabled: bool) {
        self.apply_at(seq, pkt, sensitivity, enabled, Instant::now());
    }

    pub fn apply_at(
        &mut self,
        seq: u64,
        pkt: &InputState,
        sensitivity: f32,
        enabled: bool,
        now: Instant,
    ) {
        if self.ended {
            return;
        }
        self.queue_owed_releases_at_batch_start();
        let newer = seq > self.button_seq;
        let wheel = pkt.wheel_y != 0 || pkt.wheel_x != 0;
        let pinch_flag = pkt.modifiers & MODIFIER_CTRL != 0;
        if !enabled || (newer && !pinch_flag) {
            self.pinch = None;
        } else if newer && (self.pinch.is_some() || wheel) {
            self.pinch = Some(now);
        }
        if self.pinch.is_none() {
            self.release_pinch_ctrl();
        } else if newer && wheel {
            self.batch.push(virtual_key_input(VK_CONTROL, false));
        }
        if enabled {
            self.queue_motion(pkt, sensitivity);
            if newer || (!pinch_flag && self.pinch.is_none()) {
                if pkt.wheel_y != 0 {
                    self.batch
                        .push(mouse(0, 0, i32::from(pkt.wheel_y), MOUSEEVENTF_WHEEL));
                }
                if pkt.wheel_x != 0 {
                    self.batch
                        .push(mouse(0, 0, i32::from(pkt.wheel_x), MOUSEEVENTF_HWHEEL));
                }
            }
        }
        if newer {
            self.button_seq = seq;
            self.queue_buttons(pkt, enabled);
        }
    }

    /// Inject everything queued as one batch, after the releases still owed. Returns false when the
    /// OS refused any of it.
    pub fn flush(&mut self) -> bool {
        self.queue_owed_releases_at_batch_start();
        self.drop_edges_that_change_nothing();
        if self.batch.is_empty() {
            return true;
        }
        let accepted = (self.sink.inject(&self.batch) as usize).min(self.batch.len());
        for input in &self.batch[..accepted] {
            match edge(input) {
                Some((target, false)) if !self.windows_holds.contains(&target) => {
                    self.windows_holds.push(target);
                }
                Some((target, true)) => self.windows_holds.retain(|&held| held != target),
                _ => {}
            }
        }
        let ok = accepted == self.batch.len();
        self.batch.clear();
        self.blocked = !ok;
        if !ok {
            self.note_failure();
        }
        ok
    }

    /// When a batch starts, queue the release of everything Windows holds that the phone no longer
    /// wants, so these owed releases reach Windows before anything of the batch. A release the
    /// batch's own packets make keeps its place among them.
    fn queue_owed_releases_at_batch_start(&mut self) {
        if !self.batch.is_empty() {
            return;
        }
        for i in 0..self.windows_holds.len() {
            let target = self.windows_holds[i];
            if !self.wants(target) {
                self.batch.push(target.release());
            }
        }
    }

    /// Drop every queued edge that would not change what Windows holds by then: a press of
    /// something it holds, a release of something it does not hold (its press was refused, or an
    /// earlier release in the batch already lets it go).
    fn drop_edges_that_change_nothing(&mut self) {
        let mut kept = 0;
        for at in 0..self.batch.len() {
            let input = self.batch[at];
            let keep = match edge(&input) {
                Some((target, up)) => self.holds_after(target, kept) == up,
                None => true,
            };
            if keep {
                self.batch[kept] = input;
                kept += 1;
            }
        }
        self.batch.truncate(kept);
    }

    /// Whether Windows will hold `target` once it accepts the first `end` queued events.
    fn holds_after(&self, target: Target, end: usize) -> bool {
        self.batch[..end]
            .iter()
            .rev()
            .find_map(|input| edge(input).filter(|&(edge_target, _)| edge_target == target))
            .map_or_else(|| self.windows_holds.contains(&target), |(_, up)| !up)
    }

    /// Outside a pinch, queue a Ctrl release unless a `KeyEvent` holds Ctrl; it is dropped at
    /// `flush` when Windows will not hold Ctrl by then.
    fn release_pinch_ctrl(&mut self) {
        if !self.is_held(usize::from(VK_CONTROL)) {
            self.batch.push(virtual_key_input(VK_CONTROL, true));
        }
    }

    /// Whether the phone wants `target` held: a button or key it holds down, or Ctrl during a pinch.
    fn wants(&self, target: Target) -> bool {
        match target {
            Target::Button(button) => self.down & (1 << button) != 0,
            Target::Key(vk) => {
                self.is_held(usize::from(vk)) || (vk == VK_CONTROL && self.pinch.is_some())
            }
            Target::Unicode(_) => false,
        }
    }

    /// End a pinch when `PINCH_CTRL_HOLD` has passed since the last packet with `MODIFIER_CTRL`,
    /// and inject at once any release Synk still owes Windows, the pinch's Ctrl included.
    pub fn tick(&mut self, now: Instant) {
        if self
            .pinch
            .is_some_and(|last_set| now.saturating_duration_since(last_set) >= PINCH_CTRL_HOLD)
        {
            self.pinch = None;
            self.queue_owed_releases_at_batch_start();
            self.release_pinch_ctrl();
        }
        if self.has_owed_releases() {
            self.flush();
        }
    }

    /// Inject a `KeyEvent` frame: Unicode `text` (down and up of every UTF-16 unit, one batch), or
    /// else a virtual key. Key releases go through even when `enabled` is false, so a held key can
    /// always be let go; a Ctrl release during a pinch waits until the pinch ends. The Ctrl of a pinch
    /// is let go before any other key. With `enabled` false any pinch ends.
    ///
    /// Programs garble keystrokes that come faster than they read them: pass one character at a
    /// time and leave a gap between calls.
    pub fn key_event(&mut self, text: &str, virtual_key: u16, is_down: bool, enabled: bool) {
        if self.ended {
            return;
        }
        self.queue_owed_releases_at_batch_start();
        if !enabled && self.pinch.is_some() {
            self.pinch = None;
            self.release_pinch_ctrl();
        }
        // A pinch holds Ctrl for its wheel only: Ctrl+Backspace would delete a word. Its next wheel
        // presses Ctrl again.
        if self.pinch.is_some() && (is_down || !text.is_empty()) && virtual_key != VK_CONTROL {
            self.release_pinch_ctrl();
        }
        if !text.is_empty() {
            if enabled {
                for unit in text.encode_utf16() {
                    if unit == LINE_BREAK {
                        self.batch.extend([
                            virtual_key_input(VK_SHIFT, false),
                            virtual_key_input(VK_RETURN, false),
                            virtual_key_input(VK_RETURN, true),
                            virtual_key_input(VK_SHIFT, true),
                        ]);
                    } else {
                        self.batch.push(unicode_key(unit, 0));
                        self.batch.push(unicode_key(unit, KEYEVENTF_KEYUP));
                    }
                }
            }
        } else if let Some(vk) = held_index(virtual_key) {
            if is_down {
                if enabled {
                    self.set_held(vk, true);
                    self.batch.push(virtual_key_input(virtual_key, false));
                }
            } else if enabled || self.is_held(vk) {
                self.set_held(vk, false);
                if !self.wants(Target::Key(virtual_key)) {
                    self.batch.push(virtual_key_input(virtual_key, true));
                }
            }
        }
        self.flush();
    }

    /// End of the session: release every button and key Windows holds, then ignore all further
    /// packets and key events, so a datagram of this session that is still in flight cannot press
    /// anything after the release. Releases Windows refuses (lock screen or UAC) stay owed and are
    /// retried by `tick`/`flush` until accepted.
    pub fn release_all(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.batch.clear();
        self.down = 0;
        self.held_keys = [0; 4];
        self.pinch = None;
        self.flush();
    }

    #[expect(
        clippy::suboptimal_flops,
        clippy::cast_possible_truncation,
        reason = "`mul_add` would round differently and call a slow software routine without FMA hardware; the cast takes a value already cut to whole pixels"
    )]
    fn queue_motion(&mut self, pkt: &InputState, sensitivity: f32) {
        if pkt.dx == 0 && pkt.dy == 0 {
            return;
        }
        let scale = HOST_DP_TO_PX / UNITS_PER_DP * sensitivity;
        let x = f32::from(pkt.dx) * scale + self.remainder[0];
        let y = f32::from(pkt.dy) * scale + self.remainder[1];
        let (move_x, move_y) = (x.trunc(), y.trunc());
        self.remainder = [x - move_x, y - move_y];
        if move_x != 0.0 || move_y != 0.0 {
            self.batch
                .push(mouse(move_x as i32, move_y as i32, 0, MOUSEEVENTF_MOVE));
        }
    }

    fn queue_buttons(&mut self, pkt: &InputState, enabled: bool) {
        for (button, &(down_flag, up_flag)) in BUTTON_FLAGS.iter().enumerate() {
            let bit = 1u8 << button;
            let packet_down = pkt.buttons & bit != 0;
            let mut presses = pkt.press[button].wrapping_sub(self.applied_press[button]);
            if presses >= MAX_PRESS_STEP {
                presses = 0;
            }
            self.applied_press[button] = pkt.press[button];

            if !enabled {
                if self.down & bit != 0 && (presses > 0 || !packet_down) {
                    self.batch.push(mouse(0, 0, 0, up_flag));
                    self.down &= !bit;
                }
                continue;
            }
            for i in 0..presses {
                if self.down & bit != 0 {
                    self.batch.push(mouse(0, 0, 0, up_flag));
                }
                self.batch.push(mouse(0, 0, 0, down_flag));
                self.down |= bit;
                if i + 1 != presses || !packet_down {
                    self.batch.push(mouse(0, 0, 0, up_flag));
                    self.down &= !bit;
                }
            }
            if presses == 0 && self.down & bit != 0 && !packet_down {
                self.batch.push(mouse(0, 0, 0, up_flag));
                self.down &= !bit;
            }
        }
    }

    const fn is_held(&self, vk: usize) -> bool {
        self.held_keys[vk / 64] & (1 << (vk % 64)) != 0
    }

    const fn set_held(&mut self, vk: usize, held: bool) {
        let word = &mut self.held_keys[vk / 64];
        if held {
            *word |= 1 << (vk % 64);
        } else {
            *word &= !(1 << (vk % 64));
        }
    }

    fn note_failure(&mut self) {
        self.failures += 1;
        let due = self
            .last_warn
            .is_none_or(|at| at.elapsed() >= FAILURE_WARN_INTERVAL);
        if due {
            self.last_warn = Some(Instant::now());
            warn!(
                failed_batches = self.failures,
                "Windows refused injected input (the lock screen or a UAC prompt has focus)"
            );
        }
    }
}

/// What a press or release acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// A mouse button, by its index in `BUTTON_FLAGS`.
    Button(usize),
    /// A virtual key.
    Key(u16),
    /// A UTF-16 unit of Unicode text.
    Unicode(u16),
}

impl Target {
    fn release(self) -> INPUT {
        match self {
            Self::Button(button) => mouse(0, 0, 0, BUTTON_FLAGS[button].1),
            Self::Key(vk) => virtual_key_input(vk, true),
            Self::Unicode(unit) => unicode_key(unit, KEYEVENTF_KEYUP),
        }
    }
}

/// The button or key `input` presses or releases, and true when it releases; `None` for motion and
/// wheel events.
fn edge(input: &INPUT) -> Option<(Target, bool)> {
    // SAFETY: the `type` field tells which union member was initialised.
    unsafe {
        if input.r#type == INPUT_KEYBOARD {
            let ki = input.Anonymous.ki;
            let target = if ki.dwFlags & KEYEVENTF_UNICODE != 0 {
                Target::Unicode(ki.wScan)
            } else {
                Target::Key(ki.wVk)
            };
            return Some((target, ki.dwFlags & KEYEVENTF_KEYUP != 0));
        }
        let flags = input.Anonymous.mi.dwFlags;
        BUTTON_FLAGS
            .iter()
            .enumerate()
            .find_map(|(button, &(down, up))| {
                (flags == down || flags == up).then_some((Target::Button(button), flags == up))
            })
    }
}

/// A virtual-key code as a bitset index; `None` for 0 and anything outside the 1..=255 key range.
fn held_index(vk: u16) -> Option<usize> {
    (1..=0xFF).contains(&vk).then_some(usize::from(vk))
}

#[expect(
    clippy::cast_sign_loss,
    reason = "mouseData carries the signed wheel delta as its two's-complement bits"
)]
const fn mouse(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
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

const fn unicode_key(unit: u16, extra_flags: u32) -> INPUT {
    keyboard(0, unit, KEYEVENTF_UNICODE | extra_flags)
}

/// A virtual-key event with its real scan code, and the extended-key flag where the key needs it,
/// so applications that read scan codes see the right key.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a scan code is at most 16 bits"
)]
fn virtual_key_input(vk: u16, up: bool) -> INPUT {
    let scan = consumer_scan(vk).unwrap_or_else(|| {
        // SAFETY: plain lookup in the keyboard layout tables.
        unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) as u16 }
    });
    let mut flags = if up { KEYEVENTF_KEYUP } else { 0 };
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    keyboard(vk, scan, flags)
}

/// The low byte of the scan code of a media or volume key. These are HID consumer-page keys whose
/// "Scan 1 Make" codes Microsoft lists as 0xE0-prefixed (Keyboard Input Overview, "Scan Codes":
/// Mute 0xE020, Volume Decrement 0xE02E, Volume Increment 0xE030, Scan Next Track 0xE019, Scan
/// Previous Track 0xE010, Play/Pause 0xE022), and `KEYBDINPUT` says an E0-prefixed `wScan` is sent
/// as its low byte with `KEYEVENTF_EXTENDEDKEY`. Fixed here instead of asking the keyboard layout,
/// which need not map them.
const fn consumer_scan(vk: u16) -> Option<u16> {
    match vk {
        VK_VOLUME_MUTE => Some(0x20),
        VK_VOLUME_DOWN => Some(0x2E),
        VK_VOLUME_UP => Some(0x30),
        VK_MEDIA_NEXT_TRACK => Some(0x19),
        VK_MEDIA_PREV_TRACK => Some(0x10),
        VK_MEDIA_PLAY_PAUSE => Some(0x22),
        _ => None,
    }
}

const fn is_extended(vk: u16) -> bool {
    consumer_scan(vk).is_some()
        || matches!(
            vk,
            VK_LEFT
                | VK_UP
                | VK_RIGHT
                | VK_DOWN
                | VK_HOME
                | VK_END
                | VK_PRIOR
                | VK_NEXT
                | VK_INSERT
                | VK_DELETE
                | VK_RCONTROL
                | VK_RMENU
                | VK_NUMLOCK
                | VK_DIVIDE
                | VK_APPS
                | VK_LWIN
                | VK_RWIN
        )
}
