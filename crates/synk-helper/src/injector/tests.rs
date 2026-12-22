use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

use super::*;
use crate::eventlog::Log;
use crate::pipe::tests::{pair, soon};
use crate::wire::Button;

const CONSENT: &str = r"C:\Windows\System32\consent.exe";

const LEFT_DOWN: Event = Event::Button {
    button: Button::Left,
    up: false,
};
const LEFT_UP: Event = LEFT_DOWN.released();
const CTRL_DOWN: Event = Event::Key {
    vk: 0x11,
    scan: 0x1D,
    extended: false,
    up: false,
};
const CTRL_UP: Event = CTRL_DOWN.released();
const MOVE: Event = Event::Move { dx: 1, dy: 2 };

/// A desktop that records what reaches it.
struct Desk {
    desktop: io::Result<&'static str>,
    front: Option<&'static str>,
    locked: Option<bool>,
    /// How many events the next calls of `SendInput` accept; all once it is empty.
    accept: VecDeque<usize>,
    panic_on_send: bool,
    sent: Vec<Event>,
    notes: Vec<(u32, String)>,
    /// The questions asked and calls made, in order.
    calls: Vec<&'static str>,
}

/// With a log, entries go through that; without one they are recorded at once.
#[derive(Clone)]
struct Fake(Arc<Mutex<Desk>>, Option<Arc<Log>>);

impl Fake {
    fn new() -> Self {
        Self(
            Arc::new(Mutex::new(Desk {
                desktop: Ok(USER_DESKTOP),
                front: Some(r"C:\Windows\explorer.exe"),
                locked: Some(false),
                accept: VecDeque::new(),
                panic_on_send: false,
                sent: Vec::new(),
                notes: Vec::new(),
                calls: Vec::new(),
            })),
            None,
        )
    }

    fn desk(&self) -> MutexGuard<'_, Desk> {
        self.0.lock().unwrap()
    }

    fn injector(&self) -> Injector<Self> {
        Injector::new(self.clone(), CONSENT.into())
    }
}

impl System for Fake {
    fn follow_input_desktop(&mut self) -> io::Result<String> {
        match &self.desk().desktop {
            Ok(name) => Ok((*name).into()),
            Err(err) => Err(err.kind().into()),
        }
    }

    fn program_in_front(&mut self) -> Option<String> {
        let mut desk = self.desk();
        desk.calls.push("front");
        desk.front.map(Into::into)
    }

    fn locked(&mut self) -> Option<bool> {
        let mut desk = self.desk();
        desk.calls.push("locked");
        desk.locked
    }

    fn send(&mut self, inputs: &[INPUT]) -> usize {
        let mut desk = self.desk();
        desk.calls.push("send");
        let accepted = desk.accept.pop_front().unwrap_or(inputs.len());
        desk.sent
            .extend(inputs[..accepted].iter().filter_map(Event::from_input));
        let panics = std::mem::take(&mut desk.panic_on_send);
        drop(desk);
        assert!(!panics, "a bug, as this test wants");
        accepted
    }

    fn note(&mut self, entry: Entry<'static>) {
        if let Some(log) = &self.1 {
            log.note(entry);
        } else {
            let (id, text) = (entry.id(), entry.text());
            self.desk().notes.push((id, text));
        }
    }
}

fn ids(fake: &Fake) -> Vec<u32> {
    fake.desk().notes.iter().map(|note| note.0).collect()
}

/// A2: the whole table, each row on a fresh injector.
#[test]
fn only_the_unlocked_users_desktop_and_the_uac_prompt_get_input() {
    let fronts = [
        (Some(CONSENT), true),
        (Some(r"C:\WINDOWS\system32\CONSENT.EXE"), true),
        (Some(r"C:\x\consent.exe"), false),
        (Some(r"C:\Windows\System32\consent.exe.exe"), false),
        (Some(r"C:\Windows\System32\x\consent.exe"), false),
        (Some(r"C:\Windows\SysWOW64\consent.exe"), false),
        (Some(r"C:\WINDOWS\SYSTEM~1\consent.exe"), false),
        (Some(r"D:\Windows\System32\consent.exe"), false),
        (Some("consent.exe"), false),
        (Some(r"C:\Windows\System32\LogonUI.exe"), false),
        (Some(""), false),
        (None, false),
    ];
    let desktops = [
        "Default",
        "Winlogon",
        "Screen-saver",
        "Winlogon2",
        "winlogon",
        "",
    ];
    for desktop in desktops {
        for locked in [Some(false), Some(true), None] {
            for (front, is_prompt) in fronts {
                let fake = Fake::new();
                {
                    let mut desk = fake.desk();
                    (desk.desktop, desk.locked, desk.front) = (Ok(desktop), locked, front);
                }
                let allowed = match desktop {
                    "Default" => locked != Some(true),
                    "Winlogon" => is_prompt && locked == Some(false),
                    _ => false,
                };
                let row = format!("{desktop} locked={locked:?} {front:?}");
                let accepted = fake.injector().inject(&[MOVE, LEFT_DOWN]);
                assert_eq!(accepted, if allowed { 2 } else { 0 }, "{row}");
                let sent: &[Event] = if allowed { &[MOVE, LEFT_DOWN] } else { &[] };
                assert_eq!(fake.desk().sent, sent, "{row}");
            }
        }
    }
}

/// The lock state decides last, so that as little time as possible lies between it and the input.
#[test]
fn on_the_secure_desktop_the_lock_state_is_the_last_question() {
    let fake = Fake::new();
    fake.desk().desktop = Ok(SECURE_DESKTOP);
    fake.desk().front = Some(CONSENT);
    let mut injector = fake.injector();
    for _ in 0..2 {
        fake.desk().calls.clear();
        assert_eq!(injector.inject(&[MOVE]), 1);
        assert_eq!(fake.desk().calls, ["front", "locked", "send"], "asked anew");
    }
}

#[test]
fn a_desktop_that_cannot_be_followed_gets_nothing_and_is_noted_once() {
    let fake = Fake::new();
    fake.desk().desktop = Err(io::ErrorKind::PermissionDenied.into());
    let mut injector = fake.injector();
    assert_eq!(injector.inject(&[MOVE]), 0);
    assert_eq!(injector.inject(&[MOVE]), 0);
    assert_eq!(fake.desk().sent, []);
    assert_eq!(ids(&fake), [1]);
}

/// A2: what this injector pressed it may always let go; nothing else rides along.
#[test]
fn a_release_of_its_own_press_is_never_refused_and_carries_nothing() {
    let fake = Fake::new();
    let mut injector = fake.injector();
    assert_eq!(injector.inject(&[LEFT_DOWN, CTRL_DOWN]), 2);
    fake.desk().desktop = Ok(SECURE_DESKTOP);
    fake.desk().locked = Some(true);
    fake.desk().sent.clear();
    let right_up = Event::Button {
        button: Button::Right,
        up: true,
    };
    for (why, batch) in [
        ("with a move", &[LEFT_UP, MOVE][..]),
        ("with a press", &[LEFT_UP, LEFT_DOWN]),
        ("with someone else's button", &[LEFT_UP, right_up]),
        ("the same twice", &[LEFT_UP, LEFT_UP]),
        ("a press of what is held", &[CTRL_DOWN]),
        ("a move alone", &[MOVE]),
    ] {
        assert_eq!(injector.inject(batch), 0, "{why}");
    }
    assert_eq!(fake.desk().sent, []);
    // Another scan code: the keyboard layout may have changed meanwhile.
    let ctrl_up = Event::Key {
        vk: 0x11,
        scan: 0,
        extended: false,
        up: true,
    };
    assert_eq!(injector.inject(&[LEFT_UP, ctrl_up]), 2);
    assert_eq!(fake.desk().sent, [LEFT_UP, ctrl_up]);
    assert_eq!(injector.inject(&[LEFT_UP]), 0, "no longer held");
    assert_eq!(injector.held, []);
}

#[test]
fn only_accepted_presses_count_as_held() {
    let fake = Fake::new();
    let mut injector = fake.injector();
    fake.desk().accept = [2, 0].into();
    assert_eq!(injector.inject(&[MOVE, LEFT_DOWN, CTRL_DOWN]), 2);
    assert_eq!(injector.held, [LEFT_DOWN]);
    assert_eq!(injector.inject(&[LEFT_UP]), 0);
    assert_eq!(injector.held, [LEFT_DOWN], "its release was refused");
    assert_eq!(injector.inject(&[LEFT_DOWN]), 1);
    assert_eq!(
        injector.held,
        [LEFT_DOWN],
        "held once however often pressed"
    );
}

#[test]
fn each_visit_to_the_secure_desktop_is_noted_once() {
    let fake = Fake::new();
    let mut injector = fake.injector();
    let visit = |injector: &mut Injector<Fake>, front, locked| {
        fake.desk().desktop = Ok(SECURE_DESKTOP);
        fake.desk().front = front;
        fake.desk().locked = locked;
        injector.inject(&[MOVE]);
        injector.inject(&[MOVE]);
    };
    // The prompt opens: another program is in front for a moment, then the prompt.
    visit(&mut injector, Some(r"C:\x\other.exe"), Some(false));
    visit(&mut injector, Some(CONSENT), Some(false));
    assert_eq!(ids(&fake), [4, 3]);
    assert!(fake.desk().notes[0].1.contains(r"C:\x\other.exe"));

    fake.desk().desktop = Ok(USER_DESKTOP);
    injector.inject(&[MOVE]);
    visit(&mut injector, Some(r"C:\x\other.exe"), Some(false));
    assert_eq!(ids(&fake), [4, 3, 4], "a new visit");

    fake.desk().desktop = Ok(USER_DESKTOP);
    injector.inject(&[MOVE]);
    for locked in [Some(true), None] {
        visit(
            &mut injector,
            Some(r"C:\Windows\System32\LogonUI.exe"),
            locked,
        );
    }
    assert_eq!(ids(&fake), [4, 3, 4], "the lock screen is no news");
}

/// While a prompt opens there is a moment without a window in front. That must not use up the visit's
/// entry, which names the program that kept the input out; and if no program is ever seen, that is
/// said when the visit is over.
#[test]
fn a_moment_without_a_window_does_not_hide_the_program_in_front() {
    let fake = Fake::new();
    let mut injector = fake.injector();
    let front = |front| {
        fake.desk().desktop = Ok(SECURE_DESKTOP);
        fake.desk().front = front;
    };
    let leave = |injector: &mut Injector<Fake>| {
        fake.desk().desktop = Ok(USER_DESKTOP);
        injector.inject(&[MOVE]);
        std::mem::take(&mut fake.desk().notes)
    };

    front(None);
    injector.inject(&[MOVE]);
    front(Some(r"C:\x\other.exe"));
    injector.inject(&[MOVE]);
    injector.inject(&[MOVE]);
    let notes = leave(&mut injector);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].1.contains(r"C:\x\other.exe"), "{notes:?}");

    front(None);
    injector.inject(&[MOVE]);
    front(Some(CONSENT));
    injector.inject(&[MOVE]);
    let notes = leave(&mut injector);
    assert_eq!(notes.len(), 1, "an ordinary prompt: {notes:?}");
    assert_eq!(notes[0].0, 3);

    front(None);
    injector.inject(&[MOVE]);
    injector.inject(&[MOVE]);
    let notes = leave(&mut injector);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].1.contains("unknown"), "{notes:?}");
    assert!(leave(&mut injector).is_empty(), "said once");
}

/// A release that goes out on the lock screen or the Ctrl+Alt+Del menu was not passed on to a
/// prompt, and the log must not say so.
#[test]
fn a_release_on_the_lock_screen_is_not_noted_as_a_prompt() {
    let fake = Fake::new();
    let mut injector = fake.injector();
    injector.inject(&[LEFT_DOWN]);
    fake.desk().desktop = Ok(SECURE_DESKTOP);
    fake.desk().locked = Some(true);
    assert_eq!(injector.inject(&[LEFT_UP]), 1);
    assert_eq!(ids(&fake), []);
}

/// An injector serving its end of a real pipe; the client end, and a stop handle.
fn serving(tag: &str, fake: &Fake) -> (Pipe, OwnedHandle, JoinHandle<()>) {
    let (server, client) = pair(tag);
    // SAFETY: a plain unnamed event, owned by nothing else.
    let service = unsafe {
        use std::os::windows::io::FromRawHandle;
        OwnedHandle::from_raw_handle(CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()))
    };
    let server = server.with_stop(service.try_clone().unwrap());
    let injector = fake.injector();
    let thread = std::thread::spawn(move || serve(server, injector));
    (client, service, thread)
}

fn greet(client: &mut Pipe) {
    client.write_all(&[PROTOCOL], soon()).unwrap();
    let mut answer = [0u8];
    client.read_exact(&mut answer, soon()).unwrap();
    assert_eq!(answer, [PROTOCOL]);
}

fn frame(events: &[Event]) -> Vec<u8> {
    let mut frame = u16::try_from(events.len()).unwrap().to_le_bytes().to_vec();
    frame.extend(events.iter().flat_map(|event| event.encode()));
    frame
}

fn send(client: &mut Pipe, events: &[Event]) -> u16 {
    client.write_all(&frame(events), soon()).unwrap();
    let mut answer = [0u8; 2];
    client.read_exact(&mut answer, soon()).unwrap();
    u16::from_le_bytes(answer)
}

#[test]
fn a_connection_answers_every_frame_with_what_windows_accepted() {
    let fake = Fake::new();
    let (mut client, _service, thread) = serving("frames", &fake);
    greet(&mut client);
    assert_eq!(send(&mut client, &[MOVE; MAX_RECORDS]), 64);
    fake.desk().accept = [1].into();
    assert_eq!(send(&mut client, &[MOVE, LEFT_DOWN]), 1, "partly");
    fake.desk().locked = Some(true);
    assert_eq!(send(&mut client, &[MOVE]), 0, "refused");
    drop(client);
    thread.join().unwrap();
    assert_eq!(fake.desk().sent, [MOVE; 65]);
    assert_eq!(ids(&fake), []);
}

/// Synk gives up on an answer after a second. An Event Log that takes longer delays neither the
/// answers nor, at the end, the releases, and its entries are still written.
#[test]
fn a_slow_event_log_delays_no_answer_and_no_release() {
    const QUICK: Duration = Duration::from_millis(400);
    let mut fake = Fake::new();
    let desk = Arc::clone(&fake.0);
    fake.1 = Some(Arc::new(Log::new(move |entry| {
        std::thread::sleep(Duration::from_millis(1500));
        desk.lock().unwrap().notes.push((entry.id(), entry.text()));
    })));
    let (mut client, _service, thread) = serving("slow-log", &fake);
    // From here on only the injector has the log, as in its real process.
    fake.1 = None;
    greet(&mut client);
    (fake.desk().desktop, fake.desk().front) = (Ok(SECURE_DESKTOP), Some(CONSENT));
    for batch in [[LEFT_DOWN], [MOVE], [MOVE]] {
        let started = Instant::now();
        assert_eq!(send(&mut client, &batch), 1);
        assert!(started.elapsed() < QUICK, "{:?}", started.elapsed());
    }
    let left = Instant::now();
    drop(client);
    while !fake.desk().sent.contains(&LEFT_UP) {
        assert!(left.elapsed() < QUICK, "the release waited for the log");
        std::thread::sleep(Duration::from_millis(5));
    }
    thread.join().unwrap();
    assert_eq!(ids(&fake), [3]);
}

/// A3: hold the left button and Ctrl, end the connection with `end`, and expect both released.
fn released_after(tag: &str, notes: &[u32], end: impl FnOnce(Pipe, &OwnedHandle, &Fake)) {
    let fake = Fake::new();
    let (mut client, service, thread) = serving(tag, &fake);
    greet(&mut client);
    assert_eq!(send(&mut client, &[LEFT_DOWN, CTRL_DOWN]), 2);
    fake.desk().sent.clear();
    end(client, &service, &fake);
    thread.join().unwrap();
    assert_eq!(fake.desk().sent, [LEFT_UP, CTRL_UP], "{tag}");
    assert_eq!(ids(&fake), notes, "{tag}");
}

#[test]
fn everything_held_is_released_when_the_client_leaves() {
    released_after("closed", &[], |client, _, _| drop(client));
}

#[test]
fn everything_held_is_released_when_a_frame_is_cut_off() {
    for (tag, len) in [("cut-head", 1), ("cut-records", 2), ("cut-record", 20)] {
        released_after(tag, &[], |mut client, _, _| {
            client
                .write_all(&frame(&[MOVE, MOVE])[..len], soon())
                .unwrap();
        });
    }
}

#[test]
fn everything_held_is_released_after_an_invalid_frame() {
    let mut bad_record = frame(&[MOVE, LEFT_UP]);
    bad_record[14] = 9;
    for (tag, bytes) in [
        ("count-0", &[0u8, 0][..]),
        ("count-65", &[65, 0]),
        ("bad-record", &bad_record),
    ] {
        released_after(tag, &[2], |mut client, _, _| {
            client.write_all(bytes, soon()).unwrap();
            let err = client.read_exact(&mut [0; 2], soon()).unwrap_err();
            assert_ne!(err.kind(), io::ErrorKind::TimedOut, "ended, not silent");
        });
    }
}

#[test]
fn everything_held_is_released_when_the_service_is_gone() {
    released_after("service", &[], |mut client, service, _| {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: a live event.
        unsafe { SetEvent(service.as_raw_handle() as HANDLE) };
        let err = client.read_exact(&mut [0; 2], soon()).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::TimedOut, "ended by itself");
    });
}

/// The fake takes the move and then panics, as a bug in the injector would.
#[test]
fn everything_held_is_released_after_a_panic() {
    released_after("panic", &[1], |mut client, _, fake| {
        fake.desk().accept = [0].into();
        fake.desk().panic_on_send = true;
        client.write_all(&frame(&[MOVE]), soon()).unwrap();
        let err = client.read_exact(&mut [0; 2], soon()).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::TimedOut, "ended by itself");
    });
}

/// Also while the PC is locked, and also when Windows refuses at first or takes only a part.
#[test]
fn a_refused_release_is_tried_again() {
    released_after("refused", &[], |client, _, fake| {
        let mut desk = fake.desk();
        desk.accept = [0, 0, 1, 0].into();
        (desk.desktop, desk.locked) = (Ok(SECURE_DESKTOP), Some(true));
        drop(desk);
        drop(client);
    });
}

#[test]
fn a_release_that_is_always_refused_ends_after_a_second() {
    let fake = Fake::new();
    let mut injector = fake.injector();
    injector.inject(&[LEFT_DOWN]);
    fake.desk().accept = [0; 1000].into();
    let started = Instant::now();
    injector.release_all();
    let took = started.elapsed();
    assert!(took >= RELEASE_FOR && took < RELEASE_FOR * 2, "{took:?}");
}

#[test]
fn a_client_that_never_says_hello_is_given_up() {
    let fake = Fake::new();
    let (mut client, _service, thread) = serving("silent", &fake);
    let started = Instant::now();
    let limit = started + HELLO_WAIT * 2;
    let err = client.read_exact(&mut [0], limit).unwrap_err();
    assert_ne!(err.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() + Duration::from_millis(100) >= HELLO_WAIT);
    thread.join().unwrap();
    assert_eq!(fake.desk().sent, []);
}

#[test]
fn a_client_with_another_protocol_is_told_this_one_and_sent_away() {
    let fake = Fake::new();
    let (mut client, _service, thread) = serving("protocol", &fake);
    let mut hello = vec![PROTOCOL + 1];
    hello.extend(frame(&[MOVE]));
    client.write_all(&hello, soon()).unwrap();
    let mut answer = [0u8];
    client.read_exact(&mut answer, soon()).unwrap();
    assert_eq!(answer, [PROTOCOL]);
    assert!(client.read_exact(&mut answer, soon()).is_err());
    thread.join().unwrap();
    assert_eq!(fake.desk().sent, []);
}
