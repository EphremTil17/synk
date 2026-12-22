//! Windows single-instance enforcement and hand-off. A named mutex decides who is first; a
//! per-user named pipe carries every later launch's request to it: show the window, or send the
//! paths Explorer's Send to passed (`synk.exe --send <paths>`). A launch that finds no running
//! Synk becomes Synk itself and keeps its request.
//!
//! Prevents duplicate `synk-windows` daemons fighting over TCP/UDP ports (`41720-41722`).

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
    ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, GetLongPathNameW, ReadFile, WriteFile,
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, GetCurrentProcessId, OpenMutexW, OpenProcess,
    OpenProcessToken, QueryFullProcessImageNameW, ResetEvent, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

const MUTEX_NAME: &str = "Local\\SynkWindowsDaemon_SingleInstance_v1";

/// How long a later launch keeps trying to reach a Synk that is still starting (a cold start can
/// be slow).
const DELIVER_WAIT: Duration = Duration::from_secs(10);

/// Total deadline for `--quit` across connect, write, and ack read (at most 5 s per AC-27).
/// 0.4.0 serves the same `SYNK1` pipe and drops unknown request kinds without answering, so a
/// bounded wait lets setup move on to forced termination.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// How often a launch asks again while the running Synk answers that it is exiting, or broke off
/// without an answer.
const EXITING_RETRY: Duration = Duration::from_millis(100);

/// How long a launch looks for the pipe before it checks again whether a Synk still runs.
const CONNECT_SLICE: Duration = Duration::from_millis(250);

/// How long a launch goes on asking after a request first broke off: a Synk that ends in the middle
/// of its answer still holds the mutex for a moment. Longer than its orderly shutdown takes.
const BROKEN_OFF_WAIT: Duration = Duration::from_secs(3);

/// The answer to a request: taken, or not taken because this Synk is exiting.
const ACK_TAKEN: u8 = 1;
const ACK_EXITING: u8 = 2;

/// Every request starts with this, then a kind byte.
const MAGIC: &[u8; 5] = b"SYNK1";
const KIND_SHOW: u8 = 1;
const KIND_SEND: u8 = 2;
const KIND_QUIT: u8 = 3;

/// The longest request accepted: far above the 32,767-character command line Explorer can pass.
const MAX_REQUEST: usize = 4 << 20;

/// What a later launch asks the running Synk to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    /// Show the window.
    Show,
    /// Send these files and folders to the phone.
    Send(Vec<PathBuf>),
    /// Exit cleanly (used by setup and uninstall before replacing or removing files).
    Quit,
}

impl Request {
    fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        match self {
            Self::Show => out.push(KIND_SHOW),
            Self::Send(paths) => {
                out.push(KIND_SEND);
                out.extend_from_slice(&len_u32(paths.len()).to_le_bytes());
                for path in paths {
                    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
                    out.extend_from_slice(&len_u32(units.len()).to_le_bytes());
                    out.extend(units.iter().flat_map(|u| u.to_le_bytes()));
                }
            }
            Self::Quit => out.push(KIND_QUIT),
        }
        out
    }

    /// Read one request through `read` (exact reads); `None` for anything malformed or too large.
    fn decode(mut read: impl FnMut(&mut [u8]) -> io::Result<()>) -> Option<Self> {
        let mut head = [0u8; 6];
        read(&mut head).ok()?;
        if &head[..5] != MAGIC {
            return None;
        }
        match head[5] {
            KIND_SHOW => Some(Self::Show),
            KIND_QUIT => Some(Self::Quit),
            KIND_SEND => {
                let mut word = [0u8; 4];
                read(&mut word).ok()?;
                let count = u32::from_le_bytes(word) as usize;
                let mut total = 0usize;
                let mut paths = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    read(&mut word).ok()?;
                    let len = u32::from_le_bytes(word) as usize;
                    total += 4 + 2 * len;
                    if total > MAX_REQUEST {
                        return None;
                    }
                    let mut bytes = vec![0u8; 2 * len];
                    read(&mut bytes).ok()?;
                    let units: Vec<u16> = bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| u16::from_le_bytes(*pair))
                        .collect();
                    paths.push(PathBuf::from(OsString::from_wide(&units)));
                }
                Some(Self::Send(paths))
            }
            _ => None,
        }
    }

    /// The request without the paths no launch may ask for: relative ones (the running Synk
    /// would read them against its own working directory) and device paths (`\\.\...`,
    /// `\\?\GLOBALROOT\...`). A path must name a drive or a share.
    fn checked(self) -> Self {
        match self {
            Self::Send(paths) => Self::Send(paths.into_iter().filter(|p| sendable(p)).collect()),
            Self::Show => Self::Show,
            Self::Quit => Self::Quit,
        }
    }
}

/// Result of asking a running Synk to quit (`--quit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuitOutcome {
    /// No Synk instance was holding the single-instance mutex.
    NotRunning,
    /// The running instance received and acknowledged the quit request.
    Delivered,
    /// An instance held the mutex, but did not answer within the deadline (for example 0.4.0,
    /// which serves the `SYNK1` pipe and drops unknown kinds, or a suspended process).
    NoAnswer,
}

/// Write the deduplicated executable paths of all other `synk-windows.exe` processes owned by
/// the current Windows user (one UTF-8 path per line) to `dest`. Used by setup (`--quit
/// --write-paths=<file>`) so interactive install can warn about older copies outside `{app}`.
pub(crate) fn write_running_synk_paths(dest: &Path) {
    let paths = find_user_processes_named("synk-windows.exe", std::process::id());
    let mut out = String::new();
    for path in paths {
        out.push_str(&path.to_string_lossy());
        out.push('\n');
    }
    if let Err(err) = std::fs::write(dest, out.as_bytes()) {
        tracing::debug!(path = %dest.display(), error = %err, "could not write running Synk paths");
    }
}

/// Return full executable paths of all processes matching `image_name` (case-insensitive) that
/// belong to the current Windows user, excluding `exclude_pid`.
fn find_user_processes_named(image_name: &str, exclude_pid: u32) -> Vec<PathBuf> {
    let Ok(me) = user_sid() else {
        return Vec::new();
    };
    // SAFETY: snapshot of all processes; closed before returning.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    // SAFETY: zero-initialized Win32 struct with `dwSize` set before calling `Process32FirstW`.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = len_u32(size_of::<PROCESSENTRY32W>());
    // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized.
    let mut has_row = unsafe { Process32FirstW(snapshot, &raw mut entry) } != 0;
    while has_row {
        let pid = entry.th32ProcessID;
        if pid != 0 && pid != exclude_pid {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&u| u == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            if name.eq_ignore_ascii_case(image_name) {
                if let Some(path) = query_user_process_path(pid, &me) {
                    if !paths
                        .iter()
                        .any(|p| p.as_os_str().eq_ignore_ascii_case(path.as_os_str()))
                    {
                        paths.push(path);
                    }
                }
            }
        }
        // SAFETY: `snapshot` is valid and `entry.dwSize` remains initialized.
        has_row = unsafe { Process32NextW(snapshot, &raw mut entry) } != 0;
    }
    close(snapshot);
    paths
}

fn query_user_process_path(pid: u32, expected_sid: &str) -> Option<PathBuf> {
    // SAFETY: plain query open; closed before returning.
    let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if proc.is_null() {
        return None;
    }
    let matches_user = process_user(proc).is_ok_and(|sid| sid == expected_sid);
    let path = if matches_user {
        let mut buf = vec![0u16; 32_768];
        let mut len = len_u32(buf.len());
        // SAFETY: `proc` is open with `PROCESS_QUERY_LIMITED_INFORMATION` and `buf` holds `len` units.
        let ok = unsafe { QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &raw mut len) };
        if ok != 0 && len > 0 && (len as usize) < buf.len() {
            Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
        } else {
            None
        }
    } else {
        None
    };
    close(proc);
    path
}

/// Ask any running Synk in this user session to exit cleanly over the single-instance pipe.
///
/// Returns at once when no Synk is running and never shows a dialog or starts a new daemon.
pub(crate) fn request_quit() -> QuitOutcome {
    let pipe = pipe_name().unwrap_or_default();
    request_quit_named(MUTEX_NAME, &pipe, QUIT_WAIT)
}

pub(crate) fn request_quit_named(mutex_name: &str, pipe: &str, wait: Duration) -> QuitOutcome {
    let wide = to_wide_null(mutex_name);
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call.
    let existing = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide.as_ptr()) };
    if existing.is_null() {
        // SAFETY: reads the calling thread's last error, set by `OpenMutexW`.
        let err = unsafe { GetLastError() };
        if err != ERROR_ACCESS_DENIED {
            return QuitOutcome::NotRunning;
        }
    } else {
        close(existing);
    }
    if pipe.is_empty() {
        return QuitOutcome::NoAnswer;
    }
    let delivered = user_sid()
        .and_then(|me| deliver(pipe, &Request::Quit, wait, &me))
        .is_ok();
    if delivered {
        QuitOutcome::Delivered
    } else {
        QuitOutcome::NoAnswer
    }
}

fn sendable(path: &Path) -> bool {
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(
                prefix.kind(),
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
            )
        )
}

fn len_u32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// RAII owner of the session mutex; released automatically when Synk exits.
pub(crate) struct SingleInstanceGuard {
    mutex: HANDLE,
    pipe: String,
}

/// How a launch ended up: the first instance, or a later one.
enum Launch {
    First(SingleInstanceGuard),
    /// The mutex could not be created, and not because another process holds it.
    LockFailed,
    /// Another process holds the mutex. `delivered` is true only when it took the request; an
    /// older Synk holds the mutex but has no pipe.
    AlreadyRunning {
        delivered: bool,
    },
}

impl SingleInstanceGuard {
    /// Claim the single-instance lock.
    ///
    /// When another Synk is already running this hands it `request` (`None` for the silent
    /// `--minimized` autostart, which asks nothing) and returns `None`. A dialog explains how to
    /// quit it when the running instance did not answer, for example an older version.
    pub(crate) fn acquire_or_forward(request: Option<&Request>) -> Option<Self> {
        let pipe = pipe_name().unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not name the hand-off pipe");
            String::new()
        });
        match Self::acquire_named(MUTEX_NAME, &pipe, request, DELIVER_WAIT) {
            Launch::First(guard) => Some(guard),
            Launch::AlreadyRunning { delivered } => {
                if request.is_some() && !delivered {
                    show_dialog(NO_ANSWER_TEXT);
                }
                None
            }
            Launch::LockFailed => {
                tracing::warn!("could not create the single-instance lock");
                if request.is_some() {
                    show_dialog(LOCK_FAILED_TEXT);
                }
                None
            }
        }
    }

    fn acquire_named(
        mutex_name: &str,
        pipe: &str,
        request: Option<&Request>,
        wait: Duration,
    ) -> Launch {
        let mutex_name = to_wide_null(mutex_name);
        let mut deadline = Instant::now() + wait;
        let mut broken_off = false;
        loop {
            // SAFETY: the name is a NUL-terminated UTF-16 string that outlives the call; the attributes are null.
            let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
            // SAFETY: reads the calling thread's last error, set by `CreateMutexW`.
            let last_error = unsafe { GetLastError() };

            let already_running = last_error == ERROR_ALREADY_EXISTS
                || (mutex.is_null() && last_error == ERROR_ACCESS_DENIED);
            if !already_running {
                if mutex.is_null() {
                    return Launch::LockFailed;
                }
                return Launch::First(Self {
                    mutex,
                    pipe: pipe.to_owned(),
                });
            }
            close(mutex);
            let Some(request) = request else {
                return Launch::AlreadyRunning { delivered: false };
            };
            // No pipe yet (still starting) or no more (ending): nothing was asked, so only the
            // deadline ends the asking.
            let answer = user_sid().ok().and_then(|me| {
                let client = connect(pipe, deadline.min(Instant::now() + CONNECT_SLICE)).ok()?;
                Some(ask(client, request, deadline, &me))
            });
            if matches!(answer, Some(Err(_))) && !broken_off {
                broken_off = true;
                deadline = deadline.min(Instant::now() + BROKEN_OFF_WAIT);
            }
            let delivered = matches!(answer, Some(Ok(ACK_TAKEN)));
            // The running Synk is exiting, or ended before it answered: wait for it to go, then
            // start in its place.
            if delivered || Instant::now() + EXITING_RETRY >= deadline {
                return Launch::AlreadyRunning { delivered };
            }
            std::thread::sleep(EXITING_RETRY);
        }
    }

    /// The hand-off pipe this instance serves (see [`serve`]).
    pub(crate) fn pipe(&self) -> &str {
        &self.pipe
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        close(self.mutex);
    }
}

/// The pipe of this user in this Windows session: pipe names are machine-wide, so both go in it.
fn pipe_name() -> io::Result<String> {
    let mut session = 0;
    // SAFETY: the out-pointer is valid for the call.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &raw mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(format!(r"\\.\pipe\Synk-{}-{session}", user_sid()?))
}

/// The current user's SID as text (`S-1-5-21-...`).
pub(crate) fn user_sid() -> io::Result<String> {
    // SAFETY: the pseudo-handle of this process is always valid and needs no closing.
    process_user(unsafe { GetCurrentProcess() })
}

/// The SID, as text, of the user the process `process` runs as.
fn process_user(process: HANDLE) -> io::Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: `process` is a live process handle; `token` is closed below.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u64; 64];
    let mut needed = 0;
    // SAFETY: the buffer is 512 bytes, 8-byte aligned, and its size is passed.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            len_u32(buffer.len() * 8),
            &raw mut needed,
        )
    };
    let result = if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: on success the buffer starts with a TOKEN_USER whose SID points into it, and
        // the SID stays valid while `buffer` lives.
        unsafe { sid_text((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
    };
    close(token);
    result
}

/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: the caller promises a valid SID; `text` is freed with LocalFree.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `text` is a NUL-terminated wide string from the call above.
    let sid = unsafe { from_wide_ptr(text) };
    // SAFETY: allocated by `ConvertSidToStringSidW`.
    unsafe { LocalFree(text.cast()) };
    Ok(sid)
}

/// The owner of the pipe the client handle `pipe` is connected to, and the user of the process
/// serving it. Another user can create a pipe of this name first (names are machine-wide and
/// guessable), but can neither make this user its owner nor serve it from this user's process.
fn pipe_users(pipe: HANDLE) -> io::Result<(String, String)> {
    let mut owner: PSID = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: `pipe` is an open client handle with read-control access; the descriptor that
    // `owner` points into is freed below.
    let status = unsafe {
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(
            i32::try_from(status).unwrap_or(i32::MAX),
        ));
    }
    // SAFETY: `owner` points into `descriptor`, which is still allocated.
    let owner_sid = unsafe { sid_text(owner) };
    // SAFETY: allocated by `GetSecurityInfo`.
    unsafe { LocalFree(descriptor) };
    let mut pid = 0;
    // SAFETY: `pipe` is an open client handle; the out-pointer is valid.
    if unsafe { GetNamedPipeServerProcessId(pipe, &raw mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: plain call; the handle is closed below.
    let server = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if server.is_null() {
        return Err(io::Error::last_os_error());
    }
    let server_user = process_user(server);
    close(server);
    Ok((owner_sid?, server_user?))
}

/// A security descriptor that lets only the current user open the pipe, freed on drop.
struct UserOnly(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is immutable once built and only read by `CreateNamedPipeW`.
unsafe impl Send for UserOnly {}

impl UserOnly {
    fn new() -> io::Result<Self> {
        // Owned by this user, with a protected DACL of one entry, generic all for this user: no one
        // else, not even administrators or SYSTEM, may open the pipe. The owner is named outright:
        // left out, an elevated Synk's pipe would be owned by the Administrators group, and its own
        // second launch would refuse it as a stranger's.
        let user = user_sid()?;
        let sddl = to_wide_null(&format!("O:{user}D:P(A;;GA;;;{user})"));
        let mut descriptor = null_mut();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed in `drop`.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }
}

impl Drop for UserOnly {
    fn drop(&mut self) {
        // SAFETY: allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
        unsafe { LocalFree(self.0) };
    }
}

/// Create one instance of the pipe `name`. The first one claims the name, so no one else can
/// create it; remote clients are refused.
fn create_instance(name: &[u16], first: bool, security: &UserOnly) -> io::Result<HANDLE> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: len_u32(size_of::<SECURITY_ATTRIBUTES>()),
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    };
    let flags = if first {
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        PIPE_ACCESS_DUPLEX
    };
    // SAFETY: `name` is NUL-terminated and `attributes` outlives the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            flags,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            &raw const attributes,
        )
    };
    if pipe == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(pipe)
}

/// Serve the pipe `name`: each request is acknowledged and handed to `on_request` on a thread of
/// its own, until `exiting` is set; from then on requests are answered as not taken. Fails when
/// the pipe cannot be created (another process already owns the name).
pub(crate) fn serve(
    name: &str,
    exiting: Arc<AtomicBool>,
    on_request: impl Fn(Request) + Send + Sync + 'static,
) -> io::Result<()> {
    let wide_name = to_wide_null(name);
    let security = UserOnly::new()?;
    let first = create_instance(&wide_name, true, &security)? as usize;
    let on_request = Arc::new(on_request);
    let spawned = std::thread::Builder::new()
        .name("synk-hand-off".into())
        .spawn(move || {
            let mut pipe = first as HANDLE;
            loop {
                // SAFETY: `pipe` is a live server instance; a client that connected before this
                // call is reported as ERROR_PIPE_CONNECTED, which is a connection too.
                let connected = unsafe { ConnectNamedPipe(pipe, null_mut()) } != 0
                    // SAFETY: reads this thread's last error, set by `ConnectNamedPipe`.
                    || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                let next = create_instance(&wide_name, false, &security);
                if connected {
                    let on_request = Arc::clone(&on_request);
                    let exiting = Arc::clone(&exiting);
                    let client = pipe as usize;
                    let spawned = std::thread::Builder::new()
                        .name("synk-hand-off-client".into())
                        .spawn(move || answer(client as HANDLE, &exiting, &*on_request));
                    if spawned.is_err() {
                        close(pipe);
                    }
                } else {
                    close(pipe);
                }
                match next {
                    Ok(handle) => pipe = handle,
                    Err(err) => {
                        tracing::warn!(error = %err, "the hand-off pipe stopped");
                        return;
                    }
                }
            }
        });
    spawned.map(drop)
}

/// Read one request from a connected client, acknowledge it and act on it. Once `exiting` is set
/// the request is answered as not taken, so the launch starts Synk again instead of losing it.
fn answer(pipe: HANDLE, exiting: &AtomicBool, on_request: &dyn Fn(Request)) {
    let request = Request::decode(|buf| read_exact(pipe, buf)).map(Request::checked);
    let taken = !exiting.load(Ordering::Acquire);
    let ack = if taken { ACK_TAKEN } else { ACK_EXITING };
    if request.is_some() && write_all(pipe, &[ack]).is_ok() {
        // SAFETY: `pipe` is this thread's connected instance.
        unsafe { FlushFileBuffers(pipe) };
    }
    // SAFETY: as above; the instance is closed once and never used again.
    unsafe { DisconnectNamedPipe(pipe) };
    close(pipe);
    match request {
        Some(request) if taken => on_request(request),
        Some(_) => tracing::debug!("left a hand-off request to the next Synk: this one is exiting"),
        None => tracing::debug!("ignored a malformed hand-off request"),
    }
}

/// Hand `request` to the Synk serving `name`, bounding connect, write, and ack read under one
/// deadline `wait`, and return its answer (`ACK_TAKEN` or `ACK_EXITING`). Nothing is written
/// unless the pipe is owned and served by the user `me`.
fn deliver(name: &str, request: &Request, wait: Duration, me: &str) -> io::Result<u8> {
    let deadline = Instant::now() + wait;
    ask(connect(name, deadline)?, request, deadline, me)
}

/// [`deliver`] on the connected client handle `pipe`, which this closes.
fn ask(pipe: HANDLE, request: &Request, deadline: Instant, me: &str) -> io::Result<u8> {
    let event = create_manual_event();
    let sent = event.and_then(|event| {
        let res = pipe_users(pipe)
            .and_then(|(owner, server)| {
                if owner == me && server == me {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("the hand-off pipe belongs to {owner}, served as {server}"),
                    ))
                }
            })
            .and_then(|()| write_all_until(pipe, &request.encode(), event, deadline))
            .and_then(|()| {
                let mut ack = [0u8];
                read_exact_until(pipe, &mut ack, event, deadline)?;
                if matches!(ack[0], ACK_TAKEN | ACK_EXITING) {
                    Ok(ack[0])
                } else {
                    Err(io::Error::other("the running Synk refused the request"))
                }
            });
        close(event);
        res
    });
    close(pipe);
    sent
}

fn create_manual_event() -> io::Result<HANDLE> {
    // SAFETY: manual-reset, initially non-signaled, unnamed event; caller closes handle.
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    if event.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(event)
    }
}

fn remaining_ms(deadline: Instant) -> Option<u32> {
    let rem = deadline.checked_duration_since(Instant::now())?;
    if rem.is_zero() {
        return None;
    }
    let ms = rem.as_millis().clamp(1, u128::from(u32::MAX - 1));
    u32::try_from(ms).ok()
}

/// An overlapped client handle on the pipe `name`; retries until `deadline` while it does not
/// exist yet or is busy.
fn connect(name: &str, deadline: Instant) -> io::Result<HANDLE> {
    let wide_name = to_wide_null(name);
    loop {
        // SAFETY: `wide_name` is NUL-terminated; the server may only identify, not impersonate.
        let pipe = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if pipe != INVALID_HANDLE_VALUE {
            return Ok(pipe);
        }
        let err = io::Error::last_os_error();
        let Some(rem_ms) = remaining_ms(deadline) else {
            return Err(err);
        };
        if err.raw_os_error() == i32::try_from(ERROR_PIPE_BUSY).ok() {
            // SAFETY: as above.
            unsafe { WaitNamedPipeW(wide_name.as_ptr(), rem_ms.min(200)) };
        } else {
            std::thread::sleep(Duration::from_millis(u64::from(rem_ms.min(50))));
        }
    }
}

fn wait_overlapped(pipe: HANDLE, ov: &mut OVERLAPPED, deadline: Instant) -> io::Result<u32> {
    let mut transferred = 0u32;
    let Some(rem_ms) = remaining_ms(deadline) else {
        // SAFETY: `pipe` and `ov` are live for this pending I/O; wait for cancellation to complete
        // before returning so the kernel cannot touch `ov` or caller buffers after stack unwind.
        unsafe {
            CancelIoEx(pipe, &raw const *ov);
            GetOverlappedResult(pipe, &raw const *ov, &raw mut transferred, 1);
        }
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "hand-off pipe timed out",
        ));
    };
    // SAFETY: `ov.hEvent` is a live manual-reset event created by `create_manual_event`.
    let waited = unsafe { WaitForSingleObject(ov.hEvent, rem_ms) };
    if waited == WAIT_OBJECT_0 {
        // SAFETY: the overlapped operation has completed because its event is signaled.
        let ok = unsafe { GetOverlappedResult(pipe, &raw const *ov, &raw mut transferred, 0) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(transferred);
    }
    // SAFETY: cancel the pending I/O and block until the kernel completes cancellation so `ov`
    // and caller buffers remain valid until the kernel is done with them.
    unsafe {
        CancelIoEx(pipe, &raw const *ov);
        GetOverlappedResult(pipe, &raw const *ov, &raw mut transferred, 1);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "hand-off pipe timed out",
    ))
}

fn read_exact_until(
    pipe: HANDLE,
    mut buf: &mut [u8],
    event: HANDLE,
    deadline: Instant,
) -> io::Result<()> {
    while !buf.is_empty() {
        if remaining_ms(deadline).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "hand-off pipe timed out",
            ));
        }
        // SAFETY: `event` is a live manual-reset event.
        unsafe { ResetEvent(event) };
        // SAFETY: zero-initialized OVERLAPPED with valid manual-reset event.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;
        let want = len_u32(buf.len().min(1 << 20));
        // SAFETY: `buf` stays alive until `GetOverlappedResult` completes (or cancellation finishes).
        let ok = unsafe { ReadFile(pipe, buf.as_mut_ptr(), want, null_mut(), &raw mut ov) };
        let read = if ok != 0 {
            let mut n = 0u32;
            // SAFETY: operation completed synchronously; read byte count from `ov`.
            if unsafe { GetOverlappedResult(pipe, &raw const ov, &raw mut n, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            n
        } else {
            // SAFETY: reads last error from `ReadFile`.
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(
                    i32::try_from(err).unwrap_or(i32::MAX),
                ));
            }
            wait_overlapped(pipe, &mut ov, deadline)?
        };
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "hand-off pipe closed before reply",
            ));
        }
        buf = &mut buf[read as usize..];
    }
    Ok(())
}

fn write_all_until(
    pipe: HANDLE,
    mut buf: &[u8],
    event: HANDLE,
    deadline: Instant,
) -> io::Result<()> {
    while !buf.is_empty() {
        if remaining_ms(deadline).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "hand-off pipe timed out",
            ));
        }
        // SAFETY: `event` is a live manual-reset event.
        unsafe { ResetEvent(event) };
        // SAFETY: zero-initialized OVERLAPPED with valid manual-reset event.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;
        let want = len_u32(buf.len().min(1 << 20));
        // SAFETY: `buf` stays alive until `GetOverlappedResult` completes (or cancellation finishes).
        let ok = unsafe { WriteFile(pipe, buf.as_ptr(), want, null_mut(), &raw mut ov) };
        let written = if ok != 0 {
            let mut n = 0u32;
            // SAFETY: operation completed synchronously; read byte count from `ov`.
            if unsafe { GetOverlappedResult(pipe, &raw const ov, &raw mut n, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            n
        } else {
            // SAFETY: reads last error from `WriteFile`.
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(
                    i32::try_from(err).unwrap_or(i32::MAX),
                ));
            }
            wait_overlapped(pipe, &mut ov, deadline)?
        };
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "hand-off pipe accepted zero bytes",
            ));
        }
        buf = &buf[written as usize..];
    }
    Ok(())
}

fn read_exact(pipe: HANDLE, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let mut read = 0u32;
        let want = len_u32(buf.len().min(1 << 20));
        // SAFETY: `buf` has room for `want` bytes; a synchronous handle, so no OVERLAPPED.
        let ok = unsafe { ReadFile(pipe, buf.as_mut_ptr(), want, &raw mut read, null_mut()) };
        if ok == 0 || read == 0 {
            return Err(io::Error::last_os_error());
        }
        buf = &mut buf[read as usize..];
    }
    Ok(())
}

fn write_all(pipe: HANDLE, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let mut written = 0u32;
        let want = len_u32(buf.len().min(1 << 20));
        // SAFETY: `buf` holds `want` bytes; a synchronous handle, so no OVERLAPPED.
        let ok = unsafe { WriteFile(pipe, buf.as_ptr(), want, &raw mut written, null_mut()) };
        if ok == 0 || written == 0 {
            return Err(io::Error::last_os_error());
        }
        buf = &buf[written as usize..];
    }
    Ok(())
}

/// `path` with every 8.3 short component replaced by its long name, so the phone never gets
/// `REPORT~1.PDF`; unchanged when Windows cannot say (the file is gone).
pub(crate) fn long_path(path: &Path) -> PathBuf {
    let short: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut long = vec![0u16; 32_768];
    // SAFETY: `short` is NUL-terminated and `long` has the room passed.
    let len = unsafe { GetLongPathNameW(short.as_ptr(), long.as_mut_ptr(), len_u32(long.len())) }
        as usize;
    if len == 0 || len >= long.len() {
        return path.to_owned();
    }
    PathBuf::from(OsString::from_wide(&long[..len]))
}

fn close(handle: HANDLE) {
    if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
        // SAFETY: `handle` is open and every caller owns it and does not use it after this call.
        unsafe {
            CloseHandle(handle);
        }
    }
}

/// # Safety
/// `text` must point to a NUL-terminated UTF-16 string.
unsafe fn from_wide_ptr(text: *const u16) -> String {
    let mut len = 0;
    // SAFETY: the caller promises a NUL terminator.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` units were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) })
}

const NO_ANSWER_TEXT: &str = "Synk is already running, but it did not answer. An older version may still be running.\n\n\
     To quit it, find the Synk icon in the system tray (bottom-right corner; it may be under the ^ arrow), right-click it and choose Quit. Then start Synk again.";
const LOCK_FAILED_TEXT: &str =
    "Synk could not start: Windows refused to create its single-instance lock.\n\n\
     Check the Synk log for details, then start Synk again.";

fn show_dialog(text: &str) {
    let title = to_wide_null("Synk");
    let body = to_wide_null(text);
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call; there is no owner window.
    unsafe {
        MessageBoxW(
            null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    let mut out: Vec<u16> = s.encode_utf16().collect();
    out.push(0);
    out
}

#[cfg(test)]
mod tests;
