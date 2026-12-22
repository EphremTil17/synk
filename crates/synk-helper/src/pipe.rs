//! A local pipe with a time limit on everything it does.

use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_IO_PENDING, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, WaitForMultipleObjects, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::{len_u32, wide, win32_error};

/// One end of a pipe opened for overlapped input and output, closed on drop. Every call has a
/// deadline and leaves nothing running when it returns.
#[derive(Debug)]
pub struct Pipe {
    handle: OwnedHandle,
    /// Signalled when the one operation in flight ends.
    event: OwnedHandle,
    /// Ends every wait once it is signalled.
    stop: Option<OwnedHandle>,
}

impl Pipe {
    /// Open the client end of the pipe `name`, one try. The server can see who this is, before it
    /// reads anything, but cannot act as this user.
    pub fn open(name: &str) -> io::Result<Self> {
        Self::open_wide(&wide(name))
    }

    /// [`Pipe::open`], tried until `deadline` while the pipe does not exist yet or is busy.
    pub fn connect(name: &str, deadline: Instant) -> io::Result<Self> {
        let name = wide(name);
        loop {
            let err = match Self::open_wide(&name) {
                Ok(pipe) => return Ok(pipe),
                Err(err) => err,
            };
            let Some(rem_ms) = remaining_ms(deadline) else {
                return Err(err);
            };
            if err.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed()) {
                // SAFETY: `name` is NUL-terminated.
                unsafe { WaitNamedPipeW(name.as_ptr(), rem_ms.min(200)) };
            } else {
                std::thread::sleep(Duration::from_millis(u64::from(rem_ms.min(50))));
            }
        }
    }

    /// `name` must be NUL-terminated.
    fn open_wide(name: &[u16]) -> io::Result<Self> {
        // SAFETY: `name` is NUL-terminated; the server may only identify, not impersonate.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just opened, and owned by nothing else.
        Self::from_handle(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    /// Take over an end that is already open; it must have been opened with `FILE_FLAG_OVERLAPPED`.
    pub fn from_handle(handle: OwnedHandle) -> io::Result<Self> {
        // SAFETY: manual-reset, initially non-signaled, unnamed event.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just created, and owned by nothing else.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        Ok(Self {
            handle,
            event,
            stop: None,
        })
    }

    /// Fail every read and write, also one that is waiting, once `stop` is signalled: an event, or
    /// a process that ends.
    #[must_use]
    pub fn with_stop(mut self, stop: OwnedHandle) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Fill `buf`, or fail once `deadline` has passed.
    pub fn read_exact(&mut self, buf: &mut [u8], deadline: Instant) -> io::Result<()> {
        self.read_until(buf, Some(deadline))
    }

    /// Fill `buf`, however long it takes: only the other end or the stop handle ends the wait.
    pub fn read_exact_untimed(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.read_until(buf, None)
    }

    fn read_until(&mut self, mut buf: &mut [u8], deadline: Option<Instant>) -> io::Result<()> {
        while !buf.is_empty() {
            let (at, want) = (buf.as_mut_ptr(), len_u32(buf.len().min(1 << 20)));
            let read = self.transfer(deadline, |pipe, ov| {
                // SAFETY: `at` and `want` lie in `buf`, which outlives `transfer`.
                unsafe { ReadFile(pipe.as_raw_handle(), at, want, null_mut(), ov) }
            })?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the pipe closed before the reply",
                ));
            }
            buf = &mut buf[read as usize..];
        }
        Ok(())
    }

    /// Write all of `buf`, or fail once `deadline` has passed.
    pub fn write_all(&mut self, buf: &[u8], deadline: Instant) -> io::Result<()> {
        self.write_until(buf, Some(deadline))
    }

    /// Write all of `buf`, however long it takes: only the other end or the stop handle ends the
    /// wait.
    pub fn write_all_untimed(&mut self, buf: &[u8]) -> io::Result<()> {
        self.write_until(buf, None)
    }

    fn write_until(&mut self, mut buf: &[u8], deadline: Option<Instant>) -> io::Result<()> {
        while !buf.is_empty() {
            let (at, want) = (buf.as_ptr(), len_u32(buf.len().min(1 << 20)));
            let written = self.transfer(deadline, |pipe, ov| {
                // SAFETY: `at` and `want` lie in `buf`, which outlives `transfer`.
                unsafe { WriteFile(pipe.as_raw_handle(), at, want, null_mut(), ov) }
            })?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the pipe accepted zero bytes",
                ));
            }
            buf = &buf[written as usize..];
        }
        Ok(())
    }

    /// Start one read or write with `start` and wait for it; returns the bytes it moved. When this
    /// returns the operation has ended, so the kernel no longer touches the caller's buffer.
    fn transfer(
        &mut self,
        deadline: Option<Instant>,
        start: impl FnOnce(BorrowedHandle<'_>, *mut OVERLAPPED) -> i32,
    ) -> io::Result<u32> {
        if wait_ms(deadline).is_none() {
            return Err(timed_out());
        }
        let pipe = self.handle.as_raw_handle();
        // SAFETY: `event` is a live manual-reset event.
        unsafe { ResetEvent(self.event.as_raw_handle()) };
        // SAFETY: an all-zero OVERLAPPED is a valid empty one.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = self.event.as_raw_handle();
        if start(self.handle.as_handle(), &raw mut ov) == 0 {
            // SAFETY: reads this thread's last error, set by the call in `start`.
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(win32_error(err));
            }
        }
        let waited = self.wait_for_event(deadline);
        if waited.is_err() {
            // SAFETY: `ov` is this pipe's operation; the wait below lets it end before `ov` and
            // the caller's buffer go.
            unsafe { CancelIoEx(pipe, &raw const ov) };
        }
        let mut transferred = 0u32;
        // SAFETY: `ov` belongs to an operation on `pipe`; waiting returns once it has ended.
        let ok = unsafe { GetOverlappedResult(pipe, &raw const ov, &raw mut transferred, 1) };
        waited?;
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(transferred)
    }

    /// Wait until the operation in flight ends; an error when `deadline` or the stop handle was
    /// first. The stop handle also counts when the operation has ended already, or a client with
    /// always more to say would never let it be noticed.
    fn wait_for_event(&self, deadline: Option<Instant>) -> io::Result<()> {
        const SECOND: u32 = WAIT_OBJECT_0 + 1;
        let event = self.event.as_raw_handle();
        let stop = self.stop.as_ref().map(AsRawHandle::as_raw_handle);
        // Of two that are signalled Windows names the first.
        let handles = [stop.unwrap_or(event), event];
        let count = if stop.is_some() { 2 } else { 1 };
        let rem_ms = wait_ms(deadline).ok_or_else(timed_out)?;
        // SAFETY: the first `count` handles are open and stay so during the call.
        match unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, rem_ms) } {
            WAIT_OBJECT_0 if stop.is_some() => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "told to stop",
            )),
            WAIT_OBJECT_0 | SECOND => Ok(()),
            WAIT_TIMEOUT => Err(timed_out()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl AsHandle for Pipe {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the pipe timed out")
}

/// How long to wait: without a deadline forever, `None` once it has passed.
fn wait_ms(deadline: Option<Instant>) -> Option<u32> {
    deadline.map_or(Some(INFINITE), remaining_ms)
}

/// The time left until `deadline` in milliseconds, at least 1; `None` once it has passed.
fn remaining_ms(deadline: Instant) -> Option<u32> {
    let rem = deadline.checked_duration_since(Instant::now())?;
    if rem.is_zero() {
        return None;
    }
    let ms = rem.as_millis().clamp(1, u128::from(u32::MAX - 1));
    u32::try_from(ms).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::ptr::null;

    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS};

    use super::*;

    /// A connected pair on a pipe of this test run's own.
    pub(crate) fn pair(tag: &str) -> (Pipe, Pipe) {
        let name = format!(r"\\.\pipe\SynkHelperTest-{tag}-{}", std::process::id());
        // SAFETY: a NUL-terminated name and default security.
        let server = unsafe {
            CreateNamedPipeW(
                wide(&name).as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64,
                64,
                0,
                null::<SECURITY_ATTRIBUTES>(),
            )
        };
        assert_ne!(server, INVALID_HANDLE_VALUE);
        // SAFETY: just created, and owned by nothing else.
        let server = Pipe::from_handle(unsafe { OwnedHandle::from_raw_handle(server) }).unwrap();
        (server, Pipe::open(&name).unwrap())
    }

    pub(crate) fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn bytes_arrive_whole_however_they_were_split() {
        let (mut server, mut client) = pair("split");
        let sent: Vec<u8> = (0..=255).collect();
        let expected = sent.clone();
        let writer = std::thread::spawn(move || {
            for part in sent.chunks(50) {
                client.write_all(part, soon()).unwrap();
            }
            client
        });
        let mut got = [0u8; 256];
        server.read_exact(&mut got, soon()).unwrap();
        assert_eq!(got[..], expected[..]);
        drop(writer.join().unwrap());
        assert!(server.read_exact(&mut got, soon()).is_err(), "closed");
    }

    #[test]
    fn a_silent_or_full_pipe_ends_at_the_deadline_and_stays_usable() {
        let (mut server, mut client) = pair("deadline");
        let limit = Duration::from_millis(80);
        let started = Instant::now();
        let err = client
            .read_exact(&mut [0u8; 1], started + limit)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let err = client
            .write_all(&[0u8; 4096], Instant::now() + limit)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "nobody reads");
        assert!(started.elapsed() < Duration::from_secs(2));

        server.write_all(b"ok", soon()).unwrap();
        let mut got = [0u8; 2];
        client.read_exact(&mut got, soon()).unwrap();
        assert_eq!(&got, b"ok");
    }

    /// A client that always has the next bytes ready must not keep the injector going after the
    /// service has ended: no read of it ever has to wait.
    #[test]
    fn the_stop_handle_ends_an_operation_that_need_not_wait() {
        let (server, mut client) = pair("stopped");
        // SAFETY: a signalled, unnamed event, owned by nothing else.
        let stop = unsafe { OwnedHandle::from_raw_handle(CreateEventW(null(), 1, 1, null())) };
        let mut server = server.with_stop(stop);
        client.write_all(b"more", soon()).unwrap();
        let err = server.read_exact_untimed(&mut [0u8; 2]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn a_missing_pipe_is_tried_until_the_deadline() {
        let started = Instant::now();
        let name = r"\\.\pipe\SynkHelperTest-nobody-serves-this";
        assert!(Pipe::connect(name, started + Duration::from_millis(120)).is_err());
        assert!(started.elapsed() >= Duration::from_millis(100));
    }
}
