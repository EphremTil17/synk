//! The real service: the service manager's side, the pipe, and who is at its other end.

use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_CALL_NOT_IMPLEMENTED, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, NO_ERROR, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    RevertToSelf, TokenSessionId, SECURITY_ATTRIBUTES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, ImpersonateNamedPipeClient,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_STOP, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, OpenThreadToken, SetEvent, TerminateProcess,
    WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use super::{spawn, Happened, Host, Identity, Served};
use crate::cli::{exit_code, INJECT_ARG};
use crate::eventlog::{self, Entry};
use crate::security::{entries, token_number, token_user, Descriptor, SYSTEM_SID};
use crate::{len_u32, wide, PIPE_NAME, SERVICE_NAME};

/// An injector of an earlier service that crashed may hold the pipe's name for a moment.
const FIRST_INSTANCE_WAIT: Duration = Duration::from_secs(2);

/// Told to the service manager as the longest a stop or start takes.
const WAIT_HINT_MS: u32 = 5_000;

/// Bytes the pipe holds each way: more than one frame.
const PIPE_BUFFER: u32 = 4096;

/// Hand this process to the service manager; returns when the service has stopped.
pub(super) fn dispatch() -> io::Result<()> {
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: the table ends with an empty entry and outlives the call.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Called by the service manager. The arguments come from whoever started the service, so they
/// are not looked at.
unsafe extern "system" fn service_main(_count: u32, _arguments: *mut *mut u16) {
    let Ok(stop) = new_event() else {
        return;
    };
    // SAFETY: a NUL-terminated name; the event given to the handler is never closed, because the
    // handler may be called until the process ends.
    let status = unsafe {
        RegisterServiceCtrlHandlerExW(
            wide(SERVICE_NAME).as_ptr(),
            Some(control),
            stop.as_raw_handle(),
        )
    };
    let stop = std::mem::ManuallyDrop::new(stop);
    if status.is_null() {
        return;
    }
    let status = Status(status);
    status.set(SERVICE_START_PENDING, NO_ERROR);
    let code = match serve(stop.as_handle(), status) {
        Ok(()) => NO_ERROR,
        Err(error) => {
            let code = exit_code(&error);
            eventlog::write(&Entry::Failed {
                what: "The helper service stopped",
                error,
            });
            code
        }
    };
    // Every pipe handle is closed by now, so the next service can have the name.
    status.set(SERVICE_STOPPED, code);
}

fn serve(stop: BorrowedHandle<'_>, status: Status) -> io::Result<()> {
    let users = super::installed_users()?;
    let mut host = Windows::new(
        PIPE_NAME,
        Descriptor::from_sddl(&pipe_sddl(SYSTEM_SID, &users))?,
        stop.try_clone_to_owned()?,
        Some(status),
    )?;
    status.set(SERVICE_RUNNING, NO_ERROR);
    super::serve(&mut host, &users)
}

/// The service manager's requests: only a stop, passed on to the waiting thread.
unsafe extern "system" fn control(
    control: u32,
    _event: u32,
    _data: *mut core::ffi::c_void,
    stop: *mut core::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP => {
            // SAFETY: the event registered in `service_main`, never closed.
            unsafe { SetEvent(stop) };
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

#[derive(Clone, Copy)]
pub(super) struct Status(SERVICE_STATUS_HANDLE);

impl Status {
    fn set(self, state: u32, exit_code: u32) {
        let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP
            } else {
                0
            },
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: if pending { WAIT_HINT_MS } else { 0 },
        };
        // SAFETY: the handle the service manager gave this service, and a filled-in status.
        unsafe { SetServiceStatus(self.0, &raw const status) };
    }
}

/// Who may do what with the pipe: the system everything; each of `users` read and write, but not
/// create an instance of their own; nobody else anything. Sandboxed programs of those users, which
/// run below medium integrity, may not even open it: without the NX one that asks to neither read
/// nor write still could, and each connection, though refused, keeps the service from stopping.
pub(super) fn pipe_sddl(owner: &str, users: &[String]) -> String {
    format!(
        "O:{owner}D:P(A;;GA;;;SY){}S:(ML;;NWNRNX;;;ME)",
        entries("0x12019b", users)
    )
}

fn new_event() -> io::Result<OwnedHandle> {
    // SAFETY: manual-reset, initially non-signaled, unnamed event.
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just created, and owned by nothing else.
    Ok(unsafe { OwnedHandle::from_raw_handle(event) })
}

/// One pipe instance waiting for its client.
struct Listening {
    pipe: OwnedHandle,
    event: OwnedHandle,
    /// The pending connect, which Windows writes to until it ends.
    connect: Box<OVERLAPPED>,
    /// A client was there before the connect, which then never began: `connect` says nothing.
    at_once: bool,
}

impl Listening {
    fn new(name: &[u16], security: &Descriptor, first: bool) -> io::Result<Self> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: len_u32(size_of::<SECURITY_ATTRIBUTES>()),
            lpSecurityDescriptor: security.as_ptr(),
            bInheritHandle: 0,
        };
        let first = if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
        // SAFETY: `name` is NUL-terminated and `attributes` outlives the call.
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | first,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER,
                PIPE_BUFFER,
                0,
                &raw const attributes,
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just created, and owned by nothing else.
        Self::on(unsafe { OwnedHandle::from_raw_handle(pipe) })
    }

    /// Wait for the client of `pipe`, a new instance that one may have opened already.
    fn on(pipe: OwnedHandle) -> io::Result<Self> {
        let event = new_event()?;
        let mut at_once = false;
        // SAFETY: an all-zero OVERLAPPED is a valid empty one.
        let mut connect: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        connect.hEvent = event.as_raw_handle();
        loop {
            // SAFETY: a fresh instance; `connect` stays where it is until the operation has ended
            // (see `cancel`).
            let error = if unsafe { ConnectNamedPipe(pipe.as_raw_handle(), &raw mut *connect) } == 0
            {
                // SAFETY: reads this thread's last error, set by `ConnectNamedPipe`.
                unsafe { GetLastError() }
            } else {
                ERROR_IO_PENDING
            };
            match error {
                ERROR_IO_PENDING => break,
                ERROR_PIPE_CONNECTED => {
                    // A client was faster; nothing is pending that would signal the event.
                    at_once = true;
                    // SAFETY: a live event.
                    unsafe { SetEvent(event.as_raw_handle()) };
                    break;
                }
                // A client was faster and has already gone again.
                // SAFETY: a live server instance.
                ERROR_NO_DATA => unsafe {
                    DisconnectNamedPipe(pipe.as_raw_handle());
                },
                error => return Err(crate::win32_error(error)),
            }
        }
        Ok(Self {
            pipe,
            event,
            connect,
            at_once,
        })
    }

    /// End the wait for a client; true when one had connected first.
    fn cancel(&mut self) -> bool {
        if self.at_once {
            return true;
        }
        let mut transferred = 0;
        // SAFETY: this instance's own operation; waiting returns once it has ended, however it
        // did.
        unsafe {
            CancelIoEx(self.pipe.as_raw_handle(), &raw const *self.connect);
            GetOverlappedResult(
                self.pipe.as_raw_handle(),
                &raw const *self.connect,
                &raw mut transferred,
                1,
            ) != 0
        }
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        // Windows must be done with `connect` before it is freed.
        self.cancel();
    }
}

pub(super) struct Windows {
    name: Vec<u16>,
    security: Descriptor,
    stop: OwnedHandle,
    status: Option<Status>,
    listening: Listening,
}

impl Windows {
    /// Take the pipe `name` and listen on it.
    pub(super) fn new(
        name: &str,
        security: Descriptor,
        stop: OwnedHandle,
        status: Option<Status>,
    ) -> io::Result<Self> {
        let name = wide(name);
        let deadline = Instant::now() + FIRST_INSTANCE_WAIT;
        let listening = loop {
            match Listening::new(&name, &security, true) {
                Ok(listening) => break listening,
                Err(err) if Instant::now() >= deadline => return Err(err),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        Ok(Self {
            name,
            security,
            stop,
            status,
            listening,
        })
    }

    /// The connected instance; the next one already listens when it is handed out.
    fn take_client(&mut self) -> io::Result<OwnedHandle> {
        let next = Listening::new(&self.name, &self.security, false)?;
        let connected = std::mem::replace(&mut self.listening, next);
        connected.pipe.try_clone()
    }
}

impl Host for Windows {
    type Client = OwnedHandle;
    type Injector = OwnedHandle;

    fn next(
        &mut self,
        live: &[Served<OwnedHandle, OwnedHandle>],
        timeout: Option<Duration>,
    ) -> io::Result<Happened<OwnedHandle>> {
        let timeout = timeout.map_or(INFINITE, millis);
        loop {
            let handles: Vec<HANDLE> = [&self.stop, &self.listening.event]
                .into_iter()
                .chain(live.iter().map(|served| &served.injector))
                .map(AsRawHandle::as_raw_handle)
                .collect();
            // SAFETY: every handle is open and stays so during the call.
            let signalled = unsafe {
                WaitForMultipleObjects(len_u32(handles.len()), handles.as_ptr(), 0, timeout)
            };
            return match signalled {
                WAIT_FAILED => Err(io::Error::last_os_error()),
                WAIT_TIMEOUT => Ok(Happened::TimedOut),
                0 => Ok(Happened::Stop),
                1 if self.listening.cancel() => self.take_client().map(Happened::Connected),
                1 => {
                    // The client left before it was looked at.
                    self.listening = Listening::new(&self.name, &self.security, false)?;
                    continue;
                }
                at => Ok(Happened::Ended((at - WAIT_OBJECT_0) as usize - 2)),
            };
        }
    }

    fn identify(&mut self, client: &OwnedHandle) -> io::Result<Identity> {
        identify(client.as_handle())
    }

    fn session_user(&mut self, session: u32) -> io::Result<String> {
        let mut token = null_mut();
        // SAFETY: a valid out-pointer.
        if unsafe { WTSQueryUserToken(session, &raw mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just opened, and owned by nothing else.
        token_user(unsafe { OwnedHandle::from_raw_handle(token) }.as_handle())
    }

    fn start_injector(&mut self, client: &OwnedHandle, session: u32) -> io::Result<OwnedHandle> {
        let exe = std::env::current_exe()?;
        let token = spawn::token_for_session(session)?;
        spawn::spawn(
            spawn::without_privileges(token.as_handle())?.as_handle(),
            exe.to_str().ok_or(io::ErrorKind::InvalidFilename)?,
            client.as_handle(),
            |pipe, service| format!("{INJECT_ARG} {pipe} {service}"),
        )
    }

    fn disconnect(&mut self, client: &OwnedHandle) {
        // SAFETY: a live server instance.
        unsafe { DisconnectNamedPipe(client.as_raw_handle()) };
    }

    fn ended_within(&mut self, injector: &OwnedHandle, wait: Duration) -> bool {
        // SAFETY: a live process handle.
        unsafe { WaitForSingleObject(injector.as_raw_handle(), millis(wait)) == WAIT_OBJECT_0 }
    }

    fn kill(&mut self, injector: &OwnedHandle) {
        // SAFETY: a live process handle; the wait lets its pipe handle close.
        unsafe {
            TerminateProcess(injector.as_raw_handle(), 1);
            WaitForSingleObject(injector.as_raw_handle(), 1000);
        }
    }

    fn stop_listening(&mut self) -> Option<OwnedHandle> {
        if !self.listening.cancel() {
            return None;
        }
        self.take_client().ok()
    }

    fn stopping(&mut self) {
        if let Some(status) = self.status {
            status.set(SERVICE_STOP_PENDING, NO_ERROR);
        }
    }

    fn note(&mut self, entry: &Entry<'_>) {
        eventlog::write(entry);
    }
}

fn millis(wait: Duration) -> u32 {
    u32::try_from(wait.as_millis()).unwrap_or(INFINITE - 1)
}

/// The user and session of the program that opened the other end of `pipe`, from the token Windows
/// kept when it did. That works before anything is read only for a client that let itself be
/// identified and fixed its identity on opening, as Synk does. What
/// `GetNamedPipeClientSessionId` and `...ProcessId` say is not used: a client can make it up.
pub(super) fn identify(pipe: BorrowedHandle<'_>) -> io::Result<Identity> {
    // SAFETY: a live server instance; this thread stops impersonating below.
    if unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut token = null_mut();
    // SAFETY: this thread's pseudo-handle and a valid out-pointer; the token is opened as this
    // process, because a client that can only be identified may open nothing.
    let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &raw mut token) };
    let error = io::Error::last_os_error();
    // SAFETY: a plain call.
    if unsafe { RevertToSelf() } == 0 {
        // Going on as the client would be wrong in every way.
        std::process::abort();
    }
    if opened == 0 {
        return Err(error);
    }
    // SAFETY: just opened, and owned by nothing else.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    Ok(Identity {
        user: token_user(token.as_handle())?,
        session: token_number(token.as_handle(), TokenSessionId)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipe::tests::soon;
    use crate::pipe::Pipe;

    /// A new instance nobody waits on yet, and its name.
    fn instance(tag: &str) -> (OwnedHandle, String) {
        let name = format!(r"\\.\pipe\SynkHelperTest-{tag}-{}", std::process::id());
        // SAFETY: a NUL-terminated name and default security; the handle is owned below.
        let pipe = unsafe {
            CreateNamedPipeW(
                wide(&name).as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64,
                64,
                0,
                null(),
            )
        };
        assert_ne!(pipe, INVALID_HANDLE_VALUE);
        // SAFETY: just created, and owned by nothing else.
        (unsafe { OwnedHandle::from_raw_handle(pipe) }, name)
    }

    fn signalled(listening: &Listening) -> bool {
        // SAFETY: a live event.
        unsafe { WaitForSingleObject(listening.event.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    /// The moment between creating an instance and waiting on it: a client that opens it then is
    /// taken, and stays taken however often that is asked.
    #[test]
    fn a_client_that_was_there_before_the_wait_is_taken() {
        let (pipe, name) = instance("before");
        let mut client = Pipe::open(&name).unwrap();
        let mut listening = Listening::on(pipe).unwrap();
        assert!(listening.at_once);
        assert!(signalled(&listening));
        assert!(listening.cancel() && listening.cancel());
        let mut server = Pipe::from_handle(listening.pipe.try_clone().unwrap()).unwrap();
        drop(listening);
        server.write_all(b"!", soon()).unwrap();
        client.read_exact(&mut [0], soon()).unwrap();
    }

    #[test]
    fn a_client_that_came_and_went_before_the_wait_leaves_the_pipe_listening() {
        let (pipe, name) = instance("came-and-went");
        drop(Pipe::open(&name).unwrap());
        let mut listening = Listening::on(pipe).unwrap();
        assert!(!listening.at_once && !signalled(&listening));
        let _client = Pipe::open(&name).unwrap();
        assert!(listening.cancel(), "the next client");
        // Nobody in the case that is left: the wait ends without one.
        let (pipe, _) = instance("nobody");
        assert!(!Listening::on(pipe).unwrap().cancel());
    }
}
