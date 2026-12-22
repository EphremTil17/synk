use std::collections::VecDeque;
use std::os::windows::io::{AsHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::TokenSessionId;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, OPEN_EXISTING, SECURITY_ANONYMOUS, SECURITY_CONTEXT_TRACKING,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Threading::CreateEventW;

use super::windows::{identify, pipe_sddl, Windows};
use super::*;
use crate::pipe::tests::soon;
use crate::pipe::Pipe;
use crate::security::{user_sid, Descriptor};
use crate::wide;

const ANNA: &str = "S-1-5-21-1-2-3-1001";
const BEN: &str = "S-1-5-21-1-2-3-1002";
const EVE: &str = "S-1-5-21-1-2-3-1003";

/// A client as the kernel would describe it; an `Err` cannot be identified.
type Client = (u32, Result<(&'static str, u32), io::ErrorKind>);

/// Plays a script of events and records what the service does.
struct Script {
    events: VecDeque<Event>,
    /// The client that got in while the service was going to stop.
    late: Option<Client>,
    /// The session and its user.
    sessions: Vec<(u32, &'static str)>,
    /// Injectors that do not end by themselves.
    stuck: Vec<u32>,
    /// No injector can be started.
    no_injectors: bool,
    did: Vec<String>,
}

enum Event {
    Connect(Client),
    Ends(usize),
    TimesOut,
    Stop,
    Breaks,
}

impl Script {
    fn new(events: impl IntoIterator<Item = Event>) -> Self {
        Self {
            events: events.into_iter().collect(),
            late: None,
            sessions: vec![(1, ANNA), (2, BEN), (3, EVE)],
            stuck: Vec::new(),
            no_injectors: false,
            did: Vec::new(),
        }
    }

    fn run(mut self) -> (io::Result<()>, Vec<String>) {
        let users = [ANNA.to_owned(), BEN.to_owned()];
        let result = serve(&mut self, &users);
        (result, self.did)
    }
}

impl Host for Script {
    type Client = Client;
    type Injector = u32;

    fn next(
        &mut self,
        live: &[Served<Client, u32>],
        timeout: Option<Duration>,
    ) -> io::Result<Happened<Client>> {
        assert_eq!(
            timeout.is_some(),
            live.is_empty(),
            "idle only without injectors"
        );
        match self.events.pop_front().unwrap_or(Event::Stop) {
            Event::Connect(client) => Ok(Happened::Connected(client)),
            Event::Ends(at) => Ok(Happened::Ended(at)),
            Event::TimesOut => Ok(Happened::TimedOut),
            Event::Stop => Ok(Happened::Stop),
            Event::Breaks => Err(io::ErrorKind::Other.into()),
        }
    }

    fn identify(&mut self, client: &Client) -> io::Result<Identity> {
        let (user, session) = client.1?;
        Ok(Identity {
            user: user.into(),
            session,
        })
    }

    fn session_user(&mut self, session: u32) -> io::Result<String> {
        self.sessions
            .iter()
            .find(|(id, _)| *id == session)
            .map(|(_, user)| (*user).into())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn start_injector(&mut self, client: &Client, session: u32) -> io::Result<u32> {
        if self.no_injectors {
            return Err(io::ErrorKind::NotFound.into());
        }
        self.did.push(format!("start {} in {session}", client.0));
        Ok(client.0)
    }

    fn disconnect(&mut self, client: &Client) {
        self.did.push(format!("disconnect {}", client.0));
    }

    fn ended_within(&mut self, injector: &u32, wait: Duration) -> bool {
        assert!(wait <= STOP_WAIT);
        self.did.push(format!("wait {injector}"));
        !self.stuck.contains(injector)
    }

    fn kill(&mut self, injector: &u32) {
        self.did.push(format!("kill {injector}"));
    }

    fn stop_listening(&mut self) -> Option<Client> {
        self.did.push("stop listening".into());
        self.late.take()
    }

    fn stopping(&mut self) {
        self.did.push("stopping".into());
    }

    fn note(&mut self, entry: &Entry<'_>) {
        self.did.push(entry.text());
    }
}

/// A4: each of these clients is refused, for its own reason, and gets no injector.
#[test]
fn a_client_that_may_not_use_the_helper_gets_no_injector() {
    for (why, who, reason) in [
        ("not listed", Ok((EVE, 3)), "not turned on for its user"),
        (
            "listed, on another user's desktop",
            Ok((ANNA, 2)),
            "not the one of its session",
        ),
        ("a service", Ok((ANNA, 0)), "not run in a user's session"),
        ("nobody's session", Ok((ANNA, 9)), "nobody is logged on"),
        (
            "not to be identified",
            Err(io::ErrorKind::PermissionDenied),
            "does not say who runs it",
        ),
    ] {
        let (result, did) = Script::new([Event::Connect((7, who))]).run();
        result.unwrap();
        assert_eq!(did.len(), 2, "{why}: {did:?}");
        assert!(did[0].contains(reason), "{why}: {did:?}");
        assert_eq!(did[1], "stopping", "{why}");
    }
}

#[test]
fn two_users_are_served_side_by_side_in_their_own_sessions() {
    let (result, did) = Script::new([
        Event::Connect((1, Ok((ANNA, 1)))),
        Event::Connect((2, Ok((BEN, 2)))),
        Event::Ends(0),
    ])
    .run();
    result.unwrap();
    assert_eq!(
        did,
        [
            "start 1 in 1",
            "start 2 in 2",
            "stopping",
            "disconnect 2",
            "wait 2"
        ]
    );
}

#[test]
fn a_new_connection_replaces_the_sessions_old_one() {
    let connect = |id| Event::Connect((id, Ok((ANNA, 1))));
    let mut script = Script::new([connect(1), connect(2), connect(3)]);
    script.stuck = vec![2];
    let (result, did) = script.run();
    result.unwrap();
    assert_eq!(
        did[..8],
        [
            "start 1 in 1",
            "disconnect 1",
            "wait 1",
            "start 2 in 1",
            "disconnect 2",
            "wait 2",
            "kill 2",
            "start 3 in 1",
        ]
    );
}

/// A refused client must not push the session's own Synk out.
#[test]
fn a_refused_connection_replaces_nothing() {
    let (_, did) = Script::new([
        Event::Connect((1, Ok((ANNA, 1)))),
        Event::Connect((2, Ok((BEN, 1)))),
    ])
    .run();
    assert_eq!(did[0], "start 1 in 1");
    assert!(did[1].contains("not the one of its session"));
    assert_eq!(did[2..], ["stopping", "disconnect 1", "wait 1"]);
}

/// Synk tries again ten times a second: each reason is written once while the service runs, also
/// when two of them take turns.
#[test]
fn a_repeated_refusal_or_failed_start_is_noted_once() {
    let refused = |who| Event::Connect((1, Ok(who)));
    let clients = (0..50).flat_map(|_| [refused((EVE, 3)), refused((ANNA, 0))]);
    let (_, did) = Script::new(clients).run();
    assert_eq!(did.len(), 3, "{did:?}");
    assert!(did[0].contains("not turned on for its user"));
    assert!(did[1].contains("not run in a user's session"));

    let mut script = Script::new((0..50).map(|_| refused((ANNA, 1))));
    script.no_injectors = true;
    let (_, did) = script.run();
    assert_eq!(did.len(), 2, "{did:?}");
    assert!(did[0].contains("could not be started"));
}

#[test]
fn an_idle_service_stops_unless_a_client_got_in_first() {
    let (result, did) = Script::new([Event::TimesOut]).run();
    result.unwrap();
    assert_eq!(did, ["stop listening", "stopping"]);

    let mut script = Script::new([Event::TimesOut, Event::Ends(0), Event::TimesOut]);
    script.late = Some((5, Ok((ANNA, 1))));
    let (result, did) = script.run();
    result.unwrap();
    assert_eq!(
        did,
        [
            "stop listening",
            "start 5 in 1",
            "stop listening",
            "stopping"
        ]
    );
}

#[test]
fn a_stop_lets_every_injector_release_and_ends_the_stuck_ones() {
    for (last, ok) in [(Event::Stop, true), (Event::Breaks, false)] {
        let mut script = Script::new([
            Event::Connect((1, Ok((ANNA, 1)))),
            Event::Connect((2, Ok((BEN, 2)))),
            last,
        ]);
        script.stuck = vec![1];
        let (result, did) = script.run();
        assert_eq!(result.is_ok(), ok);
        assert_eq!(
            did[2..],
            [
                "stopping",
                "disconnect 1",
                "disconnect 2",
                "wait 1",
                "kill 1",
                "wait 2"
            ]
        );
    }
}

/// A pipe of this test run's own, with the real listening code and this user in the system's place.
fn listening(tag: &str) -> (Windows, String, OwnedHandle) {
    let me = user_sid().unwrap();
    let sddl = pipe_sddl(&me, &[]).replace(";;;SY)", &format!(";;;{me})"));
    listening_as(tag, &sddl)
}

fn listening_as(tag: &str, sddl: &str) -> (Windows, String, OwnedHandle) {
    let name = format!(r"\\.\pipe\SynkHelperTest-{tag}-{}", std::process::id());
    // SAFETY: a plain unnamed event, owned by nothing else.
    let stop = unsafe {
        OwnedHandle::from_raw_handle(CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()))
    };
    let security = Descriptor::from_sddl(sddl).unwrap();
    let host = Windows::new(&name, security, stop.try_clone().unwrap(), None).unwrap();
    (host, name, stop)
}

/// Open `name` with these security flags; `None` when that is refused.
fn open(name: &str, flags: u32) -> Option<OwnedHandle> {
    // SAFETY: a NUL-terminated name; the handle is owned below.
    unsafe {
        let handle = CreateFileW(
            wide(name).as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        );
        (handle != INVALID_HANDLE_VALUE).then(|| OwnedHandle::from_raw_handle(handle))
    }
}

fn connected(host: &mut Windows) -> OwnedHandle {
    match host.next(&[], Some(Duration::from_secs(5))).unwrap() {
        Happened::Connected(client) => client,
        _ => panic!("no client"),
    }
}

/// A4 on real pipes: this user and session are recognised before a byte is read; a client that
/// hides who it is, or could change it later, is not.
#[test]
fn a_client_is_identified_before_anything_is_read_or_not_at_all() {
    let me = user_sid().unwrap();
    let (mut host, name, _stop) = listening("identify");

    let synk = Pipe::open(&name).unwrap();
    let who = identify(connected(&mut host).as_handle()).unwrap();
    assert_eq!(who.user, me);
    assert_eq!(who.session, own_session());
    drop(synk);

    for (why, flags) in [
        ("anonymous", SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS),
        (
            "dynamic tracking",
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION | SECURITY_CONTEXT_TRACKING,
        ),
        ("no flags at all", 0),
    ] {
        let _client = open(&name, flags).unwrap();
        assert!(identify(connected(&mut host).as_handle()).is_err(), "{why}");
    }
}

fn own_session() -> u32 {
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = null_mut();
    // SAFETY: this process's pseudo-handle and a valid out-pointer; the token is owned below.
    let token = unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token);
        OwnedHandle::from_raw_handle(token)
    };
    crate::security::token_number(token.as_handle(), TokenSessionId).unwrap()
}

#[test]
fn a_client_that_gets_in_during_the_idle_stop_is_handed_over_and_listening_goes_on() {
    let (mut host, name, _stop) = listening("late");
    let mut late = Pipe::open(&name).unwrap();
    let client = host.stop_listening().expect("the late client");
    Pipe::from_handle(client)
        .unwrap()
        .write_all(b"!", soon())
        .unwrap();
    late.read_exact(&mut [0], soon()).unwrap();

    let _next = Pipe::open(&name).expect("the next instance listens");
    drop(connected(&mut host));
    assert!(host.stop_listening().is_none(), "nobody came");
}

#[test]
fn a_client_that_left_at_once_does_not_stop_the_listening() {
    let (mut host, name, stop) = listening("gone");
    for _ in 0..5 {
        drop(Pipe::open(&name).unwrap());
        drop(connected(&mut host));
    }
    let wait = Some(Duration::from_millis(50));
    assert!(matches!(host.next(&[], wait).unwrap(), Happened::TimedOut));
    // SAFETY: a live event.
    unsafe {
        use std::os::windows::io::AsRawHandle;
        windows_sys::Win32::System::Threading::SetEvent(stop.as_raw_handle());
    }
    assert!(matches!(host.next(&[], None).unwrap(), Happened::Stop));
}

/// A5: exactly these entries. The system owns the pipe and has everything, each user has read and
/// write (0x12019b is that without 0x4, creating an instance), programs below medium integrity
/// nothing; and there is no fourth entry.
#[test]
fn the_pipe_admits_the_system_and_the_listed_users_only() {
    let users = [ANNA.to_owned(), BEN.to_owned()];
    let parsed = |users: &[String]| {
        Descriptor::from_sddl(&pipe_sddl("S-1-5-18", users))
            .unwrap()
            .to_sddl()
            .unwrap()
    };
    assert_eq!(
        parsed(&users),
        format!(
            "O:SYD:P(A;;GA;;;SY)(A;;0x12019b;;;{ANNA})(A;;0x12019b;;;{BEN})S:(ML;;NWNRNX;;;ME)"
        )
    );
    assert_eq!(parsed(&[]), "O:SYD:P(A;;GA;;;SY)S:(ML;;NWNRNX;;;ME)");
}

/// A5 on a real pipe: the listed user can connect but not serve the name too; one who is not
/// listed cannot connect.
#[test]
fn a_listed_user_can_connect_but_not_serve_the_pipe() {
    use windows_sys::Win32::System::Pipes::CreateNamedPipeW;
    let me = user_sid().unwrap();
    let listed = pipe_sddl(&me, std::slice::from_ref(&me));
    let (_host, name, _stop) = listening_as("acl", &listed);
    drop(Pipe::open(&name).unwrap());
    // SAFETY: a NUL-terminated name and default security; it must fail.
    let second =
        unsafe { CreateNamedPipeW(wide(&name).as_ptr(), 3, 0, 255, 64, 64, 0, std::ptr::null()) };
    assert_eq!(second, INVALID_HANDLE_VALUE, "a second server");

    let (_host, name, _stop) = listening_as("acl-other", &pipe_sddl(&me, &[ANNA.to_owned()]));
    let err = Pipe::open(&name).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
}

/// Run `what` as a sandboxed program of this user would: with its own token at low integrity.
fn at_low_integrity<R>(what: impl FnOnce() -> R) -> R {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, RevertToSelf, SecurityImpersonation, SetTokenInformation,
        TokenImpersonation, TokenIntegrityLevel, SID_AND_ATTRIBUTES, TOKEN_ALL_ACCESS,
        TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcessToken, SetThreadToken,
    };
    const SE_GROUP_INTEGRITY: u32 = 0x20;
    let (mut own, mut low, mut level) = (null_mut(), null_mut(), null_mut());
    // SAFETY: valid out-pointers and NUL-terminated text; both tokens are owned below; the label's
    // SID lives until the token has it.
    let _tokens = unsafe {
        assert_ne!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &raw mut own),
            0
        );
        let own = OwnedHandle::from_raw_handle(own);
        let copied = DuplicateTokenEx(
            own.as_raw_handle(),
            TOKEN_ALL_ACCESS,
            std::ptr::null(),
            SecurityImpersonation,
            TokenImpersonation,
            &raw mut low,
        );
        assert_ne!(copied, 0);
        let low = OwnedHandle::from_raw_handle(low);
        ConvertStringSidToSidW(wide("S-1-16-4096").as_ptr(), &raw mut level);
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: level,
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        let lowered = SetTokenInformation(
            low.as_raw_handle(),
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of_val(&label).try_into().unwrap(),
        );
        LocalFree(level);
        assert_ne!(lowered, 0);
        assert_ne!(SetThreadToken(std::ptr::null(), low.as_raw_handle()), 0);
        low
    };
    let result = what();
    // SAFETY: a plain call; the thread's own token was set above.
    unsafe { RevertToSelf() };
    result
}

/// Open `name` with `access` alone, as the service would accept it. `CreateFileW` would ask for more
/// than that on its own; a program that wants to do harm does not.
fn open_bare(name: &str, access: u32) -> Option<OwnedHandle> {
    use std::ffi::c_void;
    use std::ptr::{from_ref, null};
    use windows_sys::Win32::Foundation::UNICODE_STRING;
    use windows_sys::Win32::Security::{SecurityIdentification, SECURITY_QUALITY_OF_SERVICE};
    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root: *mut c_void,
        name: *const UNICODE_STRING,
        attributes: u32,
        security: *const c_void,
        quality: *const SECURITY_QUALITY_OF_SERVICE,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtOpenFile(
            handle: *mut *mut c_void,
            access: u32,
            object: *const ObjectAttributes,
            status: *mut [usize; 2],
            share: u32,
            options: u32,
        ) -> i32;
    }
    let mut path = wide(&name.replace(r"\\.\", r"\??\"));
    let bytes = u16::try_from(path.len() * 2).unwrap();
    let path = UNICODE_STRING {
        Length: bytes - 2,
        MaximumLength: bytes,
        Buffer: path.as_mut_ptr(),
    };
    let quality = SECURITY_QUALITY_OF_SERVICE {
        Length: size_of::<SECURITY_QUALITY_OF_SERVICE>().try_into().unwrap(),
        ImpersonationLevel: SecurityIdentification,
        ContextTrackingMode: 0,
        EffectiveOnly: false,
    };
    let object = ObjectAttributes {
        length: size_of::<ObjectAttributes>().try_into().unwrap(),
        root: null_mut(),
        name: from_ref(&path),
        attributes: 0,
        security: null(),
        quality: from_ref(&quality),
    };
    let mut handle = null_mut();
    // SAFETY: every structure outlives the call and has the documented layout; the handle is owned
    // once it is open.
    unsafe {
        let status = NtOpenFile(
            &raw mut handle,
            access,
            &raw const object,
            &mut [0; 2],
            0,
            0,
        );
        (status >= 0).then(|| OwnedHandle::from_raw_handle(handle))
    }
}

/// A sandboxed program runs as a listed user in that user's session. It gets no connection, not
/// even one that can neither read nor write.
#[test]
fn a_sandboxed_program_of_a_listed_user_cannot_even_connect() {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA, READ_CONTROL, SYNCHRONIZE,
    };
    let (mut host, name, _stop) = listening("sandboxed");
    for (access, identified) in [
        (FILE_READ_DATA, true),
        (FILE_WRITE_DATA, true),
        (FILE_READ_ATTRIBUTES, false),
        (READ_CONTROL, false),
        (SYNCHRONIZE, false),
    ] {
        let opened = at_low_integrity(|| open_bare(&name, access));
        assert!(opened.is_none(), "with access {access:#x}");
        let _client = open_bare(&name, access).expect("not sandboxed");
        let who = identify(connected(&mut host).as_handle());
        // One that can neither read nor write is refused later, and so replaces nobody.
        assert_eq!(who.is_ok(), identified, "with access {access:#x}");
    }
}
