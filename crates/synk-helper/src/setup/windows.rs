//! The real PC. Everything written here is writable by administrators only.

use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE,
    ERROR_SUCCESS, ERROR_TIMEOUT, GENERIC_WRITE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    SetFileSecurityW, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, MoveFileExW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL,
    MOVEFILE_DELAY_UNTIL_REBOOT, SYNCHRONIZE,
};
use windows_sys::Win32::System::Registry::{
    RegDeleteTreeW, RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ,
    REG_SZ,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx,
    SetServiceObjectSecurity, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SC_STATUS_PROCESS_INFO, SERVICE_ALL_ACCESS, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
    SERVICE_CONTROL_STOP, SERVICE_DEMAND_START, SERVICE_DISABLED, SERVICE_ERROR_NORMAL,
    SERVICE_NO_CHANGE, SERVICE_REQUIRED_PRIVILEGES_INFOW, SERVICE_STATUS, SERVICE_STATUS_PROCESS,
    SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

use super::Machine;
use crate::cli::SERVICE_ARG;
use crate::security::{entries, existing_user, Descriptor};
use crate::state::{self, State, REVISION_VALUE, STATE_KEY, USERS_VALUE};
use crate::{len_u32, wide, win32_error, DISPLAY_NAME, SERVICE_NAME, UNINSTALL_ARG};

const APPS_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Synk Helper";
const EVENT_SOURCE_KEY: &str =
    r"SYSTEM\CurrentControlSet\Services\EventLog\Application\Synk Helper";

/// Its messages 1..=1000 are just `%1`, so the helper needs no message file of its own.
const MESSAGE_FILE: &str = r"%SystemRoot%\System32\EventCreate.exe";
/// Errors, warnings and information.
const EVENT_TYPES: u32 = 7;

/// All waits of one run together.
const ALL_WAITS: Duration = Duration::from_secs(30);
/// How long a stopping service may take.
const STOP_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// What the service needs to start a process in a user's session and to see who is logged on to
/// it. The service manager takes everything else away from it.
const PRIVILEGES: &str =
    "SeTcbPrivilege\0SeAssignPrimaryTokenPrivilege\0SeIncreaseQuotaPrivilege\0";

/// Administrators and the system: everything. Users: read and run. Nothing is inherited.
const FOLDER_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
const EXE_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)";

/// Administrators and the system: everything. Each of `users`: start, and nothing else.
fn service_sddl(users: &[String]) -> String {
    format!(
        "D:P(A;;0xf01ff;;;SY)(A;;0xf01ff;;;BA){}",
        start_right(users)
    )
}

/// The access list `sddl` of a service with the entry that lets `user` start it, in Windows' own
/// spelling, so that one that is there already is recognised and not added again.
fn with_user(sddl: &str, user: &str) -> io::Result<String> {
    let entry = Descriptor::from_sddl(&format!("D:{}", start_right(&[user.to_owned()])))?;
    let entry = entry.to_sddl()?;
    let entry = entry.trim_start_matches("D:");
    let missing = if sddl.contains(entry) { "" } else { entry };
    Ok(format!("{sddl}{missing}"))
}

/// Each of `users`: start, and nothing else.
fn start_right(users: &[String]) -> String {
    entries("RP", users)
}

/// `exe` as a command line: in quotes, or Windows would try `C:\Program.exe` first.
fn command(exe: &Path, argument: &str) -> io::Result<String> {
    Ok(format!("\"{}\" {argument}", text(exe)?))
}

fn text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::ErrorKind::InvalidFilename.into())
}

pub(super) struct Windows {
    /// This program, read before anything changes: what is installed is what is running.
    image: Vec<u8>,
    exe: PathBuf,
    folder: PathBuf,
    /// Where the replaced exe waits until the update is through.
    aside: Option<PathBuf>,
    /// The end of [`ALL_WAITS`].
    deadline: Instant,
}

impl Windows {
    pub(super) fn new() -> io::Result<Self> {
        let exe = state::installed_exe()?;
        let folder = exe.parent().ok_or(io::ErrorKind::InvalidFilename)?;
        Ok(Self {
            image: fs::read(std::env::current_exe()?)?,
            folder: folder.to_owned(),
            exe,
            aside: None,
            deadline: Instant::now() + ALL_WAITS,
        })
    }

    /// Ask `done` until it says true, at most for `limit` and never past the end of all waits.
    fn wait_until(&self, limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = self.deadline.min(Instant::now() + limit);
        loop {
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Set only the start type of the service.
    fn set_start_type(start_type: u32) -> io::Result<bool> {
        let Some(service) = Service::open()? else {
            return Ok(false);
        };
        // SAFETY: an open service; null leaves every other setting as it is.
        let ok = unsafe {
            ChangeServiceConfigW(
                service.0,
                SERVICE_NO_CHANGE,
                start_type,
                SERVICE_NO_CHANGE,
                null(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
                null(),
            )
        };
        check(ok).map(|()| true)
    }
}

impl Machine for Windows {
    fn user(&mut self, sid: &str) -> io::Result<String> {
        existing_user(sid)
    }

    fn state(&mut self) -> io::Result<Option<State>> {
        state::read()
    }

    /// The revision last: with it the helper counts as installed.
    fn write_state(&mut self, state: &State) -> io::Result<()> {
        let mut users: Vec<u16> = state.users.iter().flat_map(|sid| wide(sid)).collect();
        users.push(0);
        set_value(STATE_KEY, USERS_VALUE, REG_MULTI_SZ, &bytes(&users))?;
        set_number(STATE_KEY, REVISION_VALUE, state.revision)
    }

    fn delete_state(&mut self) -> io::Result<()> {
        delete_key(STATE_KEY)
    }

    fn disable_service(&mut self) -> io::Result<bool> {
        Self::set_start_type(SERVICE_DISABLED)
    }

    fn stop_service(&mut self) -> io::Result<()> {
        let Some(service) = Service::open()? else {
            return Ok(());
        };
        let status = service.status()?;
        if status.dwCurrentState == SERVICE_STOPPED {
            return Ok(());
        }
        // Opened before the stop: afterwards the id could be another process's.
        // SAFETY: a plain call; a null handle is handled below.
        let process = unsafe { OpenProcess(SYNCHRONIZE, 0, status.dwProcessId) };
        let process = (!process.is_null()).then(|| {
            // SAFETY: just opened, and owned by nothing else.
            unsafe { OwnedHandle::from_raw_handle(process) }
        });
        // Asked again until it has stopped: a service that is still starting takes no stop yet.
        let mut asked = Ok(());
        let stopped = self.wait_until(STOP_WAIT, || {
            asked = service.ask_to_stop();
            let stopped = service
                .status()
                .is_ok_and(|now| now.dwCurrentState == SERVICE_STOPPED);
            stopped
                && process.as_ref().is_none_or(|process| {
                    // SAFETY: an open process handle.
                    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
                })
        });
        match asked {
            _ if stopped => Ok(()),
            Err(err)
                if !has_code(&err, ERROR_SERVICE_NOT_ACTIVE)
                    && !has_code(&err, ERROR_SERVICE_CANNOT_ACCEPT_CTRL) =>
            {
                Err(err)
            }
            _ => Err(win32_error(ERROR_TIMEOUT)),
        }
    }

    fn put_service(&mut self) -> io::Result<()> {
        let (name, display) = (wide(SERVICE_NAME), wide(DISPLAY_NAME));
        let command = wide(&command(&self.exe, SERVICE_ARG)?);
        let account = wide("LocalSystem");
        let service = if let Some(service) = Service::open()? {
            // SAFETY: an open service and NUL-terminated strings.
            check(unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_DISABLED,
                    SERVICE_ERROR_NORMAL,
                    command.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    account.as_ptr(),
                    null(),
                    display.as_ptr(),
                )
            })?;
            service
        } else {
            let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
            // SAFETY: an open service manager and NUL-terminated strings.
            Service::new(unsafe {
                CreateServiceW(
                    manager.0,
                    name.as_ptr(),
                    display.as_ptr(),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_DISABLED,
                    SERVICE_ERROR_NORMAL,
                    command.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    account.as_ptr(),
                    null(),
                )
            })?
        };
        let mut privileges = wide(PRIVILEGES);
        let privileges = SERVICE_REQUIRED_PRIVILEGES_INFOW {
            pmszRequiredPrivileges: privileges.as_mut_ptr(),
        };
        // SAFETY: an open service; the list ends with an empty string and outlives the call.
        check(unsafe {
            ChangeServiceConfig2W(
                service.0,
                SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
                (&raw const privileges).cast(),
            )
        })
    }

    fn admit_users(&mut self, users: &[String]) -> io::Result<()> {
        Service::open()?
            .ok_or_else(|| win32_error(ERROR_SERVICE_DOES_NOT_EXIST))?
            .set_access_list(&service_sddl(users))
    }

    fn admit_user(&mut self, user: &str) -> io::Result<bool> {
        let Some(service) = Service::open()? else {
            return Ok(false);
        };
        // SAFETY: an open service with every right.
        let now = unsafe { Descriptor::access_list_of_service(service.0) }?.to_sddl()?;
        // Also when nothing changes: it fails for a service that is marked for deletion.
        service.set_access_list(&with_user(&now, user)?)?;
        Ok(true)
    }

    fn enable_service(&mut self) -> io::Result<()> {
        if Self::set_start_type(SERVICE_DEMAND_START)? {
            Ok(())
        } else {
            Err(win32_error(ERROR_SERVICE_DOES_NOT_EXIST))
        }
    }

    fn delete_service(&mut self) -> io::Result<()> {
        let Some(service) = Service::open()? else {
            return Ok(());
        };
        // SAFETY: an open service.
        match check(unsafe { DeleteService(service.0) }) {
            Err(err) if has_code(&err, ERROR_SERVICE_MARKED_FOR_DELETE) => Ok(()),
            result => result,
        }
    }

    fn service_gone(&mut self, wait: Duration) -> bool {
        self.wait_until(wait, || matches!(Service::open(), Ok(None)))
    }

    fn make_folder(&mut self) -> io::Result<()> {
        make_folder(&self.folder, &Descriptor::from_sddl(FOLDER_SDDL)?)
    }

    fn has_exe(&mut self) -> bool {
        // Unless Windows says that it is not there, it is.
        self.exe.try_exists().unwrap_or(true)
    }

    fn set_exe_aside(&mut self) -> io::Result<()> {
        let aside = self.folder.join(leftover_name());
        match fs::rename(&self.exe, &aside) {
            Ok(()) => {
                self.aside = Some(aside);
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn write_exe(&mut self) -> io::Result<()> {
        write_file(&self.exe, &self.image, &Descriptor::from_sddl(EXE_SDDL)?)
    }

    fn restore_exe(&mut self) -> io::Result<()> {
        if let Some(aside) = self.aside.take() {
            discard(&self.exe)?;
            fs::rename(aside, &self.exe)?;
        }
        Ok(())
    }

    fn drop_old_exe(&mut self) -> io::Result<()> {
        self.aside.take().map_or(Ok(()), |aside| discard(&aside))
    }

    fn remove_exe(&mut self) -> io::Result<()> {
        discard(&self.exe)
    }

    fn remove_folder(&mut self) -> io::Result<()> {
        remove_folder(&self.folder)
    }

    fn add_event_source(&mut self) -> io::Result<()> {
        set_value(
            EVENT_SOURCE_KEY,
            "EventMessageFile",
            REG_EXPAND_SZ,
            &bytes(&wide(MESSAGE_FILE)),
        )?;
        set_number(EVENT_SOURCE_KEY, "TypesSupported", EVENT_TYPES)
    }

    fn remove_event_source(&mut self) -> io::Result<()> {
        delete_key(EVENT_SOURCE_KEY)
    }

    fn add_apps_entry(&mut self) -> io::Result<()> {
        let exe = text(&self.exe)?;
        let uninstall = command(&self.exe, UNINSTALL_ARG)?;
        for (name, value) in [
            ("DisplayName", DISPLAY_NAME),
            ("DisplayVersion", env!("CARGO_PKG_VERSION")),
            ("Publisher", "EphremTil17"),
            ("DisplayIcon", exe),
            ("UninstallString", &uninstall),
        ] {
            set_value(APPS_KEY, name, REG_SZ, &bytes(&wide(value)))?;
        }
        set_number(APPS_KEY, "NoModify", 1)?;
        set_number(APPS_KEY, "NoRepair", 1)
    }

    fn remove_apps_entry(&mut self) -> io::Result<()> {
        delete_key(APPS_KEY)
    }
}

/// An open service or service manager, closed on drop: an open handle keeps a deleted service
/// alive.
struct Service(SC_HANDLE);

impl Service {
    /// Take over what an opening call returned.
    fn new(handle: SC_HANDLE) -> io::Result<Self> {
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    /// The helper's service, if there is one.
    fn open() -> io::Result<Option<Self>> {
        let manager = manager(SC_MANAGER_CONNECT)?;
        // SAFETY: an open service manager and a NUL-terminated name.
        let service = Self::new(unsafe {
            OpenServiceW(manager.0, wide(SERVICE_NAME).as_ptr(), SERVICE_ALL_ACCESS)
        });
        match service {
            Ok(service) => Ok(Some(service)),
            Err(err) if has_code(&err, ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn set_access_list(&self, sddl: &str) -> io::Result<()> {
        let descriptor = Descriptor::from_sddl(sddl)?;
        // SAFETY: an open service and a valid descriptor.
        check(unsafe {
            SetServiceObjectSecurity(self.0, DACL_SECURITY_INFORMATION, descriptor.as_ptr())
        })
    }

    fn ask_to_stop(&self) -> io::Result<()> {
        // SAFETY: SERVICE_STATUS is plain data for which all-zero is valid.
        let mut last: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: an open service and a valid out-pointer.
        check(unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &raw mut last) })
    }

    fn status(&self) -> io::Result<SERVICE_STATUS_PROCESS> {
        // SAFETY: SERVICE_STATUS_PROCESS is plain data for which all-zero is valid.
        let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
        let mut needed = 0;
        // SAFETY: an open service; the pointer and size describe `status`.
        check(unsafe {
            QueryServiceStatusEx(
                self.0,
                SC_STATUS_PROCESS_INFO,
                (&raw mut status).cast(),
                len_u32(size_of::<SERVICE_STATUS_PROCESS>()),
                &raw mut needed,
            )
        })?;
        Ok(status)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: opened by the call `new` got it from, closed once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> io::Result<Service> {
    // SAFETY: null names this PC and its active database.
    Service::new(unsafe { OpenSCManagerW(null(), null(), access) })
}

/// The result of a Win32 call that returns 0 on failure.
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn has_code(err: &io::Error, code: u32) -> bool {
    err.raw_os_error() == Some(code.cast_signed())
}

/// Create `folder` with `security`, or give an existing one exactly that.
fn make_folder(folder: &Path, security: &Descriptor) -> io::Result<()> {
    let name = wide(text(folder)?);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: len_u32(size_of::<SECURITY_ATTRIBUTES>()),
        lpSecurityDescriptor: security.as_ptr(),
        bInheritHandle: 0,
    };
    // SAFETY: a NUL-terminated name; `attributes` outlives the call.
    match check(unsafe { CreateDirectoryW(name.as_ptr(), &raw const attributes) }) {
        Err(err) if has_code(&err, ERROR_ALREADY_EXISTS) => {
            // SAFETY: a NUL-terminated name and a valid descriptor.
            check(unsafe {
                SetFileSecurityW(
                    name.as_ptr(),
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    security.as_ptr(),
                )
            })
        }
        result => result,
    }
}

/// Write a new file that has `security` from its first moment.
fn write_file(path: &Path, content: &[u8], security: &Descriptor) -> io::Result<()> {
    let name = wide(text(path)?);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: len_u32(size_of::<SECURITY_ATTRIBUTES>()),
        lpSecurityDescriptor: security.as_ptr(),
        bInheritHandle: 0,
    };
    // SAFETY: a NUL-terminated name; `attributes` outlives the call.
    let file = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            &raw const attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if file == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just created, and owned by nothing else.
    let mut file = fs::File::from(unsafe { OwnedHandle::from_raw_handle(file) });
    file.write_all(content)?;
    file.sync_all()
}

/// A file name nobody can foresee, and never the live exe's.
fn leftover_name() -> String {
    // The standard library's hash keys are the random numbers at hand.
    let random = RandomState::new().build_hasher().finish();
    format!("synk-helper-{random:016x}.old")
}

/// Delete `file`. While it is running it can only be moved: to Windows' own temporary folder, where
/// users cannot touch it, to be deleted when the PC restarts. Its old name is free at once either
/// way, and a helper installed there before the restart is not deleted by it.
fn discard(file: &Path) -> io::Result<()> {
    match fs::remove_file(file) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {}
    }
    let moved = windows_dir()?.join("Temp").join(leftover_name());
    let moved = if fs::rename(file, &moved).is_ok() {
        moved
    } else {
        // Another drive, for example: stay in the folder.
        let moved = file.with_file_name(leftover_name());
        fs::rename(file, &moved)?;
        moved
    };
    delete_at_restart(&moved)
}

/// Remove `folder` with the files in it, the rest when the PC restarts. Windows then deletes a
/// folder only if it is empty, so a helper installed there in the meantime stays.
fn remove_folder(folder: &Path) -> io::Result<()> {
    let files = match fs::read_dir(folder) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for file in files {
        discard(&file?.path())?;
    }
    fs::remove_dir(folder).or_else(|_| delete_at_restart(folder))
}

fn delete_at_restart(path: &Path) -> io::Result<()> {
    // SAFETY: a NUL-terminated name; no new name means deletion.
    check(unsafe {
        MoveFileExW(
            wide(text(path)?).as_ptr(),
            null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    })
}

/// The Windows folder, asked from Windows rather than taken from the environment.
fn windows_dir() -> io::Result<PathBuf> {
    let mut path = [0u16; 260];
    // SAFETY: `path` has the length passed.
    let len =
        unsafe { GetSystemWindowsDirectoryW(path.as_mut_ptr(), len_u32(path.len())) } as usize;
    if len == 0 || len >= path.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf16_lossy(&path[..len]).into())
}

fn bytes(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

fn set_number(key: &str, name: &str, value: u32) -> io::Result<()> {
    set_value(key, name, REG_DWORD, &value.to_le_bytes())
}

/// Set one value under HKLM, creating the key if needed.
fn set_value(key: &str, name: &str, kind: u32, data: &[u8]) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated; the pointer and length describe `data`.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            kind,
            data.as_ptr().cast(),
            len_u32(data.len()),
        )
    };
    registry_result(status)
}

/// Delete a key under HKLM with everything in it.
fn delete_key(key: &str) -> io::Result<()> {
    // SAFETY: a NUL-terminated name.
    match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, wide(key).as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        status => registry_result(status),
    }
}

fn registry_result(status: u32) -> io::Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win32_error(status))
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsHandle;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, OPEN_EXISTING, READ_CONTROL,
    };

    use super::*;
    use crate::security::user_sid;

    const ANNA: &str = "S-1-5-21-1-2-3-1001";
    const BEN: &str = "S-1-5-21-1-2-3-1002";

    fn parsed(sddl: &str) -> String {
        Descriptor::from_sddl(sddl).unwrap().to_sddl().unwrap()
    }

    /// A5: exactly these entries, and nothing inherited from Program Files (the P).
    #[test]
    fn folder_and_exe_are_writable_by_administrators_and_the_system_only() {
        assert_eq!(
            parsed(FOLDER_SDDL),
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)"
        );
        assert_eq!(
            parsed(EXE_SDDL),
            "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)"
        );
        // Read and run, none of: write data, append, delete child, write attributes, delete,
        // write DACL, write owner.
        assert_eq!(0x0012_00A9 & (0x2 | 0x4 | 0x40 | 0x100 | 0x000D_0000), 0);
    }

    /// A5: a listed user can start the service (`RP`) and not stop, change or delete it.
    #[test]
    fn the_service_can_only_be_started_by_its_users() {
        let users = [ANNA.to_owned(), BEN.to_owned()];
        let everything = "CCDCLCSWRPWPDTLOCRSDRCWDWO";
        assert_eq!(
            parsed(&service_sddl(&users)),
            format!(
                "D:P(A;;{everything};;;SY)(A;;{everything};;;BA)(A;;RP;;;{ANNA})(A;;RP;;;{BEN})"
            )
        );
    }

    /// The access list of a newer helper keeps every entry it has, known here or not.
    #[test]
    fn a_user_is_added_to_a_service_without_touching_its_other_entries() {
        let newer = parsed("D:P(A;;0xf01ff;;;SY)(A;;0xf01ff;;;BA)(A;;LCRP;;;S-1-5-21-1-2-3-1001)");
        let with_ben = with_user(&newer, BEN).unwrap();
        assert_eq!(with_ben, format!("{newer}(A;;RP;;;{BEN})"));
        assert_eq!(parsed(&with_ben), with_ben, "still valid");
        assert_eq!(with_user(&with_ben, BEN).unwrap(), with_ben, "only once");
    }

    /// Read-only, on a service every Windows has.
    #[test]
    fn the_access_list_of_a_service_is_read_alone() {
        let manager = manager(SC_MANAGER_CONNECT).unwrap();
        // SAFETY: an open service manager and a NUL-terminated name.
        let service = Service::new(unsafe {
            OpenServiceW(manager.0, wide("EventLog").as_ptr(), READ_CONTROL)
        })
        .unwrap();
        // SAFETY: an open service with read-control access.
        let list = unsafe { Descriptor::access_list_of_service(service.0) }.unwrap();
        let list = list.to_sddl().unwrap();
        assert!(list.starts_with("D:"), "{list}");
        assert!(list.ends_with(')') && !list.contains("S:("), "{list}");
    }

    #[test]
    fn command_lines_quote_the_exe() {
        let exe = Path::new(r"C:\Program Files\Synk Helper\synk-helper.exe");
        assert_eq!(
            command(exe, SERVICE_ARG).unwrap(),
            r#""C:\Program Files\Synk Helper\synk-helper.exe" --service"#
        );
        assert_eq!(
            command(exe, UNINSTALL_ARG).unwrap(),
            r#""C:\Program Files\Synk Helper\synk-helper.exe" --uninstall"#
        );
    }

    #[test]
    fn a_leftover_never_has_the_live_name_or_an_earlier_ones() {
        let names = [leftover_name(), leftover_name()];
        assert_ne!(names[0], names[1]);
        for name in names {
            assert!(!name.eq_ignore_ascii_case(crate::EXE_NAME));
        }
    }

    /// A folder of this test's own.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let name = format!("synk-helper-{tag}-{}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// What Windows says about an existing file or folder.
    fn descriptor_of(path: &Path) -> String {
        // SAFETY: a NUL-terminated name; the handle is owned below.
        let handle = unsafe {
            CreateFileW(
                wide(text(path).unwrap()).as_ptr(),
                READ_CONTROL,
                FILE_SHARE_READ,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE);
        // SAFETY: just opened, and owned by nothing else.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Descriptor::of(handle.as_handle())
            .unwrap()
            .to_sddl()
            .unwrap()
    }

    /// The real file calls in a scratch folder, with this user where the administrators would be:
    /// a new folder and one that was there with other rights both end with exactly the given
    /// ones, and so does the exe.
    #[test]
    fn folder_and_exe_get_exactly_the_given_rights() {
        let scratch = Scratch::new("rights");
        let me = user_sid().unwrap();
        let security = |sddl: &str| {
            let sddl = sddl
                .replace("O:BA", &format!("O:{me}"))
                .replace(";;;BA)", &format!(";;;{me})"));
            Descriptor::from_sddl(&sddl).unwrap()
        };
        let (folder, exe) = (security(FOLDER_SDDL), security(EXE_SDDL));
        let without_label = |sddl: String| sddl.split("S:").next().unwrap().to_owned();
        fs::create_dir(&scratch.0).unwrap();
        for _ in 0..2 {
            make_folder(&scratch.0, &folder).unwrap();
            assert_eq!(
                without_label(descriptor_of(&scratch.0)),
                folder.to_sddl().unwrap()
            );
            fs::remove_dir(&scratch.0).unwrap();
        }
        make_folder(&scratch.0, &folder).unwrap();
        let file = scratch.0.join(crate::EXE_NAME);
        write_file(&file, b"image", &exe).unwrap();
        assert_eq!(without_label(descriptor_of(&file)), exe.to_sddl().unwrap());
        assert_eq!(fs::read(&file).unwrap(), b"image");
        assert!(write_file(&file, b"other", &exe).is_err(), "never over one");
        remove_folder(&scratch.0).unwrap();
        assert!(!scratch.0.exists());
        remove_folder(&scratch.0).unwrap();
        discard(&file).unwrap();
    }

    /// Windows lets a running exe be renamed but not deleted, which the update depends on.
    #[test]
    fn a_running_exe_can_be_set_aside_and_its_name_used_again() {
        let scratch = Scratch::new("running");
        fs::create_dir(&scratch.0).unwrap();
        let exe = scratch.0.join(crate::EXE_NAME);
        fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let mut running = Command::new(&exe)
            .args([
                "--ignored",
                "--exact",
                "setup::windows::tests::waits_for_input",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(fs::remove_file(&exe).is_err(), "in use");
        let aside = scratch.0.join(leftover_name());
        fs::rename(&exe, &aside).unwrap();
        fs::write(&exe, b"new").unwrap();
        drop(running.stdin.take());
        running.wait().unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
    }

    #[test]
    #[ignore = "only as the running exe of the test above"]
    fn waits_for_input() {
        let _ = io::stdin().read_line(&mut String::new());
    }

    #[test]
    fn windows_folder_is_a_real_folder() {
        assert!(windows_dir().unwrap().join("Temp").is_dir());
    }
}
