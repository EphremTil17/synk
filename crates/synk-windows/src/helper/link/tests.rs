//! The link, its sink and the administrator step against a fake injector on a real pipe of this
//! test's own. Nothing here reads the real state key, starts a service, raises a prompt or injects
//! input: the registry reader, the service, the elevation and `SendInput` are all fakes.

use std::fs;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicUsize};

use synk_core::host_input::HostInputProcessor;
use synk_core::protocol::{InputState, MODIFIER_CTRL};
use synk_helper::security::Descriptor;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_UNLIMITED_INSTANCES,
};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT_KEYBOARD, INPUT_MOUSE, VK_CONTROL, VK_SHIFT,
};
use wire::{Button, HEAD_LEN, MAX_RECORDS, RECORD_LEN};

use super::*;
use crate::daemon::input::tests::allocations;

const SID: &str = "S-1-5-21-1-2-3-1001";
const LEFT_DOWN: Event = Event::Button {
    button: Button::Left,
    up: false,
};
const LEFT_UP: Event = Event::Button {
    button: Button::Left,
    up: true,
};

/// What the fake injector does with the next frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    Accept,
    Refuse,
    /// Accept only this many events.
    Partly(u16),
    /// Read the frame and never answer.
    Silence,
    /// Read the frame and end the connection.
    Hang,
}

/// A service with its injector: everything it was sent, and what it is told to do.
pub(crate) struct Fake {
    pipe: String,
    reply: Mutex<Reply>,
    /// The first byte of the hello's answer.
    protocol: AtomicU8,
    /// Answer no hello.
    deaf: AtomicBool,
    /// Every accepted event, and what the injector released when a connection ended.
    injected: Mutex<Vec<Event>>,
    released: Mutex<Vec<Event>>,
    frames: AtomicUsize,
    connections: AtomicUsize,
    /// The live connection's pipe handle, for `cut`.
    live: Mutex<Option<isize>>,
    starts: AtomicUsize,
    installed: Mutex<Option<u32>>,
}

fn pipe_name() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(r"\\.\pipe\SynkLinkTest-{}-{number}", std::process::id())
}

/// A new server end, connected once `accept` returns. This user owns it outright: left to Windows,
/// the pipe of an elevated test run would belong to the Administrators group.
fn instance(name: &str) -> Pipe {
    let user = security::user_sid().unwrap();
    let descriptor = Descriptor::from_sddl(&format!("O:{user}D:P(A;;GA;;;{user})")).unwrap();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap(),
        lpSecurityDescriptor: descriptor.as_ptr(),
        bInheritHandle: 0,
    };
    // SAFETY: a NUL-terminated name; the attributes outlive the call.
    let handle = unsafe {
        CreateNamedPipeW(
            synk_helper::wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            &raw const attributes,
        )
    };
    assert_ne!(handle, INVALID_HANDLE_VALUE);
    // SAFETY: just created, and owned by nothing else.
    Pipe::from_handle(unsafe { OwnedHandle::from_raw_handle(handle) }).unwrap()
}

fn accept(pipe: &Pipe) {
    let handle = pipe.as_handle().as_raw_handle();
    // SAFETY: an unnamed event, closed on drop; an all-zero OVERLAPPED is a valid empty one, and it
    // lives until the call has completed.
    unsafe {
        let event = OwnedHandle::from_raw_handle(CreateEventW(null(), 1, 0, null()));
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = event.as_raw_handle();
        if ConnectNamedPipe(handle, &raw mut ov) == 0 {
            let err = io::Error::last_os_error();
            if is_win32(&err, ERROR_IO_PENDING) {
                let mut unused = 0;
                assert_ne!(
                    GetOverlappedResult(handle, &raw const ov, &raw mut unused, 1),
                    0
                );
            } else {
                assert!(is_win32(&err, ERROR_PIPE_CONNECTED), "{err}");
            }
        }
    }
}

impl Fake {
    /// Serve a pipe of its own until the tests end.
    pub(crate) fn new() -> Arc<Self> {
        let fake = Self::silent();
        fake.serve();
        fake
    }

    /// One whose service does not answer: no pipe yet.
    fn silent() -> Arc<Self> {
        Arc::new(Self {
            pipe: pipe_name(),
            reply: Mutex::new(Reply::Accept),
            protocol: AtomicU8::new(PROTOCOL),
            deaf: AtomicBool::new(false),
            injected: Mutex::default(),
            released: Mutex::default(),
            frames: AtomicUsize::new(0),
            connections: AtomicUsize::new(0),
            live: Mutex::new(None),
            starts: AtomicUsize::new(0),
            installed: Mutex::new(Some(REVISION)),
        })
    }

    fn serve(self: &Arc<Self>) {
        let mut pipe = instance(&self.pipe);
        let fake = Arc::clone(self);
        std::thread::spawn(move || loop {
            accept(&pipe);
            let mut connected = std::mem::replace(&mut pipe, instance(&fake.pipe));
            let fake = Arc::clone(&fake);
            std::thread::spawn(move || {
                let mut held = Vec::new();
                *lock(&fake.live) = Some(connected.as_handle().as_raw_handle() as isize);
                fake.inject(&mut connected, &mut held);
                let mut live = lock(&fake.live);
                if *live == Some(connected.as_handle().as_raw_handle() as isize) {
                    *live = None;
                }
                drop(connected);
                drop(live);
                lock(&fake.released).append(&mut held);
            });
        });
    }

    /// The injector's life: the hello, then frames until the connection ends. `held` is what its
    /// accepted presses hold.
    fn inject(&self, pipe: &mut Pipe, held: &mut Vec<Event>) {
        let forever = Instant::now() + Duration::from_mins(5);
        let mut hello = [0u8];
        if pipe.read_exact(&mut hello, forever).is_err() {
            return;
        }
        if self.deaf.load(Ordering::SeqCst) {
            let _ = pipe.read_exact(&mut hello, forever);
            return;
        }
        self.connections.fetch_add(1, Ordering::SeqCst);
        let ours = self.protocol.load(Ordering::SeqCst);
        if pipe.write_all(&[ours], forever).is_err() || hello[0] != ours {
            return;
        }
        loop {
            let mut head = [0u8; HEAD_LEN];
            if pipe.read_exact(&mut head, forever).is_err() {
                return;
            }
            let count = wire::record_count(head).expect("a valid frame");
            let mut records = vec![0u8; count * RECORD_LEN];
            pipe.read_exact(&mut records, forever).unwrap();
            let events: Vec<Event> = records
                .as_chunks::<RECORD_LEN>()
                .0
                .iter()
                .map(|record| Event::decode(record).expect("a valid record"))
                .collect();
            self.frames.fetch_add(1, Ordering::SeqCst);
            let reply = *lock(&self.reply);
            let accepted = match reply {
                Reply::Accept => u16::try_from(count).unwrap(),
                Reply::Refuse => 0,
                Reply::Partly(some) => some,
                Reply::Silence => {
                    let _ = pipe.read_exact(&mut head, forever);
                    return;
                }
                Reply::Hang => return,
            };
            for event in &events[..usize::from(accepted)] {
                if let Some((release, up)) = release_of(*event) {
                    held.retain(|other| *other != release);
                    if !up {
                        held.push(release);
                    }
                }
            }
            lock(&self.injected).extend(&events[..usize::from(accepted)]);
            if pipe.write_all(&accepted.to_le_bytes(), forever).is_err() {
                return;
            }
        }
    }

    pub(crate) fn system(self: &Arc<Self>) -> HelperSystem {
        let (reader, service) = (Arc::clone(self), Arc::clone(self));
        HelperSystem {
            installed: Box::new(move || *lock(&reader.installed)),
            start_service: Box::new(move || {
                service.starts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            pipe: self.pipe.clone(),
            pipe_owner: security::user_sid().unwrap(),
            user: SID.to_owned(),
            shipped_exe: PathBuf::from("no shipped helper"),
            installed_exe: PathBuf::from("no installed helper"),
            timing: Timing {
                attempt: Duration::from_millis(400),
                again: Duration::from_millis(10),
                first_retry: Duration::from_millis(100),
                retry: Duration::from_millis(200),
                starting: Duration::from_millis(200),
                linger: Duration::from_millis(300),
                ..Timing::REAL
            },
        }
    }

    pub(crate) fn injected_count(&self) -> usize {
        lock(&self.injected).len()
    }

    /// End the live connection, as the service does when it stops.
    fn cut(&self) {
        let live = lock(&self.live);
        let pipe = live.expect("a live connection") as HANDLE;
        // SAFETY: the injector's thread closes the pipe only after it took it out of `live`.
        assert_ne!(unsafe { DisconnectNamedPipe(pipe) }, 0);
        drop(live);
    }

    fn set_reply(&self, reply: Reply) {
        *lock(&self.reply) = reply;
    }

    fn install(&self, revision: Option<u32>) {
        *lock(&self.installed) = revision;
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// The release that undoes `event`, and whether `event` is itself one.
fn release_of(event: Event) -> Option<(Event, bool)> {
    match event {
        Event::Button { button, up } => Some((Event::Button { button, up: true }, up)),
        Event::Unicode { unit, up } => Some((Event::Unicode { unit, up: true }, up)),
        Event::Key {
            vk,
            scan,
            extended,
            up,
        } => Some((
            Event::Key {
                vk,
                scan,
                extended,
                up: true,
            },
            up,
        )),
        _ => None,
    }
}

/// Stands for `SendInput`: records each call.
#[derive(Clone, Default)]
struct Local {
    calls: Arc<Mutex<Vec<Vec<Event>>>>,
    refuse: Arc<AtomicBool>,
}

impl InputSink for Local {
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        let events = inputs.iter().map(|input| Event::from_input(input).unwrap());
        lock(&self.calls).push(events.collect());
        if self.refuse.load(Ordering::SeqCst) {
            0
        } else {
            u32::try_from(inputs.len()).unwrap()
        }
    }
}

impl Local {
    fn events(&self) -> Vec<Event> {
        lock(&self.calls).concat()
    }
}

#[track_caller]
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn start(system: HelperSystem) -> Arc<HelperLink> {
    HelperLink::start(system, || {}).unwrap()
}

fn is_up(link: &HelperLink) -> bool {
    link.view().state == LinkState::Up
}

/// A link that is up on `fake`, for a live session.
fn linked(fake: &Arc<Fake>) -> Arc<HelperLink> {
    let link = start(fake.system());
    link.note_session(Some(1), true);
    wait_for("the link", || is_up(&link));
    link
}

fn moves(count: usize) -> Vec<Event> {
    (0..count)
        .map(|at| Event::Move {
            dx: i32::try_from(at).unwrap(),
            dy: -1,
        })
        .collect()
}

fn inputs(events: &[Event]) -> Vec<INPUT> {
    events.iter().map(|event| event.to_input()).collect()
}

fn key(vk: u16, up: bool, events: &[Event]) -> bool {
    events.iter().any(
        |event| matches!(event, Event::Key { vk: v, up: u, .. } if u16::from(*v) == vk && *u == up),
    )
}

#[test]
fn input_goes_to_the_injector_and_what_it_refuses_goes_to_sendinput_once() {
    let fake = Fake::new();
    let link = linked(&fake);
    let local = Local::default();
    let mut sink = link.sink(Box::new(local.clone()));
    let events = moves(3);
    assert_eq!(sink.inject(&inputs(&events)), 3);
    assert_eq!(*lock(&fake.injected), events);
    assert!(lock(&local.calls).is_empty());
    assert_eq!(link.view().refusals, None);

    fake.set_reply(Reply::Refuse);
    assert_eq!(sink.inject(&inputs(&events)), 3);
    assert_eq!(*lock(&local.calls), [&events[..]]);
    let first = link.view().refusals.expect("a refusal is noted").first;
    // `SendInput` refuses too (the sign-in screen): the caller learns that nothing went through.
    local.refuse.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(sink.inject(&inputs(&events)), 0);
    let run = link.view().refusals.unwrap();
    assert_eq!(run.first, first, "one run");
    assert!(run.last > first);
    assert!(is_up(&link), "a refusal is an answer, not a broken link");

    fake.set_reply(Reply::Accept);
    assert_eq!(sink.inject(&inputs(&events)), 3);
    assert_eq!(link.view().refusals, None, "accepted again");
    assert_eq!(lock(&local.calls).len(), 2);
}

#[test]
fn a_link_that_broke_before_the_frame_leaves_it_to_sendinput() {
    let fake = Fake::new();
    let link = linked(&fake);
    let local = Local::default();
    let mut sink = link.sink(Box::new(local.clone()));
    fake.cut();
    assert_eq!(sink.inject(&inputs(&[LEFT_DOWN, LEFT_UP])), 2);
    assert_eq!(*lock(&local.calls), [[LEFT_DOWN, LEFT_UP]]);
    assert!(lock(&fake.injected).is_empty());
}

#[test]
fn a_frame_the_injector_may_have_had_is_not_sent_again_and_ends_within_a_second() {
    for (reply, at_least) in [(Reply::Hang, 0), (Reply::Silence, 900)] {
        let fake = Fake::new();
        let link = linked(&fake);
        let local = Local::default();
        let mut sink = link.sink(Box::new(local.clone()));
        fake.set_reply(reply);
        let started = Instant::now();
        assert_eq!(sink.inject(&inputs(&[LEFT_DOWN, LEFT_UP])), 0, "{reply:?}");
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(at_least),
            "{reply:?} {took:?}"
        );
        assert!(took < Duration::from_millis(1_300), "{reply:?} {took:?}");
        assert!(lock(&local.calls).is_empty(), "{reply:?}: a second click");
        assert!(!is_up(&link));
        assert_eq!(sink.inject(&inputs(&moves(1))), 1);
        assert_eq!(*lock(&local.calls), [moves(1)], "later input flows");
    }
}

#[test]
fn a_long_batch_goes_in_frames_and_stops_at_the_first_one_not_fully_accepted() {
    let fake = Fake::new();
    let link = linked(&fake);
    let local = Local::default();
    let mut sink = link.sink(Box::new(local.clone()));
    let events = moves(2 * MAX_RECORDS + 7);
    assert_eq!(sink.inject(&inputs(&events)) as usize, events.len());
    assert_eq!(*lock(&fake.injected), events, "all, in order");
    assert_eq!(fake.frames.load(Ordering::SeqCst), 3);

    lock(&fake.injected).clear();
    fake.set_reply(Reply::Partly(5));
    assert_eq!(sink.inject(&inputs(&events)), 5);
    assert_eq!(*lock(&fake.injected), events[..5]);
    assert_eq!(fake.frames.load(Ordering::SeqCst), 4, "no further frame");
    assert!(lock(&local.calls).is_empty(), "the rest is the caller's");

    // Refused by both: nothing after it may go through either.
    fake.set_reply(Reply::Refuse);
    local.refuse.store(true, Ordering::SeqCst);
    assert_eq!(sink.inject(&inputs(&events)), 0);
    assert_eq!(*lock(&local.calls), [&events[..MAX_RECORDS]]);
}

/// An answer of more events than were sent is no answer.
/// Two batches refused far apart, with the phone idle in between, are two moments and not one long
/// refusal: a prompt that opens an hour after the last refusal must not count as blocked for an hour.
#[test]
fn a_refusal_after_a_long_silence_starts_a_new_run() {
    let fake = Fake::new();
    let link = start(fake.system());
    let blocks = |link: &HelperLink, now| link.view().refuses(None, link.at(now));
    let minute = 60_000;
    link.note_refusal(1);
    link.note_refusal(1 + minute);
    assert!(!blocks(&link, 1 + minute), "a single refusal now");
    link.note_refusal(1_000 + minute);
    assert!(!blocks(&link, 1_000 + minute), "1 s");
    link.note_refusal(2_500 + minute);
    assert!(blocks(&link, 2_500 + minute), "2.5 s without a pause");
}

#[test]
fn an_impossible_answer_breaks_the_link() {
    let deadline = Instant::now() + Duration::from_secs(5);
    let name = pipe_name();
    let mut server = instance(&name);
    let mut connection = Connection {
        pipe: Pipe::open(&name).unwrap(),
        frame: [0; wire::MAX_FRAME],
    };
    server.write_all(&2u16.to_le_bytes(), deadline).unwrap();
    let (may_be_injected, _) = connection
        .exchange(&inputs(&moves(1)), deadline)
        .unwrap_err();
    assert!(may_be_injected);
}

#[test]
fn a_batch_the_pipe_cannot_carry_goes_to_sendinput_whole() {
    #[derive(Clone, Default)]
    struct Count(Arc<Mutex<Vec<usize>>>);
    impl InputSink for Count {
        fn inject(&mut self, inputs: &[INPUT]) -> u32 {
            lock(&self.0).push(inputs.len());
            u32::try_from(inputs.len()).unwrap()
        }
    }

    let fake = Fake::new();
    let link = linked(&fake);
    let local = Count::default();
    let mut sink = link.sink(Box::new(local.clone()));
    let mut batch = inputs(&moves(MAX_RECORDS + 1));
    batch.last_mut().unwrap().Anonymous.mi.dwExtraInfo = 7;
    assert_eq!(sink.inject(&batch) as usize, batch.len());
    assert_eq!(*lock(&local.0), [batch.len()]);
    assert_eq!(fake.frames.load(Ordering::SeqCst), 0);
    assert!(is_up(&link));
}

#[test]
fn two_sessions_share_the_link_and_each_gets_its_own_answers() {
    const BATCHES: i32 = 300;
    let fake = Fake::new();
    let link = linked(&fake);
    let threads: Vec<_> = (0..2u8)
        .map(|who| {
            let mut sink = link.sink(Box::new(Local::default()));
            std::thread::spawn(move || {
                for at in 0..BATCHES {
                    // Batches of different lengths, so a swapped answer shows.
                    let batch = vec![
                        Event::Move {
                            dx: at,
                            dy: i32::from(who)
                        };
                        1 + usize::from(who)
                    ];
                    assert_eq!(sink.inject(&inputs(&batch)) as usize, batch.len());
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let injected = lock(&fake.injected).clone();
    for who in 0..2 {
        let order: Vec<i32> = injected
            .iter()
            .filter_map(|event| match event {
                Event::Move { dx, dy } if *dy == who => Some(*dx),
                _ => None,
            })
            .collect();
        assert_eq!(order.len(), usize::try_from(BATCHES * (1 + who)).unwrap());
        assert!(order.is_sorted());
    }
}

#[test]
fn a_broken_link_comes_back() {
    let fake = Fake::new();
    let link = linked(&fake);
    let local = Local::default();
    let mut sink = link.sink(Box::new(local.clone()));
    fake.set_reply(Reply::Hang);
    assert_eq!(sink.inject(&inputs(&moves(1))), 0);
    assert_eq!(
        link.view().state,
        LinkState::Down,
        "a retry does not hold the notices back"
    );
    fake.set_reply(Reply::Accept);
    wait_for("the link to come back", || is_up(&link));
    assert_eq!(fake.connections(), 2);
    assert_eq!(sink.inject(&inputs(&moves(2))), 2);
    assert_eq!(*lock(&fake.injected), moves(2));
    assert!(lock(&local.calls).is_empty());
}

fn packet(buttons: u8, presses: u8) -> InputState {
    InputState {
        buttons,
        press: [presses, 0, 0],
        ..InputState::default()
    }
}

/// A press through `SendInput` while the link is not up yet is released through the injector.
#[test]
fn a_press_before_the_link_is_up_is_released_after() {
    let fake = Fake::new();
    let link = start(fake.system());
    let local = Local::default();
    let mut processor = HostInputProcessor::new(link.sink(Box::new(local.clone())));
    processor.apply(1, &packet(1, 1), 1.0, true);
    assert!(processor.flush());
    assert_eq!(local.events(), [LEFT_DOWN]);

    link.note_session(Some(1), true);
    wait_for("the link", || is_up(&link));
    processor.apply(2, &packet(0, 1), 1.0, true);
    assert!(processor.flush());
    assert_eq!(*lock(&fake.injected), [LEFT_UP]);
    assert_eq!(local.events(), [LEFT_DOWN]);
}

/// What was held when the link broke is released by the injector, and once more through
/// `SendInput` when the phone lets go; the next click works.
#[test]
fn what_is_held_when_the_link_breaks_is_released_and_the_next_click_works() {
    let fake = Fake::new();
    let mut system = fake.system();
    system.timing.first_retry = Duration::from_mins(5);
    let link = start(system);
    link.note_session(Some(1), true);
    wait_for("the link", || is_up(&link));
    let local = Local::default();
    let mut processor = HostInputProcessor::new(link.sink(Box::new(local.clone())));
    processor.apply(1, &packet(1, 1), 1.0, true);
    processor.flush();
    processor.key_event("", VK_SHIFT, true, true);
    assert!(lock(&local.calls).is_empty());

    fake.cut();
    wait_for("the injector to release", || {
        lock(&fake.released).len() == 2
    });
    let released = lock(&fake.released).clone();
    assert!(released.contains(&LEFT_UP) && key(VK_SHIFT, true, &released));

    processor.key_event("", VK_SHIFT, false, true);
    processor.apply(2, &packet(0, 1), 1.0, true);
    processor.flush();
    assert!(key(VK_SHIFT, true, &local.events()));
    assert_eq!(local.events().last(), Some(&LEFT_UP));
    assert!(!processor.has_owed_releases());

    lock(&local.calls).clear();
    processor.apply(3, &packet(0, 2), 1.0, true);
    processor.flush();
    assert_eq!(local.events(), [LEFT_DOWN, LEFT_UP]);
}

/// I6: while the service starts slowly, input goes to `SendInput` at once.
#[test]
fn input_never_waits_for_the_helper_to_start() {
    let fake = Fake::new();
    fake.deaf.store(true, Ordering::SeqCst);
    let mut system = fake.system();
    system.timing.attempt = Duration::from_secs(3);
    let link = start(system);
    link.note_session(Some(1), true);
    let local = Local::default();
    let mut sink = link.sink(Box::new(local.clone()));
    wait_for("the attempt", || fake.starts.load(Ordering::SeqCst) > 0);
    let started = Instant::now();
    for _ in 0..50 {
        assert_eq!(sink.inject(&inputs(&moves(1))), 1);
    }
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(lock(&local.calls).len(), 50);
}

#[test]
fn ten_thousand_batches_through_the_link_allocate_nothing() {
    let fake = Fake::new();
    let link = linked(&fake);
    let mut processor = HostInputProcessor::new(link.sink(Box::new(Local::default())));
    let step = |processor: &mut HostInputProcessor, seq: u64| {
        let packet = InputState {
            dx: 8,
            wheel_y: if seq.is_multiple_of(50) { 120 } else { 0 },
            ..packet(u8::from(seq % 6 < 3), u8::try_from(seq / 6 % 256).unwrap())
        };
        processor.apply(seq, &packet, 1.0, true);
        assert!(processor.flush());
    };
    step(&mut processor, 1);
    let before = allocations();
    for seq in 2..10_002 {
        step(&mut processor, seq);
    }
    assert_eq!(allocations() - before, 0);
    assert_eq!(fake.frames.load(Ordering::SeqCst), 10_001);
}

/// A10: one batch to the injector and back, over a real pipe between two threads.
#[test]
#[ignore = "a measurement: run it alone, in a release build"]
fn how_long_a_batch_takes() {
    let fake = Fake::new();
    let link = linked(&fake);
    let mut sink = link.sink(Box::new(Local::default()));
    let batch = inputs(&moves(3));
    let mut took: Vec<Duration> = (0..20_000)
        .map(|_| {
            let started = Instant::now();
            assert_eq!(sink.inject(&batch), 3);
            started.elapsed()
        })
        .collect();
    took.sort();
    let (median, p99) = (took[10_000], took[19_800]);
    #[expect(clippy::print_stdout, reason = "the measurement is the point")]
    {
        println!("median {median:?}, p99 {p99:?}, worst {:?}", took[19_999]);
    }
    assert!(median < Duration::from_micros(150), "{median:?}");
    assert!(p99 < Duration::from_millis(1), "{p99:?}");
}

/// Everything about an `INPUT` that Windows looks at.
fn fields(input: &INPUT) -> [usize; 6] {
    // SAFETY: the `type` field tells which union member was initialised.
    unsafe {
        if input.r#type == INPUT_MOUSE {
            let mi = input.Anonymous.mi;
            [
                mi.dx.cast_unsigned() as usize,
                mi.dy.cast_unsigned() as usize,
                mi.mouseData as usize,
                mi.dwFlags as usize,
                mi.time as usize,
                mi.dwExtraInfo,
            ]
        } else {
            assert_eq!(input.r#type, INPUT_KEYBOARD);
            let ki = input.Anonymous.ki;
            [
                usize::from(ki.wVk),
                usize::from(ki.wScan),
                ki.dwFlags as usize,
                ki.time as usize,
                ki.dwExtraInfo,
                0,
            ]
        }
    }
}

/// A1: every `INPUT` that `HostInputProcessor` can produce crosses the pipe unchanged: motion both
/// ways, both wheels, every button, a pinch's Ctrl, every virtual key and text with NUL and
/// surrogates.
#[test]
fn everything_the_input_path_produces_crosses_the_pipe_unchanged() {
    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Vec<SendableInput>>>);
    struct SendableInput(INPUT);
    // SAFETY: an `INPUT` is plain data without pointers.
    unsafe impl Send for SendableInput {}
    impl InputSink for Kept {
        fn inject(&mut self, inputs: &[INPUT]) -> u32 {
            lock(&self.0).extend(inputs.iter().map(|input| SendableInput(*input)));
            u32::try_from(inputs.len()).unwrap()
        }
    }

    let kept = Kept::default();
    let mut processor = HostInputProcessor::new(Box::new(kept.clone()));
    let mut seq = 0;
    let mut apply = |processor: &mut HostInputProcessor, packet: InputState| {
        seq += 1;
        processor.apply(seq, &packet, 3.0, true);
        processor.flush();
    };
    for (dx, dy) in [(8, -8), (i16::MAX, i16::MIN), (i16::MIN, i16::MAX)] {
        apply(
            &mut processor,
            InputState {
                dx,
                dy,
                wheel_x: dx,
                wheel_y: dy,
                ..InputState::default()
            },
        );
    }
    for button in 0..3 {
        let mut press = [0; 3];
        press[button] = 1;
        for buttons in [1 << button, 0] {
            let packet = InputState {
                buttons,
                press,
                ..InputState::default()
            };
            apply(&mut processor, packet);
        }
    }
    let pinch = InputState {
        modifiers: MODIFIER_CTRL,
        wheel_y: 30,
        ..InputState::default()
    };
    apply(&mut processor, pinch);
    apply(&mut processor, InputState::default());
    for vk in 1..=0xFF {
        processor.key_event("", vk, true, true);
        processor.key_event("", vk, false, true);
    }
    processor.key_event("a\0\u{e9}\u{1F600}\u{FFFF}", 0, true, true);

    let mut kinds = [0; 6];
    let mut keys = Vec::new();
    let kept = std::mem::take(&mut *lock(&kept.0));
    for SendableInput(input) in &kept {
        let event = Event::from_input(input).expect("the pipe carries it");
        let back = Event::decode(&event.encode())
            .expect("its own encoding")
            .to_input();
        assert_eq!(back.r#type, input.r#type);
        assert_eq!(fields(&back), fields(input), "{event:?}");
        kinds[match event {
            Event::Move { .. } => 0,
            Event::Wheel(_) => 1,
            Event::HWheel(_) => 2,
            Event::Button { .. } => 3,
            Event::Unicode { .. } => 4,
            Event::Key { vk, .. } => {
                keys.push(vk);
                5
            }
        }] += 1;
    }
    // 4 wheel events with the pinch's, 6 button edges, 6 UTF-16 units down and up, and a down and
    // an up of each key and of the pinch's Ctrl.
    assert_eq!(kinds, [3, 4, 3, 6, 12, 2 * 255 + 2]);
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), 255);
    assert!(keys.contains(&u8::try_from(VK_CONTROL).unwrap()));
}

#[test]
fn a_pipe_that_belongs_to_someone_else_is_never_used() {
    let fake = Fake::new();
    let mut system = fake.system();
    system.pipe_owner = security::SYSTEM_SID.to_owned();
    let link = start(system);
    link.note_session(Some(1), true);
    wait_for("the attempt to fail", || link.row() == Row::Failed);
    assert_eq!(fake.connections(), 0, "not one byte was sent");
}

/// When the link is made and closed: only for a user who has the helper, with a session and
/// remote input on, and a while after the last session.
#[test]
fn the_link_lives_only_while_it_is_wanted() {
    let fake = Fake::new();
    fake.install(None);
    let link = start(fake.system());
    link.note_session(Some(1), true);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "not installed");
    assert_eq!(link.view(), LinkView::default());

    // Installed from another account or another way: the next look finds it.
    fake.install(Some(REVISION));
    link.reread();
    wait_for("the link", || is_up(&link));

    link.note_session(Some(1), false);
    wait_for("remote input off to end it", || !is_up(&link));
    link.note_session(Some(1), true);
    wait_for("remote input on to bring it back", || is_up(&link));

    let ended = Instant::now();
    link.note_session(None, true);
    std::thread::sleep(Duration::from_millis(100));
    assert!(is_up(&link), "a short drop keeps it");
    link.note_session(Some(2), true);
    std::thread::sleep(Duration::from_millis(400));
    assert!(is_up(&link), "the same link for the next session");
    assert_eq!(fake.connections(), 2);
    link.note_session(None, true);
    wait_for("the link to end", || !is_up(&link));
    assert!(ended.elapsed() >= Duration::from_millis(800));

    link.note_session(Some(3), true);
    wait_for("the link", || is_up(&link));
    fake.install(None);
    link.reread();
    wait_for("removal to end it", || !is_up(&link));
    assert_eq!(link.row(), Row::Off);
}

/// `Starting` holds only for a while, and only for a first attempt.
#[test]
fn a_first_attempt_is_starting_for_a_while_and_a_retry_is_not() {
    let fake = Fake::silent();
    let link = start(fake.system());
    assert_eq!(link.view().state, LinkState::Down);
    link.note_session(Some(1), true);
    assert_eq!(link.view().state, LinkState::Starting);
    std::thread::sleep(Duration::from_millis(230));
    assert_eq!(link.view().state, LinkState::Down, "it took too long");
    assert_eq!(link.row(), Row::On, "but it has not failed yet");
    wait_for("the attempt to fail", || link.row() == Row::Failed);
    let starts = fake.starts.load(Ordering::SeqCst);
    wait_for("the retry", || fake.starts.load(Ordering::SeqCst) > starts);
    assert_eq!(link.view().state, LinkState::Down);

    // A new session tries at once.
    link.note_session(Some(2), true);
    assert_eq!(link.view().state, LinkState::Starting);
    fake.serve();
    wait_for("the link", || is_up(&link));
    assert_eq!(link.row(), Row::On, "it answered");
}

#[test]
fn a_helper_with_another_protocol_is_outdated_and_left_alone_until_it_changes() {
    let fake = Fake::new();
    fake.protocol.store(PROTOCOL + 1, Ordering::SeqCst);
    let link = start(fake.system());
    link.note_session(Some(1), true);
    wait_for("the mismatch", || link.row() == Row::Outdated);
    assert_eq!(link.view().state, LinkState::Down);
    let starts = fake.starts.load(Ordering::SeqCst);
    link.note_session(Some(2), true);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(fake.starts.load(Ordering::SeqCst), starts, "no more tries");

    fake.protocol.store(PROTOCOL, Ordering::SeqCst);
    fake.install(Some(REVISION + 1));
    link.reread();
    wait_for("the link", || is_up(&link));
    assert_eq!(link.row(), Row::On, "a newer helper is fine");
}

/// A9: every row of the state table, first match first.
#[test]
fn each_state_has_its_row() {
    let with = |step, installed, failures, mismatch| {
        Control {
            installed,
            step,
            failures,
            mismatch,
            ..Control::default()
        }
        .row()
    };
    for installed in [None, Some(REVISION - 1), Some(REVISION)] {
        for (failures, mismatch) in [(0, false), (2, false), (0, true)] {
            assert_eq!(
                with(Some(true), installed, failures, mismatch),
                Row::TurningOn
            );
            assert_eq!(
                with(Some(false), installed, failures, mismatch),
                Row::TurningOff
            );
            if installed.is_none() {
                assert_eq!(with(None, installed, failures, mismatch), Row::Off);
            }
        }
    }
    assert_eq!(with(None, Some(REVISION), 1, false), Row::Failed);
    assert_eq!(with(None, Some(REVISION - 1), 1, false), Row::Failed);
    assert_eq!(with(None, Some(REVISION - 1), 0, false), Row::Outdated);
    assert_eq!(with(None, Some(REVISION), 0, true), Row::Outdated);
    assert_eq!(with(None, Some(REVISION), 0, false), Row::On);
    assert_eq!(with(None, Some(REVISION + 1), 0, false), Row::On);

    let shown = Row::ALL.map(|row| (row.name(), row.turning_on()));
    assert_eq!(
        shown,
        [
            ("off", None),
            ("on", None),
            ("failed", None),
            ("outdated", None),
            ("working", Some(false)),
            ("working", Some(true)),
        ]
    );
}

/// Helper programs that exist as files only.
struct Exes(PathBuf);

impl Exes {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("synk-link-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exes = Self(dir);
        fs::write(exes.shipped(), "").unwrap();
        fs::write(exes.installed(), "").unwrap();
        exes
    }

    fn shipped(&self) -> PathBuf {
        self.0.join("shipped.exe")
    }

    fn installed(&self) -> PathBuf {
        self.0.join("installed.exe")
    }

    /// A link for a user who has no live session, on `fake` with these programs. Counts the
    /// changes of the row.
    fn link(&self, fake: &Arc<Fake>) -> (Arc<HelperLink>, Arc<AtomicUsize>) {
        let system = HelperSystem {
            shipped_exe: self.shipped(),
            installed_exe: self.installed(),
            ..fake.system()
        };
        let changes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&changes);
        let link = HelperLink::start(system, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        (link.unwrap(), changes)
    }
}

impl Drop for Exes {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A9: turning it on, a second click meanwhile, and turning it off, each with the right program
/// and arguments, and a change of the row told each time.
#[test]
fn turning_the_helper_on_and_off_runs_one_step_at_a_time() {
    let exes = Exes::new("on-off");
    let fake = Fake::new();
    fake.install(None);
    let (link, changes) = exes.link(&fake);
    assert_eq!(link.row(), Row::Off);

    let done = link.run_step(true, |program, arguments| {
        assert_eq!(program, exes.shipped());
        assert_eq!(arguments, format!("--install {SID}"));
        assert_eq!(link.row(), Row::TurningOn);
        let second = link.run_step(false, |_, _| unreachable!("a second prompt"));
        assert_eq!(second, Ok(()));
        assert_eq!(link.row(), Row::TurningOn);
        fake.install(Some(REVISION));
        Elevated::Exited(0)
    });
    assert_eq!(done, Ok(()));
    assert_eq!(link.row(), Row::On);
    assert_eq!(changes.load(Ordering::SeqCst), 2);

    let done = link.run_step(false, |program, arguments| {
        assert_eq!(
            program,
            exes.installed(),
            "the copy only administrators change"
        );
        assert_eq!(arguments, "--uninstall");
        assert_eq!(link.row(), Row::TurningOff);
        fake.install(None);
        Elevated::Exited(0)
    });
    assert_eq!(done, Ok(()));
    assert_eq!(link.row(), Row::Off);
    assert_eq!(changes.load(Ordering::SeqCst), 4);

    // A half-removed helper is removed by the copy beside Synk.
    fake.install(Some(REVISION));
    link.reread();
    fs::remove_file(exes.installed()).unwrap();
    let _ = link.run_step(false, |program, _| {
        assert_eq!(program, exes.shipped());
        Elevated::Exited(0)
    });
}

/// A9: a step that does not go through leaves the state as it was and says why.
#[test]
fn a_step_that_fails_says_why_and_changes_nothing() {
    let exes = Exes::new("fails");
    let fake = Fake::new();
    fake.install(Some(REVISION - 1));
    let (link, _) = exes.link(&fake);
    assert_eq!(link.row(), Row::Outdated);
    let said = |turn_on, ended: Elevated| {
        let said = link.run_step(turn_on, |_, _| ended).unwrap_err();
        assert_eq!(link.row(), Row::Outdated);
        said
    };
    assert_eq!(
        said(true, Elevated::Declined),
        "Windows did not get permission to make the change."
    );
    assert_eq!(
        said(true, Elevated::Failed("no".into())),
        "Windows could not ask for permission: no"
    );
    assert_eq!(
        said(true, Elevated::Exited(ERROR_SERVICE_MARKED_FOR_DELETE)),
        "Restart the PC, then turn it on again."
    );
    assert_eq!(
        said(false, Elevated::Exited(ERROR_SERVICE_MARKED_FOR_DELETE)),
        "Restart the PC, then turn it off again."
    );
    let denied = io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.cast_signed());
    assert_eq!(
        said(true, Elevated::Exited(ERROR_ACCESS_DENIED)),
        format!("Windows could not set up the helper: {denied}")
    );
    assert_eq!(
        said(false, Elevated::Exited(ERROR_ACCESS_DENIED)),
        format!("Windows could not remove the helper: {denied}")
    );

    fs::remove_file(exes.shipped()).unwrap();
    let missing = link.run_step(true, |_, _| unreachable!("nothing to run"));
    assert_eq!(
        missing.unwrap_err(),
        "synk-helper.exe is missing. Install Synk again."
    );
    assert_eq!(link.row(), Row::Outdated);
}

/// The phone answers the prompt of an update through the link, so the link stays up while the
/// prompt is shown. Once the helper stops its service, nothing starts it again before the step is
/// over; then the new helper is used at once.
#[test]
fn the_link_stays_up_for_the_prompt_and_waits_for_the_step_to_end() {
    let exes = Exes::new("update");
    let fake = Fake::new();
    fake.install(Some(REVISION - 1));
    let (link, _) = exes.link(&fake);
    link.note_session(Some(1), true);
    wait_for("the link", || is_up(&link));
    assert_eq!(link.row(), Row::Outdated, "an older helper is still used");
    let mut sink = link.sink(Box::new(Local::default()));

    let done = link.run_step(true, |_, _| {
        assert!(is_up(&link));
        assert_eq!(sink.inject(&inputs(&[LEFT_DOWN, LEFT_UP])), 2);
        assert_eq!(*lock(&fake.injected), [LEFT_DOWN, LEFT_UP]);
        // Approved: the helper stops its service.
        fake.cut();
        let starts = fake.starts.load(Ordering::SeqCst);
        wait_for("the link to notice", || {
            sink.inject(&inputs(&moves(1)));
            !is_up(&link)
        });
        link.note_session(Some(2), true);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(fake.starts.load(Ordering::SeqCst), starts);
        fake.install(Some(REVISION));
        Elevated::Exited(0)
    });
    assert_eq!(done, Ok(()));
    assert_eq!(link.view().state, LinkState::Starting);
    wait_for("the new helper", || is_up(&link));
    assert_eq!(link.row(), Row::On);

    // Declined: the link that is up stays.
    let connections = fake.connections();
    assert!(link.run_step(true, |_, _| Elevated::Declined).is_err());
    assert!(is_up(&link));
    assert_eq!(fake.connections(), connections);

    // Removed while the phone is idle: the end is noticed without any input.
    let done = link.run_step(false, |_, _| {
        fake.cut();
        fake.install(None);
        Elevated::Exited(0)
    });
    assert_eq!(done, Ok(()));
    assert!(!is_up(&link));
    assert_eq!(link.row(), Row::Off);
}

#[test]
fn repairing_a_helper_that_did_not_answer_brings_it_back() {
    let exes = Exes::new("repair");
    let fake = Fake::silent();
    let (link, _) = exes.link(&fake);
    link.note_session(Some(1), true);
    wait_for("the failure", || link.row() == Row::Failed);
    assert!(link.run_step(true, |_, _| Elevated::Declined).is_err());
    assert_eq!(link.row(), Row::Failed, "declined repairs nothing");
    let done = link.run_step(true, |_, _| {
        fake.serve();
        Elevated::Exited(0)
    });
    assert_eq!(done, Ok(()));
    assert_eq!(link.row(), Row::On);
    wait_for("the link", || is_up(&link));
}
