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
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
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
    FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

const MUTEX_NAME: &str = "Local\\SynkWindowsDaemon_SingleInstance_v1";

/// How long a later launch keeps trying to reach a Synk that is still starting (a cold start can
/// be slow).
const DELIVER_WAIT: Duration = Duration::from_secs(10);

/// Every request starts with this, then a kind byte.
const MAGIC: &[u8; 5] = b"SYNK1";
const KIND_SHOW: u8 = 1;
const KIND_SEND: u8 = 2;

/// The longest request accepted: far above the 32,767-character command line Explorer can pass.
const MAX_REQUEST: usize = 4 << 20;

/// What a later launch asks the running Synk to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    /// Show the window.
    Show,
    /// Send these files and folders to the phone.
    Send(Vec<PathBuf>),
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
        }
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
        // SAFETY: the name is a NUL-terminated UTF-16 string that outlives the call; the attributes are null.
        let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
        // SAFETY: reads the calling thread's last error, set by `CreateMutexW`.
        let last_error = unsafe { GetLastError() };

        let already_running = last_error == ERROR_ALREADY_EXISTS
            || (mutex.is_null() && last_error == ERROR_ACCESS_DENIED);
        if already_running {
            close(mutex);
            let delivered = request.is_some_and(|request| {
                user_sid()
                    .and_then(|me| deliver(pipe, request, wait, &me))
                    .is_ok()
            });
            return Launch::AlreadyRunning { delivered };
        }
        if mutex.is_null() {
            return Launch::LockFailed;
        }
        Launch::First(Self {
            mutex,
            pipe: pipe.to_owned(),
        })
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
/// its own. Fails when the pipe cannot be created (another process already owns the name).
pub(crate) fn serve(
    name: &str,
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
                    let client = pipe as usize;
                    let spawned = std::thread::Builder::new()
                        .name("synk-hand-off-client".into())
                        .spawn(move || answer(client as HANDLE, &*on_request));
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

/// Read one request from a connected client, acknowledge it and act on it.
fn answer(pipe: HANDLE, on_request: &dyn Fn(Request)) {
    let request = Request::decode(|buf| read_exact(pipe, buf)).map(Request::checked);
    if request.is_some() && write_all(pipe, &[1]).is_ok() {
        // SAFETY: `pipe` is this thread's connected instance.
        unsafe { FlushFileBuffers(pipe) };
    }
    // SAFETY: as above; the instance is closed once and never used again.
    unsafe { DisconnectNamedPipe(pipe) };
    close(pipe);
    if let Some(request) = request {
        on_request(request);
    } else {
        tracing::debug!("ignored a malformed hand-off request");
    }
}

/// Hand `request` to the Synk serving `name`, waiting up to `wait` for it to start listening.
/// Nothing is written unless the pipe is owned and served by the user `me`.
fn deliver(name: &str, request: &Request, wait: Duration, me: &str) -> io::Result<()> {
    let pipe = connect(name, wait)?;
    let sent = pipe_users(pipe).and_then(|(owner, server)| {
        if owner == me && server == me {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("the hand-off pipe belongs to {owner}, served as {server}"),
            ))
        }
    });
    let sent = sent
        .and_then(|()| write_all(pipe, &request.encode()))
        .and_then(|()| {
            let mut ack = [0u8];
            read_exact(pipe, &mut ack)?;
            if ack[0] == 1 {
                Ok(())
            } else {
                Err(io::Error::other("the running Synk refused the request"))
            }
        });
    close(pipe);
    sent
}

/// A client handle on the pipe `name`; retries while it does not exist yet or is busy.
fn connect(name: &str, wait: Duration) -> io::Result<HANDLE> {
    let wide_name = to_wide_null(name);
    let deadline = Instant::now() + wait;
    loop {
        // SAFETY: `wide_name` is NUL-terminated; the server may only identify, not impersonate.
        let pipe = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if pipe != INVALID_HANDLE_VALUE {
            return Ok(pipe);
        }
        let err = io::Error::last_os_error();
        if Instant::now() >= deadline {
            return Err(err);
        }
        if err.raw_os_error() == i32::try_from(ERROR_PIPE_BUSY).ok() {
            // SAFETY: as above.
            unsafe { WaitNamedPipeW(wide_name.as_ptr(), 200) };
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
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
