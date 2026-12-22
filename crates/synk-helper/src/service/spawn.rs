//! Starting the injector in a user's session.

use std::ffi::c_void;
use std::io;
use std::mem::zeroed;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, DuplicateTokenEx, SecurityImpersonation, SetTokenInformation,
    TokenPrimary, TokenSessionId, DISABLE_MAX_PRIVILEGE, TOKEN_ALL_ACCESS,
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess,
    InitializeProcThreadAttributeList, OpenProcessToken, UpdateProcThreadAttribute,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use crate::{len_u32, system_dir, wide};

/// The process may not start others (`PROCESS_CREATION_CHILD_PROCESS_RESTRICTED`).
const NO_CHILDREN: u32 = 1;

/// This service's own token, moved to `session`. Needs the right to act as part of the system.
pub(super) fn token_for_session(session: u32) -> io::Result<OwnedHandle> {
    let mut own = null_mut();
    // SAFETY: this process's pseudo-handle and a valid out-pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &raw mut own) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, and owned by nothing else.
    let own = unsafe { OwnedHandle::from_raw_handle(own) };
    let mut moved = null_mut();
    // SAFETY: an open token and a valid out-pointer.
    let ok = unsafe {
        DuplicateTokenEx(
            own.as_raw_handle(),
            TOKEN_ALL_ACCESS,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &raw mut moved,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just created, and owned by nothing else.
    let moved = unsafe { OwnedHandle::from_raw_handle(moved) };
    // SAFETY: the pointer and size describe `session`.
    let ok = unsafe {
        SetTokenInformation(
            moved.as_raw_handle(),
            TokenSessionId,
            (&raw const session).cast(),
            4,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(moved)
}

/// `token` without its privileges. That is hardening and not a boundary: the user is still the
/// system.
pub(super) fn without_privileges(token: BorrowedHandle<'_>) -> io::Result<OwnedHandle> {
    let mut stripped = null_mut();
    // SAFETY: an open token, no lists, and a valid out-pointer.
    let ok = unsafe {
        CreateRestrictedToken(
            token.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE,
            0,
            null(),
            0,
            null(),
            0,
            null(),
            &raw mut stripped,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just created, and owned by nothing else.
    Ok(unsafe { OwnedHandle::from_raw_handle(stripped) })
}

/// Start `exe` with `token` on the user's desktop. It inherits a copy of `pipe` and a handle to
/// this process that is good for waiting only; `arguments` gets their two values and returns the
/// rest of the command line. Returns the process.
///
/// `exe` must be a windows-subsystem program: a console one would need a console host, which it may
/// not start.
///
/// Microsoft documents handle inheritance into another session as unsupported, but it works, and
/// Sunshine and Chrome Remote Desktop depend on it.
pub(super) fn spawn(
    token: BorrowedHandle<'_>,
    exe: &str,
    pipe: BorrowedHandle<'_>,
    arguments: impl FnOnce(usize, usize) -> String,
) -> io::Result<OwnedHandle> {
    // SAFETY: the pseudo-handle of this process is always valid and needs no closing.
    let this = unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) };
    // Inheritable copies exist only here, and only the handle list below passes them on.
    let pipe = inheritable(pipe, None)?;
    let service = inheritable(this, Some(SYNCHRONIZE))?;
    let handles: [HANDLE; 2] = [pipe.as_raw_handle(), service.as_raw_handle()];
    let arguments = arguments(handles[0] as usize, handles[1] as usize);
    let mut command = wide(&format!("\"{exe}\" {arguments}"));
    let (exe, folder, mut desktop) = (wide(exe), wide(&system_dir()?), wide(r"winsta0\default"));

    let mut attributes = Attributes::new(2)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, &NO_CHILDREN)?;

    // SAFETY: both are plain data for which all-zero is a valid empty value.
    let (mut startup, mut started): (STARTUPINFOEXW, PROCESS_INFORMATION) =
        unsafe { (zeroed(), zeroed()) };
    startup.StartupInfo.cb = len_u32(size_of::<STARTUPINFOEXW>());
    // No standard handles: left out, the new process would get the numbers of this one's.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    startup.lpAttributeList = attributes.as_ptr();
    // SAFETY: every string is NUL-terminated and outlives the call, as do the attribute list and
    // the values it points to; `command` is writable as required.
    let ok = unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            exe.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT,
            null(),
            folder.as_ptr(),
            (&raw const startup).cast(),
            &raw mut started,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles were just opened for this function alone.
    unsafe {
        drop(OwnedHandle::from_raw_handle(started.hThread));
        Ok(OwnedHandle::from_raw_handle(started.hProcess))
    }
}

/// A copy of `handle` that a new process can inherit, with `access` or the same access.
fn inheritable(handle: BorrowedHandle<'_>, access: Option<u32>) -> io::Result<OwnedHandle> {
    let mut copy = null_mut();
    let options = if access.is_none() {
        DUPLICATE_SAME_ACCESS
    } else {
        0
    };
    // SAFETY: an open handle, this process on both sides, and a valid out-pointer.
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle.as_raw_handle(),
            GetCurrentProcess(),
            &raw mut copy,
            access.unwrap_or(0),
            1,
            options,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just created, and owned by nothing else.
    Ok(unsafe { OwnedHandle::from_raw_handle(copy) })
}

/// The extra attributes of a process to create.
struct Attributes(Vec<usize>);

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: with no list this only reports the size it needs.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &raw mut size) };
        let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: `list` has the `size` bytes asked for, aligned for pointers.
        let ok = unsafe {
            InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), count, 0, &raw mut size)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(list))
    }

    const fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    /// Set one attribute. Only the address of `value` is kept, so it must outlive this list.
    fn set<T>(&mut self, attribute: u32, value: &T) -> io::Result<()> {
        // SAFETY: the list was initialised with room for every attribute set; the pointer and size
        // describe `value`.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                std::ptr::from_ref(value).cast::<c_void>(),
                size_of::<T>(),
                null_mut(),
                null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialised in `new`, deleted once.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsHandle;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Security::TokenSessionId;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    use super::*;
    use crate::pipe::tests::{pair, soon};
    use crate::pipe::Pipe;
    use crate::security::token_number;

    /// The real start, with this test program as the exe and this user's own token, which needs no
    /// special rights: the child gets both handles, no others by accident, and may not start
    /// anything. Only the move to another session cannot be tried here.
    #[test]
    fn the_started_process_has_its_two_handles_and_no_children() {
        let mut own = null_mut();
        // SAFETY: this process's pseudo-handle and a valid out-pointer.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &raw mut own) };
        // SAFETY: just opened, and owned by nothing else.
        let own = unsafe { OwnedHandle::from_raw_handle(own) };
        let token = without_privileges(own.as_handle()).unwrap();
        let session = |token: &OwnedHandle| token_number(token.as_handle(), TokenSessionId);
        assert_eq!(session(&token).unwrap(), session(&own).unwrap());

        let (server, mut client) = pair("spawn");
        let exe = std::env::current_exe().unwrap();
        let process = spawn(
            token.as_handle(),
            exe.to_str().unwrap(),
            server.as_handle(),
            |pipe, service| {
                format!(
                    "--ignored --exact service::spawn::tests::the_child_process \
                     pipe={pipe} service={service}"
                )
            },
        )
        .unwrap();
        drop(server);
        let mut said = [0u8; 2];
        client.read_exact(&mut said, soon()).unwrap();
        assert_eq!(said, [1, 1], "[service still running, child refused]");
        client.write_all(&[0], soon()).unwrap();
        // SAFETY: a live process handle.
        let ended = unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
        assert_eq!(ended, 0);
        assert!(
            client.read_exact(&mut said, soon()).is_err(),
            "the child held the last handle of its end"
        );
    }

    /// The other half of the test above, run as its child process.
    #[test]
    #[ignore = "only as the child process of the test above"]
    fn the_child_process() {
        let handle = |name: &str| {
            let value = std::env::args().find_map(|arg| Some(arg.strip_prefix(name)?.to_owned()));
            let value: usize = value.unwrap().parse().unwrap();
            // SAFETY: inherited by this process for this use alone.
            unsafe { OwnedHandle::from_raw_handle(value as HANDLE) }
        };
        let service = handle("service=");
        // SAFETY: a live process handle.
        let running = unsafe { WaitForSingleObject(service.as_raw_handle(), 0) } != 0;
        let refused = Command::new("cmd.exe")
            .args(["/c", "exit"])
            .status()
            .is_err();
        let mut pipe = Pipe::from_handle(handle("pipe="))
            .unwrap()
            .with_stop(service);
        let soon = Instant::now() + Duration::from_secs(5);
        pipe.write_all(&[u8::from(running), u8::from(refused)], soon)
            .unwrap();
        pipe.read_exact(&mut [0], soon).unwrap();
    }
}
