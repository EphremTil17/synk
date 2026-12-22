//! The record that the helper is installed, in HKLM: every user can read it, only administrators
//! can write it.

use std::io;
use std::path::PathBuf;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS, RRF_RT_REG_DWORD, RRF_RT_REG_MULTI_SZ,
    RRF_SUBKEY_WOW6464KEY,
};
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};

use crate::{from_wide_ptr, len_u32, wide, win32_error, DISPLAY_NAME, EXE_NAME};

/// Under HKLM, in the 64-bit view.
pub const STATE_KEY: &str = r"SOFTWARE\Synk Helper";
pub(crate) const REVISION_VALUE: &str = "Revision";
pub(crate) const USERS_VALUE: &str = "Users";

/// What the last install wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// The installed helper's [`crate::REVISION`].
    pub revision: u32,
    /// The SIDs of the users the helper is turned on for.
    pub users: Vec<String>,
}

/// The installed state; `None` when the helper is not installed.
pub fn read() -> io::Result<Option<State>> {
    read_key(STATE_KEY)
}

fn read_key(key: &str) -> io::Result<Option<State>> {
    let mut revision = [0u8; 4];
    if get_value(key, REVISION_VALUE, RRF_RT_REG_DWORD, &mut revision)? != Some(4) {
        return Ok(None);
    }
    Ok(Some(State {
        revision: u32::from_le_bytes(revision),
        users: read_strings(key, USERS_VALUE)?.unwrap_or_default(),
    }))
}

fn read_strings(key: &str, value: &str) -> io::Result<Option<Vec<String>>> {
    let mut buffer = vec![0u8; 4096];
    loop {
        match get_value(key, value, RRF_RT_REG_MULTI_SZ, &mut buffer) {
            Ok(None) => return Ok(None),
            Ok(Some(len)) => return Ok(Some(split_strings(&buffer[..len]))),
            Err(err) if err.raw_os_error() == Some(ERROR_MORE_DATA.cast_signed()) => {
                let larger = buffer.len() * 2;
                buffer.resize(larger, 0);
            }
            Err(err) => return Err(err),
        }
    }
}

/// The strings of a `REG_MULTI_SZ`: NUL-terminated one after another, an empty one ends the list.
fn split_strings(bytes: &[u8]) -> Vec<String> {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    units
        .split(|&unit| unit == 0)
        .take_while(|text| !text.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Read one value of HKLM\\`key` into `buffer` and return its length; `None` when the key or the
/// value does not exist.
fn get_value(
    key: &str,
    value: &str,
    kind: REG_ROUTINE_FLAGS,
    buffer: &mut [u8],
) -> io::Result<Option<usize>> {
    let (key, value) = (wide(key), wide(value));
    let mut len = len_u32(buffer.len());
    // SAFETY: both names are NUL-terminated; the pointer and length describe `buffer`.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            kind | RRF_SUBKEY_WOW6464KEY,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    match status {
        ERROR_SUCCESS => Ok(Some((len as usize).min(buffer.len()))),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
        error => Err(win32_error(error)),
    }
}

/// Where the helper is or would be installed. Asked from Windows, never taken from an environment
/// variable, which the user can set.
pub fn installed_exe() -> io::Result<PathBuf> {
    let mut path = null_mut();
    // SAFETY: a known folder id and a valid out-pointer; the string is freed below.
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &raw mut path) };
    let folder = if result == 0 {
        // SAFETY: on success `path` is a NUL-terminated string.
        Ok(unsafe { from_wide_ptr(path) })
    } else {
        Err(io::Error::from_raw_os_error(result))
    };
    // SAFETY: documented to be freed by the caller, whether the call succeeded or not.
    unsafe { CoTaskMemFree(path.cast()) };
    Ok([&folder?, DISPLAY_NAME, EXE_NAME].iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only, on values every Windows has.
    const SESSION_MANAGER: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager";

    #[test]
    fn values_are_read_and_missing_ones_are_told_apart_from_errors() {
        let boot = read_strings(SESSION_MANAGER, "BootExecute")
            .unwrap()
            .unwrap();
        assert!(boot[0].starts_with("autocheck"), "{boot:?}");
        let mut number = [0; 4];
        let read = |value, number: &mut [u8; 4]| {
            get_value(SESSION_MANAGER, value, RRF_RT_REG_DWORD, number)
        };
        assert_eq!(read("ProtectionMode", &mut number).unwrap(), Some(4));
        assert_eq!(u32::from_le_bytes(number), 1);
        assert_eq!(read("no such value", &mut number).unwrap(), None);
        assert!(read("BootExecute", &mut number).is_err(), "another type");
        assert_eq!(read_key(r"SOFTWARE\Synk no such key").unwrap(), None);
        assert_eq!(
            read_key(SESSION_MANAGER).unwrap(),
            None,
            "a key without the revision is not an installed helper"
        );
    }

    #[test]
    fn a_list_ends_at_its_first_empty_string() {
        let bytes =
            |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let empty: [&str; 0] = [];
        assert_eq!(split_strings(&bytes("S-1\0S-2\0\0")), ["S-1", "S-2"]);
        assert_eq!(split_strings(&bytes("S-1\0\0S-2\0\0")), ["S-1"]);
        assert_eq!(split_strings(&bytes("S-1")), ["S-1"], "not terminated");
        assert_eq!(split_strings(&bytes("\0")), empty);
        assert_eq!(split_strings(&[]), empty);
    }

    #[test]
    fn the_installed_exe_is_a_full_path_in_the_helpers_own_folder() {
        let path = installed_exe().unwrap();
        assert!(path.is_absolute());
        assert!(path.ends_with(r"Synk Helper\synk-helper.exe"), "{path:?}");
    }
}
