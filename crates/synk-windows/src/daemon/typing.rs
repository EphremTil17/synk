//! Types the phone's `KeyEvent` frames into Windows one keystroke at a time.
//!
//! Windows accepts a whole phrase in one `SendInput` call, but programs lose or repeat characters
//! that reach them faster than they read them. So each session has a thread that leaves
//! `GAP`, or `SLOW_GAP` with "Type slower" on, after every keystroke. It holds the session's input processor only while it
//! injects, never while it waits, so the pointer and the control channel do not wait for typing.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use synk_core::host_input::HostInputProcessor;
use synk_core::protocol::KeyEventFrame;
use tracing::{error, warn};

use super::input::InputHub;
use super::lock;

/// The least time between a keystroke and the next one.
const GAP: Duration = Duration::from_millis(1);

/// The same with "Type slower" on. Windows 11 Notepad with its spellcheck and autocorrect on needs
/// 8 ms.
const SLOW_GAP: Duration = Duration::from_millis(10);

/// Keystrokes that may wait per session: over three minutes of typing at `SLOW_GAP`.
const MAX_WAITING: usize = 20_000;

/// Time as the typing thread sees it; tests bring their own.
pub(super) trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, time: Duration);
}

pub(super) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, time: Duration) {
        // Precise to well under a millisecond on Windows, where a tokio or condvar timeout is
        // rounded up to the 15 ms system tick.
        thread::sleep(time);
    }
}

#[derive(Clone, Copy)]
enum Key {
    /// A character, pressed and released together (both UTF-16 units of a surrogate pair).
    Char(char),
    Down(u16),
    Up(u16),
}

struct Keystroke {
    key: Key,
    /// `InputHub::switches` when it arrived: it is dropped once remote input was switched since.
    switches: u64,
}

#[derive(Default)]
struct Waiting {
    keys: VecDeque<Keystroke>,
    /// Virtual keys whose press was taken and whose release has not come yet.
    pressed: HashSet<u16>,
    /// Something did not fit; nothing new is taken until `keys` is empty.
    overflowed: bool,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    waiting: Mutex<Waiting>,
    wake: Condvar,
}

/// Types one session's keys, in the order they came, on a thread of its own.
pub(crate) struct Typist {
    shared: Arc<Shared>,
    hub: Arc<InputHub>,
}

impl Typist {
    pub(super) fn start(
        processor: Arc<Mutex<HostInputProcessor>>,
        hub: Arc<InputHub>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let typist = Self {
            shared: Arc::default(),
            hub: Arc::clone(&hub),
        };
        let shared = Arc::clone(&typist.shared);
        let spawned = thread::Builder::new()
            .name("synk-typing".to_string())
            .spawn(move || run(&shared, &processor, &hub, &*clock));
        if let Err(err) = spawned {
            error!(error = %err, "could not start the typing thread; keys from the phone are ignored");
            typist.close();
        }
        typist
    }

    /// Queue the keys of one frame; never waits. A frame that does not fit is dropped whole, and
    /// so is what follows until everything waiting is typed: later text or backspaces would
    /// otherwise land behind a hole. The release of a key whose press was taken always fits.
    pub(crate) fn push(&self, frame: &KeyEventFrame) {
        let switches = self.hub.switches();
        let mut waiting = lock(&self.shared.waiting);
        if waiting.closed {
            return;
        }
        waiting.overflowed &= !waiting.keys.is_empty();
        let wanted = frame.text.chars().count().max(1);
        let vk = frame.virtual_key;
        let owed_release = frame.text.is_empty() && !frame.is_down && waiting.pressed.contains(&vk);
        if !owed_release && (waiting.overflowed || waiting.keys.len() + wanted > MAX_WAITING) {
            if !waiting.overflowed {
                waiting.overflowed = true;
                warn!(
                    waiting = waiting.keys.len(),
                    "too much text from the phone is waiting to be typed; dropping what follows"
                );
            }
            return;
        }
        if frame.text.is_empty() {
            let key = if frame.is_down {
                waiting.pressed.insert(vk);
                Key::Down(vk)
            } else {
                waiting.pressed.remove(&vk);
                Key::Up(vk)
            };
            waiting.keys.push_back(Keystroke { key, switches });
        } else {
            let keys = frame.text.chars().map(|c| Keystroke {
                key: Key::Char(c),
                switches,
            });
            waiting.keys.extend(keys);
        }
        drop(waiting);
        self.shared.wake.notify_one();
    }

    /// Drop everything that waits and take nothing more. What is held down stays the processor's
    /// to release (`release_all`).
    pub(crate) fn close(&self) {
        let mut waiting = lock(&self.shared.waiting);
        waiting.closed = true;
        waiting.keys = VecDeque::new();
        drop(waiting);
        self.shared.wake.notify_one();
    }
}

impl Drop for Typist {
    fn drop(&mut self) {
        self.close();
    }
}

/// The next key, once there is one; `None` when the typist is closed.
fn next(shared: &Shared) -> Option<Keystroke> {
    let mut waiting = shared
        .wake
        .wait_while(lock(&shared.waiting), |w| !w.closed && w.keys.is_empty())
        .unwrap_or_else(PoisonError::into_inner);
    waiting.keys.pop_front()
}

/// Windows refused a key (a UAC prompt, the lock screen): what waits behind it goes too. Typed once
/// Windows takes input again it would land behind a hole, or in whatever is in front by then.
fn drop_presses(shared: &Shared) {
    let mut waiting = lock(&shared.waiting);
    waiting.keys.retain(|k| matches!(k.key, Key::Up(_)));
}

fn run(shared: &Shared, processor: &Mutex<HostInputProcessor>, hub: &InputHub, clock: &dyn Clock) {
    let mut due = clock.now();
    while let Some(Keystroke { key, switches }) = next(shared) {
        // With remote input off only releases go through, so a held key can be let go.
        let is_dropped = || !matches!(key, Key::Up(_)) && !hub.accepts(switches);
        if is_dropped() {
            continue;
        }
        loop {
            let left = due.saturating_duration_since(clock.now());
            if left.is_zero() {
                break;
            }
            clock.sleep(left);
        }
        if lock(&shared.waiting).closed {
            return;
        }
        if is_dropped() {
            continue;
        }
        let enabled = hub.accepts(switches);
        let mut processor = lock(processor);
        let failures = processor.failures();
        match key {
            Key::Char(c) => processor.key_event(c.encode_utf8(&mut [0; 4]), 0, true, enabled),
            Key::Down(vk) => processor.key_event("", vk, true, enabled),
            Key::Up(vk) => processor.key_event("", vk, false, enabled),
        }
        let refused = processor.failures() > failures;
        drop(processor);
        if refused {
            drop_presses(shared);
        }
        // Text still being typed is input that arrives, also long after its frame came.
        hub.note_key();
        // A key's release may follow its press at once.
        if !matches!(key, Key::Down(_)) {
            let gap = if hub.types_slower() { SLOW_GAP } else { GAP };
            due = clock.now() + gap;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use synk_core::host_input::InputSink;
    use synk_core::protocol::InputState;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    };

    use super::*;

    const VK_RETURN: u16 = 0x0D;
    const VK_SHIFT: u16 = 0x10;
    const VK_BACK: u16 = 0x08;

    /// A clock that moves only when the typing thread sleeps; while `held`, a sleep does not end.
    #[derive(Clone)]
    struct FakeClock(Arc<(Mutex<ClockState>, Condvar)>);

    struct ClockState {
        now: Instant,
        held: bool,
        sleeping: bool,
    }

    impl FakeClock {
        fn new() -> Self {
            let state = ClockState {
                now: Instant::now(),
                held: false,
                sleeping: false,
            };
            Self(Arc::new((Mutex::new(state), Condvar::new())))
        }

        fn change(&self, change: impl FnOnce(&mut ClockState)) {
            change(&mut lock(&self.0 .0));
            self.0 .1.notify_all();
        }

        fn hold(&self, held: bool) {
            self.change(|state| state.held = held);
        }

        fn advance(&self, time: Duration) {
            self.change(|state| state.now += time);
        }

        fn is_sleeping(&self) -> bool {
            lock(&self.0 .0).sleeping
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            lock(&self.0 .0).now
        }

        fn sleep(&self, time: Duration) {
            self.change(|state| state.sleeping = true);
            let mut state = self
                .0
                 .1
                .wait_while(lock(&self.0 .0), |state| state.held)
                .unwrap();
            state.now += time;
            state.sleeping = false;
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Event {
        Unit(u16, bool),
        Key(u16, bool),
        Mouse,
    }

    fn event(input: &INPUT) -> Event {
        if input.r#type != INPUT_KEYBOARD {
            return Event::Mouse;
        }
        // SAFETY: the `type` field says the keyboard member was initialised.
        let ki = unsafe { input.Anonymous.ki };
        let up = ki.dwFlags & KEYEVENTF_KEYUP != 0;
        if ki.dwFlags & KEYEVENTF_UNICODE != 0 {
            Event::Unit(ki.wScan, up)
        } else {
            Event::Key(ki.wVk, up)
        }
    }

    type Calls = Arc<Mutex<Vec<(Instant, Vec<Event>)>>>;

    /// Records every sink call with the clock's time, after refusing as many as it is told to.
    struct Recorder(FakeClock, Calls, Arc<AtomicUsize>);

    impl InputSink for Recorder {
        fn inject(&mut self, inputs: &[INPUT]) -> u32 {
            let refuse = |left: usize| left.checked_sub(1);
            if (self
                .2
                .try_update(Ordering::SeqCst, Ordering::SeqCst, refuse))
            .is_ok()
            {
                return 0;
            }
            let events = inputs.iter().map(event).collect();
            lock(&self.1).push((self.0.now(), events));
            u32::try_from(inputs.len()).unwrap()
        }
    }

    struct Rig {
        clock: FakeClock,
        calls: Calls,
        refuse: Arc<AtomicUsize>,
        processor: Arc<Mutex<HostInputProcessor>>,
        hub: Arc<InputHub>,
        typist: Typist,
        started: Instant,
    }

    impl Rig {
        fn new() -> Self {
            let clock = FakeClock::new();
            let calls = Calls::default();
            let refuse = Arc::new(AtomicUsize::new(0));
            let sink = Recorder(clock.clone(), Arc::clone(&calls), Arc::clone(&refuse));
            let processor = Arc::new(Mutex::new(HostInputProcessor::new(Box::new(sink))));
            let hub = Arc::new(InputHub::new(true, 1.0));
            let typist = Typist::start(
                Arc::clone(&processor),
                Arc::clone(&hub),
                Arc::new(clock.clone()),
            );
            let started = clock.now();
            Self {
                clock,
                calls,
                refuse,
                processor,
                hub,
                typist,
                started,
            }
        }

        fn text(&self, text: &str) {
            self.typist.push(&KeyEventFrame {
                text: text.into(),
                virtual_key: 0,
                is_down: true,
            });
        }

        fn key(&self, virtual_key: u16, is_down: bool) {
            self.typist.push(&KeyEventFrame {
                text: String::new(),
                virtual_key,
                is_down,
            });
        }

        fn tap(&self, vk: u16) {
            self.key(vk, true);
            self.key(vk, false);
        }

        fn count(&self) -> usize {
            lock(&self.calls).len()
        }

        fn wait_for_calls(&self, count: usize) -> Vec<(Instant, Vec<Event>)> {
            wait_for("the sink calls", || self.count() >= count);
            lock(&self.calls).clone()
        }

        fn events(&self, calls: usize) -> Vec<Vec<Event>> {
            let calls = self.wait_for_calls(calls);
            calls.into_iter().map(|(_, events)| events).collect()
        }

        /// Type `text` until its first character is out and the gap after it runs, held open.
        fn stop_in_the_gap_of(&self, text: &str) {
            self.clock.hold(true);
            self.text(text);
            wait_for("the gap", || self.clock.is_sleeping());
        }

        /// Everything queued before this is typed or dropped: a key pressed after it is out.
        fn finish(&self) -> Vec<Vec<Event>> {
            self.hub.set_enabled(true);
            self.tap(VK_RETURN);
            let last = vec![Event::Key(VK_RETURN, true)];
            wait_for("the last key", || {
                lock(&self.calls).last().is_some_and(|(_, e)| *e == last)
            });
            self.events(0)
        }
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn typed(c: char) -> Vec<Event> {
        c.encode_utf16(&mut [0; 2])
            .iter()
            .flat_map(|&unit| [Event::Unit(unit, false), Event::Unit(unit, true)])
            .collect()
    }

    fn press(vk: u16) -> Vec<Event> {
        vec![Event::Key(vk, false)]
    }

    fn release(vk: u16) -> Vec<Event> {
        vec![Event::Key(vk, true)]
    }

    /// T1: one sink call per character, in order, a gap apart; the first, and one after a pause,
    /// at once.
    #[test]
    fn a_text_is_typed_one_character_per_call_with_a_gap_between() {
        let rig = Rig::new();
        let text: String = ('a'..='z').cycle().take(500).collect();
        rig.text(&text);
        let calls = rig.wait_for_calls(500);
        assert_eq!(calls.len(), 500);
        assert_eq!(calls[0].0, rig.started, "the first goes out at once");
        for (c, (_, events)) in text.chars().zip(&calls) {
            assert_eq!(*events, typed(c));
        }
        for pair in calls.windows(2) {
            assert_eq!(pair[1].0 - pair[0].0, Duration::from_millis(1));
        }

        rig.clock.advance(Duration::from_secs(1));
        let pressed_at = rig.clock.now();
        rig.text("x");
        let calls = rig.wait_for_calls(501);
        assert_eq!(
            calls[500].0, pressed_at,
            "a key after a pause does not wait"
        );
    }

    /// A2 of ADVANCED-060: "Type slower" applies at once, also to text that waits, and costs none.
    #[test]
    fn typing_slower_applies_to_the_text_that_waits() {
        let rig = Rig::new();
        rig.stop_in_the_gap_of("abcdef");
        rig.hub.set_types_slower(true);
        rig.clock.hold(false);
        let calls = rig.wait_for_calls(6);
        for (c, (_, events)) in "abcdef".chars().zip(&calls) {
            assert_eq!(*events, typed(c));
        }
        let gaps: Vec<_> = calls.windows(2).map(|p| p[1].0 - p[0].0).collect();
        assert_eq!(gaps[0], GAP, "the gap that ran already");
        assert_eq!(gaps[1..], [Duration::from_millis(10); 4]);
    }

    /// T2: text, backspaces and Enter keep their order; the gap follows a release, not a press.
    #[test]
    fn text_backspaces_and_enter_keep_their_order() {
        let rig = Rig::new();
        rig.text("abc");
        for _ in 0..3 {
            rig.tap(VK_BACK);
        }
        rig.text("de");
        rig.tap(VK_RETURN);
        let mut want: Vec<_> = "abc".chars().map(typed).collect();
        for _ in 0..3 {
            want.extend([press(VK_BACK), release(VK_BACK)]);
        }
        want.extend("de".chars().map(typed));
        want.extend([press(VK_RETURN), release(VK_RETURN)]);
        assert_eq!(rig.events(want.len()), want);

        let calls = lock(&rig.calls).clone();
        for pair in calls.windows(2) {
            let after_press = matches!(pair[0].1[0], Event::Key(_, false));
            let gap = pair[1].0 - pair[0].0;
            let want = if after_press { Duration::ZERO } else { GAP };
            assert_eq!(gap, want);
        }
    }

    /// T3.
    #[test]
    fn a_surrogate_pair_is_one_keystroke() {
        let rig = Rig::new();
        rig.text("a\u{1F600}b");
        let want: Vec<_> = "a\u{1F600}b".chars().map(typed).collect();
        assert_eq!(want[1].len(), 4);
        assert_eq!(rig.events(3), want);
    }

    /// T4, and T7's half of it: in the gap neither the pointer nor the reader of frames waits.
    #[test]
    fn the_pointer_and_new_frames_pass_while_a_text_is_typed() {
        let rig = Rig::new();
        rig.stop_in_the_gap_of(&"a".repeat(300));
        {
            let mut processor = rig
                .processor
                .try_lock()
                .expect("the processor is free in a gap");
            let packet = InputState {
                dx: 80,
                ..InputState::default()
            };
            processor.apply(1, &packet, 1.0, true);
            assert!(processor.flush());
            drop(processor);
        }
        // Would hang here if a push waited for the gap.
        rig.text("b");
        assert_eq!(rig.events(0), [typed('a'), vec![Event::Mouse]]);
        rig.clock.hold(false);
        assert_eq!(rig.wait_for_calls(302).len(), 302);
    }

    /// T5: switching remote input off drops what waits for good, also when it is on again before
    /// the typing thread looks, and a held key is still let go.
    #[test]
    fn switching_input_off_drops_what_waits_and_lets_held_keys_go() {
        for on_again in [false, true] {
            let rig = Rig::new();
            rig.key(VK_SHIFT, true);
            rig.stop_in_the_gap_of("abc");
            rig.key(VK_SHIFT, false);
            rig.text("def");
            rig.hub.set_enabled(false);
            rig.text("while off");
            if on_again {
                rig.hub.set_enabled(true);
            }
            rig.clock.hold(false);
            let want = [
                press(VK_SHIFT),
                typed('a'),
                release(VK_SHIFT),
                press(VK_RETURN),
                release(VK_RETURN),
            ];
            assert_eq!(rig.finish(), want);
        }
    }

    /// What Windows refuses ends the text: nothing after it is typed behind the hole, but a held key
    /// is let go and the next text comes through.
    #[test]
    fn a_refused_key_takes_what_waits_behind_it_along() {
        let rig = Rig::new();
        rig.key(VK_SHIFT, true);
        rig.stop_in_the_gap_of("abc");
        rig.text("def");
        rig.key(VK_SHIFT, false);
        rig.refuse.store(1, Ordering::SeqCst);
        rig.clock.hold(false);
        let want = [press(VK_SHIFT), typed('a'), release(VK_SHIFT)];
        assert_eq!(rig.events(3), want);
        rig.text("next");
        assert_eq!(
            rig.events(7)[3..],
            ["n", "e", "x", "t"].map(|c| typed(c.parse().unwrap()))
        );
    }

    /// T5: a session that ends types nothing more and holds nothing.
    #[test]
    fn a_closed_typist_types_nothing_more_and_nothing_stays_held() {
        let rig = Rig::new();
        rig.key(VK_SHIFT, true);
        rig.stop_in_the_gap_of("abc");
        rig.typist.close();
        lock(&rig.processor).release_all();
        rig.text("late");
        rig.clock.hold(false);
        // The thread, and with it its share of the processor, is gone.
        wait_for("the thread to end", || {
            Arc::strong_count(&rig.processor) == 1
        });
        assert_eq!(
            rig.events(0),
            [press(VK_SHIFT), typed('a'), release(VK_SHIFT)]
        );
    }

    /// The same before `release_all`, as when another phone takes over: the key waiting out the
    /// gap is not typed either.
    #[test]
    fn closing_in_a_gap_drops_the_key_that_waits_it_out() {
        let rig = Rig::new();
        rig.stop_in_the_gap_of("abc");
        rig.typist.close();
        rig.clock.hold(false);
        wait_for("the thread to end", || {
            Arc::strong_count(&rig.processor) == 1
        });
        assert_eq!(rig.events(0), [typed('a')]);
    }

    /// T6: in frames as the phone cuts them.
    #[test]
    fn five_thousand_characters_arrive_whole() {
        let rig = Rig::new();
        let text: String = ('!'..='~').cycle().take(5000).collect();
        rig.text(&text[..4096]);
        rig.text(&text[4096..]);
        let want: Vec<_> = text.chars().map(typed).collect();
        assert_eq!(rig.events(5000), want);
    }

    /// Beyond the bound a frame is dropped whole, with all that follows until the rest is typed;
    /// a held key's release is not.
    #[test]
    fn a_full_queue_drops_whole_frames_but_no_owed_release() {
        let rig = Rig::new();
        rig.key(VK_SHIFT, true);
        rig.stop_in_the_gap_of("aa");
        rig.text(&"b".repeat(MAX_WAITING - 1));
        rig.text("cc");
        rig.text("d");
        rig.tap(VK_BACK);
        rig.key(VK_SHIFT, false);
        rig.clock.hold(false);
        let calls = rig.events(3 + MAX_WAITING);
        assert_eq!(calls[MAX_WAITING + 1], typed('b'));
        assert_eq!(calls[MAX_WAITING + 2], release(VK_SHIFT));
        rig.text("e");
        let calls = rig.events(4 + MAX_WAITING);
        assert_eq!(calls[MAX_WAITING + 3..], [typed('e')]);
    }

    /// Text still being typed counts as arriving input.
    #[test]
    fn typing_counts_as_input() {
        let rig = Rig::new();
        assert_eq!(rig.hub.since_last_input(), None);
        rig.text("a");
        wait_for("the note", || rig.hub.since_last_input().is_some());
    }
}
