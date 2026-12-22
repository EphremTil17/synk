//! The command line: what one start of `synk-helper.exe` does.

use std::ffi::OsString;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows_sys::Win32::Foundation::{
    ERROR_ELEVATION_REQUIRED, ERROR_GEN_FAILURE, ERROR_INVALID_PARAMETER, HANDLE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{TokenElevation, TOKEN_QUERY};
use windows_sys::Win32::System::LibraryLoader::{
    SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::{
    injector, len_u32, security, service, setup, system_dir, wide, INSTALL_ARG, UNINSTALL_ARG,
};

/// Started by the service manager.
pub(crate) const SERVICE_ARG: &str = "--service";
/// Started by the service, with the two handles it passes on.
pub(crate) const INJECT_ARG: &str = "--inject";

/// How long an unelevated `--uninstall` waits for its elevated self, which gives up earlier.
const ELEVATED_WAIT_MS: u32 = 60_000;

/// Set in the environment of whatever this program starts to get administrator rights.
const ASKED: &str = "SYNK_HELPER_ASKED";

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Install { sid: String },
    Uninstall,
    Service,
    Inject { pipe: usize, service: usize },
}

impl Mode {
    /// Exactly the four documented forms; `None` for anything else.
    fn parse(args: impl IntoIterator<Item = OsString>) -> Option<Self> {
        let args: Vec<String> = args
            .into_iter()
            .map(OsString::into_string)
            .collect::<Result<_, _>>()
            .ok()?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match args[..] {
            [INSTALL_ARG, sid] if !sid.is_empty() => Some(Self::Install { sid: sid.into() }),
            [UNINSTALL_ARG] => Some(Self::Uninstall),
            [SERVICE_ARG] => Some(Self::Service),
            [INJECT_ARG, pipe, service] => Some(Self::Inject {
                pipe: parse_handle(pipe)?,
                service: parse_handle(service)?,
            }),
            _ => None,
        }
    }
}

fn parse_handle(text: &str) -> Option<usize> {
    let digits = text.bytes().all(|b| b.is_ascii_digit());
    text.parse().ok().filter(|&handle| digits && handle != 0)
}

/// Do what `args` say (without the exe's own name) and return the exit code, a Win32 error or 0.
pub fn run(args: impl IntoIterator<Item = OsString>) -> u32 {
    let Some(mode) = Mode::parse(args) else {
        return ERROR_INVALID_PARAMETER;
    };
    // DLLs loaded while running come from System32 only too (the imported ones: build.rs), and no
    // folder is kept in use by being the working directory.
    // SAFETY: a plain call.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if let Ok(dir) = system_dir() {
        let _ = std::env::set_current_dir(dir);
    }
    let result = match mode {
        Mode::Install { .. } if !elevated() => return ERROR_ELEVATION_REQUIRED,
        Mode::Install { sid } => setup::install(&sid),
        Mode::Uninstall if !elevated() => uninstall_elevated(),
        Mode::Uninstall => setup::uninstall(),
        Mode::Service => service::run(),
        Mode::Inject { pipe, service } => {
            // SAFETY: the service passed these two handles to this process and nothing else in it
            // uses them. Anyone else who starts the exe this way only reaches handles that are
            // invalid or their own.
            let [pipe, service] =
                [pipe, service].map(|raw| unsafe { OwnedHandle::from_raw_handle(raw as HANDLE) });
            injector::run(pipe, service)
        }
    };
    result.map_or_else(|err| exit_code(&err), |()| 0)
}

/// The Win32 code of `err`, never 0.
pub(crate) fn exit_code(err: &io::Error) -> u32 {
    err.raw_os_error()
        .map(i32::cast_unsigned)
        .filter(|&code| code != 0)
        .unwrap_or(ERROR_GEN_FAILURE)
}

fn elevated() -> bool {
    let mut token = std::ptr::null_mut();
    // SAFETY: this process's pseudo-handle and a valid out-pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return false;
    }
    // SAFETY: just opened, and owned by nothing else.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    security::token_number(
        std::os::windows::io::AsHandle::as_handle(&token),
        TokenElevation,
    )
    .is_ok_and(|elevated| elevated != 0)
}

/// Fail when this process was itself started by one that asked for administrator rights, which the
/// environment tells. With UAC turned off Windows may start the program without a prompt and without
/// the rights, and each would then start the next one for ever.
fn ask_once() -> io::Result<()> {
    if std::env::var_os(ASKED).is_some() {
        return Err(crate::win32_error(ERROR_ELEVATION_REQUIRED));
    }
    std::env::set_var(ASKED, "1");
    Ok(())
}

/// Settings > Apps starts `--uninstall` without administrator rights: ask for them, wait for that
/// process and take over its result.
fn uninstall_elevated() -> io::Result<()> {
    ask_once()?;
    let exe = std::env::current_exe()?;
    let (verb, arguments) = (wide("runas"), wide(UNINSTALL_ARG));
    let file = wide(exe.to_str().ok_or(io::ErrorKind::InvalidFilename)?);
    // SAFETY: SHELLEXECUTEINFOW is plain data for which all-zero is a valid empty value.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = len_u32(size_of::<SHELLEXECUTEINFOW>());
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = arguments.as_ptr();
    info.nShow = SW_HIDE;
    // SAFETY: `info` and the strings it points to outlive the call.
    if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.hProcess.is_null() {
        return Err(crate::win32_error(ERROR_GEN_FAILURE));
    }
    // SAFETY: the started process's handle, owned by nothing else.
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    let mut code = ERROR_GEN_FAILURE;
    // SAFETY: a live process handle and a valid out-pointer.
    unsafe {
        if WaitForSingleObject(process.as_raw_handle(), ELEVATED_WAIT_MS) == WAIT_OBJECT_0 {
            GetExitCodeProcess(process.as_raw_handle(), &raw mut code);
        } else {
            code = WAIT_TIMEOUT;
        }
    }
    match code {
        0 => Ok(()),
        code => Err(crate::win32_error(code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Option<Mode> {
        Mode::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn the_documented_forms_are_understood() {
        let sid = "S-1-5-21-1-2-3-1001";
        assert_eq!(
            parse(&["--install", sid]),
            Some(Mode::Install { sid: sid.into() })
        );
        assert_eq!(parse(&["--uninstall"]), Some(Mode::Uninstall));
        assert_eq!(parse(&["--service"]), Some(Mode::Service));
        assert_eq!(
            parse(&["--inject", "264", "268"]),
            Some(Mode::Inject {
                pipe: 264,
                service: 268
            })
        );
    }

    /// Each of these also goes through `run`, which must end at once with 87.
    #[test]
    fn every_other_form_is_refused() {
        for args in [
            &[][..],
            &[""],
            &["--install"],
            &["--install", ""],
            &["--install", "S-1-5-18", "more"],
            &["--INSTALL", "S-1-5-18"],
            &["S-1-5-18", "--install"],
            &["--uninstall", "S-1-5-18"],
            &["--uninstall "],
            &["/uninstall"],
            &["--service", "--install"],
            &["--inject"],
            &["--inject", "264"],
            &["--inject", "264", "268", "272"],
            &["--inject", "0", "268"],
            &["--inject", "264", "-1"],
            &["--inject", "+264", "268"],
            &["--inject", "0x108", "268"],
            &["--inject", "264", "99999999999999999999"],
            &["--help"],
        ] {
            assert_eq!(parse(args), None, "{args:?}");
            let code = run(args.iter().map(OsString::from));
            assert_eq!(code, ERROR_INVALID_PARAMETER, "{args:?}");
        }
    }

    #[test]
    fn administrator_rights_are_asked_for_once_and_not_by_the_program_that_was_started() {
        assert!(ask_once().is_ok());
        let err = ask_once().unwrap_err();
        assert_eq!(exit_code(&err), ERROR_ELEVATION_REQUIRED);
        std::env::remove_var(ASKED);
    }

    #[test]
    fn an_exit_code_is_the_windows_error_and_never_success() {
        assert_eq!(exit_code(&crate::win32_error(1072)), 1072);
        assert_eq!(exit_code(&crate::win32_error(0)), ERROR_GEN_FAILURE);
        assert_eq!(exit_code(&io::Error::other("no code")), ERROR_GEN_FAILURE);
    }
}
