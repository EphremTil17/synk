//! The connection to the injector and the thread that keeps it: when it is wanted, how it is made,
//! what the Settings row says about it, and the sink that sends input through it.
//!
//! Lock order: a session's processor, then `live` or `control`. Those two are never held together.
//! `live` is held for one frame and its answer, never while connecting; `control` never while
//! anything waits. What the notices and the window read are atomics.

use std::io::{self, ErrorKind};
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use synk_core::host_input::InputSink;
use synk_helper::pipe::Pipe;
use synk_helper::wire::{self, Event};
use synk_helper::{
    security, EXE_NAME, INSTALL_ARG, PROTOCOL, REVISION, SERVICE_NAME, UNINSTALL_ARG,
};
use tracing::{debug, info, warn};
use windows_sys::Win32::Foundation::{
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_MARKED_FOR_DELETE,
};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, StartServiceW, SC_MANAGER_CONNECT,
    SERVICE_START,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;

use super::{LinkState, LinkView, Refusals, REFUSAL_AGE};
use crate::daemon::lock;
use crate::firewall::Elevated;

#[cfg(test)]
pub(crate) mod tests;

/// How long the link waits for what. Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// One attempt: starting the service, opening its pipe and the hello.
    pub attempt: Duration,
    /// Between two tries inside one attempt.
    pub again: Duration,
    /// Before the next attempt, after a link broke or one attempt failed.
    pub first_retry: Duration,
    /// Before the next attempt, after more than one failed.
    pub retry: Duration,
    /// How long a first attempt holds the notices back.
    pub starting: Duration,
    /// How long the link outlives the last session, so a short Wi-Fi drop does not end it.
    pub linger: Duration,
    /// Writing one frame and reading its answer.
    pub answer: Duration,
}

impl Timing {
    pub(crate) const REAL: Self = Self {
        attempt: Duration::from_secs(10),
        again: Duration::from_millis(100),
        first_retry: Duration::from_secs(5),
        retry: Duration::from_mins(1),
        starting: Duration::from_secs(5),
        linger: Duration::from_secs(30),
        answer: Duration::from_secs(1),
    };
}

/// The parts of the system the link touches. Tests pass a registry reader, a service and a pipe
/// of their own, so none of them can reach a helper that is really installed.
pub(crate) struct HelperSystem {
    /// The revision of the helper installed for this user, `None` when it is not.
    pub installed: Box<dyn Fn() -> Option<u32> + Send + Sync>,
    pub start_service: Box<dyn Fn() -> io::Result<()> + Send + Sync>,
    pub pipe: String,
    /// The SID that must own the pipe.
    pub pipe_owner: String,
    pub user: String,
    /// The helper beside Synk, which installs, updates and repairs.
    pub shipped_exe: PathBuf,
    /// The installed helper, which removes itself.
    pub installed_exe: PathBuf,
    pub timing: Timing,
}

impl HelperSystem {
    /// The real one. `None` in a Store build, which has no helper, and when Windows does not say
    /// who the user is or where the programs are.
    pub(crate) fn real() -> Option<Self> {
        if !super::AVAILABLE {
            return None;
        }
        let user = security::user_sid();
        let installed_exe = synk_helper::state::installed_exe();
        let (user, installed_exe) = match (user, installed_exe) {
            (Ok(user), Ok(exe)) => (user, exe),
            (user, exe) => {
                warn!(user = ?user.err(), exe = ?exe.err(), "the admin helper is not available");
                return None;
            }
        };
        let shipped_exe = std::env::current_exe().ok()?.with_file_name(EXE_NAME);
        let listed = user.clone();
        Some(Self {
            installed: Box::new(move || super::installed_revision(&listed)),
            start_service: Box::new(start_service),
            pipe: synk_helper::PIPE_NAME.to_owned(),
            pipe_owner: security::SYSTEM_SID.to_owned(),
            user,
            shipped_exe,
            installed_exe,
            timing: Timing::REAL,
        })
    }
}

/// Start the helper's service; one that runs already is fine. Both handles are closed at once:
/// Windows removes a service only when nobody holds one.
fn start_service() -> io::Result<()> {
    let name = synk_helper::wide(SERVICE_NAME);
    // SAFETY: the local service manager's default database, asked only for the right to connect.
    let manager = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
    if manager.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `manager` is open and `name` is NUL-terminated.
    let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_START) };
    let started = if service.is_null() {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `service` was opened with the right to start it; it gets no arguments.
        let started = if unsafe { StartServiceW(service, 0, null()) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        // SAFETY: opened above and closed once.
        unsafe { CloseServiceHandle(service) };
        started
    };
    // SAFETY: as above.
    unsafe { CloseServiceHandle(manager) };
    match started {
        Err(err) if is_win32(&err, ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
        started => started,
    }
}

fn is_win32(err: &io::Error, code: u32) -> bool {
    err.raw_os_error() == Some(code.cast_signed())
}

/// What the Settings row shows (`admin_helper`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Row {
    Off,
    On,
    /// Installed, but the last whole attempt got no answer.
    Failed,
    /// Installed from an older Synk.
    Outdated,
    /// An administrator step that removes the helper runs or waits for approval.
    TurningOff,
    /// The same for one that installs, updates or repairs it.
    TurningOn,
}

impl Row {
    const ALL: [Self; 6] = [
        Self::Off,
        Self::On,
        Self::Failed,
        Self::Outdated,
        Self::TurningOff,
        Self::TurningOn,
    ];

    /// The state's name for the window.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Failed => "failed",
            Self::Outdated => "outdated",
            Self::TurningOff | Self::TurningOn => "working",
        }
    }

    /// What the running administrator step was asked for, while one runs.
    pub(crate) const fn turning_on(self) -> Option<bool> {
        match self {
            Self::TurningOn => Some(true),
            Self::TurningOff => Some(false),
            _ => None,
        }
    }
}

/// Whether the link is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    No,
    /// No session is live; the link outlives the last one until then.
    Until(Instant),
    Yes,
}

/// What the link knows and wants, apart from the connection itself.
#[derive(Debug, Default)]
struct Control {
    installed: Option<u32>,
    /// The live session's generation.
    session: Option<u64>,
    /// When a session was last seen live.
    last_live: Option<Instant>,
    input_on: bool,
    /// The administrator step that runs, and whether it turns the helper on.
    step: Option<bool>,
    /// Attempts that failed since one succeeded.
    failures: u32,
    /// The helper answered the hello with another protocol: no use trying until it changes.
    mismatch: bool,
    /// The link broke, so the helper may have been removed.
    broke: bool,
    next_attempt: Option<Instant>,
}

impl Control {
    fn wanted(&self, now: Instant, linger: Duration) -> Wanted {
        if self.installed.is_none() || !self.input_on {
            return Wanted::No;
        }
        if self.session.is_some() {
            return Wanted::Yes;
        }
        match self.last_live.map(|at| at + linger) {
            Some(end) if now < end => Wanted::Until(end),
            _ => Wanted::No,
        }
    }

    /// True when `session` and `input_on` are what is known already, which only notes that a live
    /// session is still live.
    fn is_old_news(&mut self, session: Option<u64>, input_on: bool) -> bool {
        let same = self.session == session && self.input_on == input_on;
        if same && session.is_some() {
            self.last_live = Some(Instant::now());
        }
        same
    }

    const fn row(&self) -> Row {
        match (self.step, self.installed) {
            (Some(true), _) => Row::TurningOn,
            (Some(false), _) => Row::TurningOff,
            (None, None) => Row::Off,
            (None, Some(_)) if self.failures > 0 => Row::Failed,
            (None, Some(revision)) if revision < REVISION || self.mismatch => Row::Outdated,
            (None, Some(_)) => Row::On,
        }
    }

    /// Take a fresh reading of the installed revision. What went wrong with another one says
    /// nothing about this one.
    fn note_installed(&mut self, installed: Option<u32>) {
        if self.installed != installed {
            self.installed = installed;
            self.failures = 0;
            self.mismatch = false;
            self.next_attempt = None;
        }
    }
}

/// One accepted connection to the injector.
struct Connection {
    pipe: Pipe,
    frame: [u8; wire::MAX_FRAME],
}

/// What became of one frame.
#[derive(Debug, PartialEq, Eq)]
enum Offer {
    /// The injector accepted this many of its events, at least one.
    Accepted(usize),
    /// Nothing of it was injected, and nothing will be.
    NotTaken,
    /// The link broke while the injector may have had it.
    Lost,
}

impl Connection {
    /// Send `inputs` and return how many the injector accepted. The error says whether the frame
    /// may have been injected.
    fn exchange(
        &mut self,
        inputs: &[INPUT],
        deadline: Instant,
    ) -> Result<usize, (bool, io::Error)> {
        let Some(len) = wire::encode_frame(inputs, &mut self.frame) else {
            return Err((false, io::Error::from(ErrorKind::InvalidInput)));
        };
        // A write that fails leaves the injector without a whole frame, which it does not inject.
        // One that ran out of time may still have been read to its end.
        self.pipe
            .write_all(&self.frame[..len], deadline)
            .map_err(|err| (err.kind() == ErrorKind::TimedOut, err))?;
        let mut answer = [0u8; 2];
        self.pipe
            .read_exact(&mut answer, deadline)
            .map_err(|err| (true, err))?;
        let accepted = usize::from(u16::from_le_bytes(answer));
        if accepted > inputs.len() {
            return Err((true, io::Error::from(ErrorKind::InvalidData)));
        }
        Ok(accepted)
    }

    /// Whether the other end is still there.
    fn alive(&self) -> bool {
        // SAFETY: the pipe is open; with no buffer and null out-pointers only its state is asked.
        unsafe {
            PeekNamedPipe(
                self.pipe.as_handle().as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
            ) != 0
        }
    }
}

/// How one try to connect ended.
enum Hello {
    Accepted(Pipe),
    OtherProtocol,
}

pub(crate) struct HelperLink {
    system: HelperSystem,
    /// The connection, while the link is up.
    live: Mutex<Option<Connection>>,
    /// A `LinkState`: `Up` exactly while `live` holds a connection.
    state: AtomicU8,
    /// Until when `Starting` counts, as a `stamp`.
    starting_until: AtomicU64,
    /// The stamps of the first and last batch refused since one was accepted, or since a silence of
    /// `REFUSAL_AGE`; 0 for none.
    refused_first: AtomicU64,
    refused_last: AtomicU64,
    epoch: Instant,
    control: Mutex<Control>,
    /// Tells the thread that `control` changed.
    changed: Condvar,
    /// The `Row` shown last.
    row: AtomicU8,
    /// Told when the row changes. Never called with a lock held.
    on_change: Box<dyn Fn() + Send + Sync>,
}

const DOWN: u8 = LinkState::Down as u8;
const STARTING: u8 = LinkState::Starting as u8;
const UP: u8 = LinkState::Up as u8;

impl HelperLink {
    /// Read whether the helper is installed and start the thread that keeps the link, which lives
    /// as long as Synk.
    pub(crate) fn start(
        system: HelperSystem,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Arc<Self>> {
        let control = Control {
            installed: (system.installed)(),
            ..Control::default()
        };
        let link = Arc::new(Self {
            system,
            live: Mutex::new(None),
            state: AtomicU8::new(DOWN),
            starting_until: AtomicU64::new(0),
            refused_first: AtomicU64::new(0),
            refused_last: AtomicU64::new(0),
            epoch: Instant::now(),
            row: AtomicU8::new(control.row() as u8),
            control: Mutex::new(control),
            changed: Condvar::new(),
            on_change: Box::new(on_change),
        });
        let runner = Arc::clone(&link);
        std::thread::Builder::new()
            .name("synk-helper-link".into())
            .spawn(move || runner.run())?;
        Ok(link)
    }

    /// A sink that offers input to the injector first and gives `local` what it does not take.
    pub(crate) fn sink(self: &Arc<Self>, local: Box<dyn InputSink>) -> Box<dyn InputSink> {
        Box::new(HelperSink {
            link: Arc::clone(self),
            local,
        })
    }

    /// How the link stands, for the notices.
    pub(crate) fn view(&self) -> LinkView {
        let state = match self.state.load(Ordering::Acquire) {
            UP => LinkState::Up,
            STARTING if self.stamp() < self.starting_until.load(Ordering::Relaxed) => {
                LinkState::Starting
            }
            _ => LinkState::Down,
        };
        let refusals = match self.refused_first.load(Ordering::Acquire) {
            0 => None,
            first => Some(Refusals {
                first: self.at(first),
                last: self.at(self.refused_last.load(Ordering::Relaxed)),
            }),
        };
        LinkView { state, refusals }
    }

    /// What the Settings row shows.
    pub(crate) fn row(&self) -> Row {
        let shown = self.row.load(Ordering::Acquire);
        Row::ALL
            .into_iter()
            .find(|row| *row as u8 == shown)
            .unwrap_or(Row::Off)
    }

    /// Note the live session, by its generation, and whether remote input is on. A new session,
    /// or a link that becomes wanted again, is tried at once.
    pub(crate) fn note_session(&self, session: Option<u64>, input_on: bool) {
        // Told once a second: no news must not wake the thread.
        if lock(&self.control).is_old_news(session, input_on) {
            return;
        }
        self.update(|c, now| {
            let was_wanted = c.wanted(now, self.system.timing.linger) != Wanted::No;
            let new_session = session.is_some() && session != c.session;
            if session.is_some() || c.session.is_some() {
                c.last_live = Some(now);
            }
            c.session = session;
            c.input_on = input_on;
            if new_session || !was_wanted {
                self.plan_now(c, now);
            }
        });
    }

    /// Read again whether the helper is installed: another user or Settings > Apps may have
    /// changed it.
    pub(crate) fn reread(&self) {
        let installed = (self.system.installed)();
        self.update(|c, now| {
            let before = c.installed;
            c.note_installed(installed);
            if c.installed != before {
                self.plan_now(c, now);
            }
        });
    }

    /// Install, update or repair the helper (`turn_on`), or remove it, through `elevate`, which
    /// asks for administrator approval and waits for the helper to end. The link stays up
    /// meanwhile, so the phone can answer the prompt; no new one starts until the step is over.
    /// While another step runs this does nothing.
    pub(crate) fn run_step(
        &self,
        turn_on: bool,
        elevate: impl FnOnce(&Path, &str) -> Elevated,
    ) -> Result<(), String> {
        let began = self.update(|c, _| {
            let free = c.step.is_none();
            if free {
                c.step = Some(turn_on);
            }
            free
        });
        if !began {
            return Ok(());
        }
        let result = self.step(turn_on, elevate);
        if let Err(err) = &result {
            warn!(turn_on, error = %err, "the admin helper was not changed");
        }
        let installed = (self.system.installed)();
        self.drop_dead();
        self.update(|c, now| {
            c.step = None;
            c.note_installed(installed);
            if result.is_ok() {
                c.failures = 0;
                c.mismatch = false;
            }
            self.plan_now(c, now);
        });
        result
    }

    fn step(
        &self,
        turn_on: bool,
        elevate: impl FnOnce(&Path, &str) -> Elevated,
    ) -> Result<(), String> {
        let (installed, shipped) = (&self.system.installed_exe, &self.system.shipped_exe);
        // The installed copy is one only administrators can change.
        let exe = if !turn_on && installed.is_file() {
            installed
        } else {
            shipped
        };
        if !exe.is_file() {
            return Err(format!("{EXE_NAME} is missing. Install Synk again."));
        }
        let arguments = if turn_on {
            format!("{INSTALL_ARG} {}", self.system.user)
        } else {
            UNINSTALL_ARG.to_owned()
        };
        match elevate(exe, &arguments).exit_code()? {
            0 => Ok(()),
            ERROR_SERVICE_MARKED_FOR_DELETE => {
                let again = if turn_on { "on" } else { "off" };
                Err(format!("Restart the PC, then turn it {again} again."))
            }
            code => Err(format!(
                "Windows could not {} the helper: {}",
                if turn_on { "set up" } else { "remove" },
                io::Error::from_raw_os_error(code.cast_signed())
            )),
        }
    }

    /// Change `control` with `change`, wake the thread, and say so when the row changed.
    fn update<R>(&self, change: impl FnOnce(&mut Control, Instant) -> R) -> R {
        let mut control = lock(&self.control);
        let result = change(&mut control, Instant::now());
        let row = control.row() as u8;
        let row_changed = self.row.swap(row, Ordering::AcqRel) != row;
        self.changed.notify_one();
        drop(control);
        if row_changed {
            (self.on_change)();
        }
        result
    }

    /// Make the next attempt due now and hold the notices back for it, if the link is wanted and
    /// may be tried.
    fn plan_now(&self, c: &mut Control, now: Instant) {
        let wanted = c.wanted(now, self.system.timing.linger);
        if wanted == Wanted::No || c.mismatch || c.step.is_some() {
            return;
        }
        c.next_attempt = Some(now);
        let until = self.stamp_of(now + self.system.timing.starting);
        self.starting_until.store(until, Ordering::Relaxed);
        self.change_state(DOWN, STARTING);
    }

    /// Move to `to` unless the link is no longer in `from`.
    fn change_state(&self, from: u8, to: u8) {
        let _ = self
            .state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire);
    }

    /// The thread: makes the link while it is wanted and closes it when it is not.
    fn run(&self) {
        let timing = self.system.timing;
        let mut c = lock(&self.control);
        loop {
            let now = Instant::now();
            if std::mem::take(&mut c.broke) {
                drop(c);
                self.reread();
                c = lock(&self.control);
                continue;
            }
            let up = self.state.load(Ordering::Acquire) == UP;
            let due = match c.wanted(now, timing.linger) {
                Wanted::No if up => {
                    drop(c);
                    self.close();
                    c = lock(&self.control);
                    continue;
                }
                Wanted::No => {
                    self.change_state(STARTING, DOWN);
                    None
                }
                wanted => {
                    let end = match wanted {
                        Wanted::Until(end) => Some(end),
                        Wanted::Yes | Wanted::No => None,
                    };
                    let next = c.next_attempt.filter(|at| *at > now);
                    if up || c.mismatch || c.step.is_some() {
                        end
                    } else if let Some(at) = next {
                        Some(end.map_or(at, |end| end.min(at)))
                    } else {
                        drop(c);
                        self.attempt();
                        c = lock(&self.control);
                        continue;
                    }
                }
            };
            c = self.wait(c, due);
        }
    }

    /// Sleep until `control` changes or `due`.
    fn wait<'a>(
        &'a self,
        c: MutexGuard<'a, Control>,
        due: Option<Instant>,
    ) -> MutexGuard<'a, Control> {
        match due {
            None => self.changed.wait(c).unwrap_or_else(PoisonError::into_inner),
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                self.changed
                    .wait_timeout(c, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        }
    }

    /// One attempt: try to connect until it works, the helper turns out to speak another
    /// protocol, the time is up, or the link may no longer be made.
    fn attempt(&self) {
        let timing = self.system.timing;
        let deadline = Instant::now() + timing.attempt;
        self.reread();
        loop {
            let may = self
                .update(|c, now| c.wanted(now, timing.linger) != Wanted::No && c.step.is_none());
            if !may {
                return;
            }
            let err = match self.connect(deadline) {
                Ok(Hello::Accepted(pipe)) => {
                    self.open(pipe);
                    return;
                }
                Ok(Hello::OtherProtocol) => {
                    warn!("the installed admin helper speaks another protocol");
                    self.change_state(STARTING, DOWN);
                    self.update(|c, _| {
                        c.mismatch = true;
                        c.failures = 0;
                    });
                    return;
                }
                Err(err) => err,
            };
            if Instant::now() + timing.again >= deadline {
                warn!(error = %err, "no answer from the admin helper");
                self.change_state(STARTING, DOWN);
                self.update(|c, now| {
                    c.failures += 1;
                    let wait = if c.failures == 1 {
                        timing.first_retry
                    } else {
                        timing.retry
                    };
                    c.next_attempt = Some(now + wait);
                });
                return;
            }
            debug!(error = %err, "the admin helper is not ready yet");
            std::thread::sleep(timing.again);
        }
    }

    /// Start the service, open its pipe, check whose it is, and say hello.
    fn connect(&self, deadline: Instant) -> io::Result<Hello> {
        (self.system.start_service)()?;
        let mut pipe = Pipe::open(&self.system.pipe)?;
        let owner = security::owner(pipe.as_handle())?;
        if owner != self.system.pipe_owner {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("the helper's pipe belongs to {owner}"),
            ));
        }
        pipe.write_all(&[PROTOCOL], deadline)?;
        let mut theirs = [0u8];
        pipe.read_exact(&mut theirs, deadline)?;
        Ok(if theirs[0] == PROTOCOL {
            Hello::Accepted(pipe)
        } else {
            Hello::OtherProtocol
        })
    }

    fn open(&self, pipe: Pipe) {
        self.refused_first.store(0, Ordering::Release);
        self.set_live(Connection {
            pipe,
            frame: [0; wire::MAX_FRAME],
        });
        info!("the admin helper's link is up");
        self.update(|c, _| {
            c.failures = 0;
            c.mismatch = false;
        });
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "`Up` and a connection come and go together, under the lock"
    )]
    fn set_live(&self, connection: Connection) {
        let mut live = lock(&self.live);
        *live = Some(connection);
        self.state.store(UP, Ordering::Release);
    }

    /// End the connection; the injector then releases what it holds.
    fn close(&self) {
        let mut live = lock(&self.live);
        if live.take().is_some() {
            self.state.store(DOWN, Ordering::Release);
            info!("the admin helper's link is closed");
        }
    }

    /// Notice a connection the helper ended while no input was sent through it.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "`Up` and a connection come and go together, under the lock"
    )]
    fn drop_dead(&self) {
        let mut live = lock(&self.live);
        if live.as_ref().is_some_and(|connection| !connection.alive()) {
            *live = None;
            self.state.store(DOWN, Ordering::Release);
        }
    }

    /// Offer one frame's worth of `inputs` to the injector.
    fn offer(&self, inputs: &[INPUT]) -> Offer {
        let mut live = lock(&self.live);
        let Some(connection) = live.as_mut() else {
            return Offer::NotTaken;
        };
        let deadline = Instant::now() + self.system.timing.answer;
        match connection.exchange(inputs, deadline) {
            Ok(0) => {
                drop(live);
                self.note_refusal(self.stamp());
                Offer::NotTaken
            }
            Ok(accepted) => {
                drop(live);
                self.refused_first.store(0, Ordering::Release);
                Offer::Accepted(accepted)
            }
            Err((may_be_injected, err)) => {
                *live = None;
                self.state.store(DOWN, Ordering::Release);
                drop(live);
                warn!(error = %err, "the admin helper's link broke");
                self.update(|c, now| {
                    c.broke = true;
                    c.next_attempt = Some(now + self.system.timing.first_retry);
                });
                if may_be_injected {
                    Offer::Lost
                } else {
                    Offer::NotTaken
                }
            }
        }
    }

    /// Note a batch the injector refused at the stamp `now`.
    fn note_refusal(&self, now: u64) {
        let last = self.at(self.refused_last.load(Ordering::Relaxed));
        // After a silence that makes the last refusal too old to count, this one starts a new run:
        // nobody knows what happened in between.
        let silent = self.at(now).saturating_duration_since(last) >= REFUSAL_AGE;
        if silent || self.refused_first.load(Ordering::Acquire) == 0 {
            self.refused_first.store(now, Ordering::Release);
        }
        // Last, so that `view` never sees the old start with the new end.
        self.refused_last.store(now, Ordering::Release);
    }

    /// Now, in milliseconds since the link was made, plus one so that 0 can mean "never".
    fn stamp(&self) -> u64 {
        self.stamp_of(Instant::now())
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "milliseconds since Synk started fit u64 for 584 million years"
    )]
    fn stamp_of(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.epoch).as_millis() as u64 + 1
    }

    fn at(&self, stamp: u64) -> Instant {
        self.epoch + Duration::from_millis(stamp.saturating_sub(1))
    }
}

/// Sends input through the link while it is up, and to `local` whatever the injector does not take.
struct HelperSink {
    link: Arc<HelperLink>,
    local: Box<dyn InputSink>,
}

impl InputSink for HelperSink {
    /// The accepted events are always the first ones of `inputs`. A frame that may have reached
    /// the injector when the link broke counts as not accepted and is not sent again: a click must
    /// not happen twice.
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        if self.link.state.load(Ordering::Acquire) != UP
            || inputs
                .iter()
                .any(|input| Event::from_input(input).is_none())
        {
            return self.local.inject(inputs);
        }
        let mut accepted = 0;
        for frame in inputs.chunks(wire::MAX_RECORDS) {
            let took = match self.link.offer(frame) {
                Offer::Accepted(count) => u32::try_from(count).unwrap_or(0),
                Offer::NotTaken => self.local.inject(frame),
                Offer::Lost => 0,
            };
            accepted += took;
            if took as usize != frame.len() {
                break;
            }
        }
        accepted
    }
}
