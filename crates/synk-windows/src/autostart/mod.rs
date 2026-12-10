//! Windows login auto-start through the per-user `Run` registry key.
//!
//! The entry launches at normal priority with the user's own privileges (no elevation) and is what
//! Task Manager's Startup tab shows and toggles.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::ptr::null_mut;

use synk_core::error::{SynkError, SynkResult};
use tracing::{info, warn};
use windows_sys::w;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
    RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
};

const RUN_KEY: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const APPROVED_KEY: *const u16 =
    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
const VALUE_NAME: *const u16 = w!("Synk");
const LEGACY_TASK_NAME: &str = "SynkBackgroundAgent";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn registry_error(action: &str, status: u32) -> SynkError {
    SynkError::Config(format!(
        "failed to {action} the Windows login entry (registry error {status})"
    ))
}

/// The command stored in the `Run` value: the quoted current exe plus `--minimized`.
fn run_command() -> SynkResult<String> {
    let exe = std::env::current_exe()?;
    Ok(format!("\"{}\" --minimized", exe.display()))
}

/// The `Synk` string value under HKCU `Run`, if present.
#[expect(
    clippy::cast_possible_truncation,
    reason = "registry values here are a few hundred bytes, far below the 4 GiB a u32 holds"
)]
fn read_run_value() -> Option<String> {
    let mut bytes = 0u32;
    // SAFETY: `RUN_KEY` and `VALUE_NAME` are NUL-terminated wide strings, and a null data pointer only asks for the size, which `bytes` receives.
    let probe = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &raw mut bytes,
        )
    };
    if probe != ERROR_SUCCESS || bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let mut capacity = (buf.len() * 2) as u32;
    // SAFETY: `buf` is a live allocation of `capacity` bytes, and `capacity` points to a live `u32` that holds that size.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &raw mut capacity,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// `true` when the user disabled the entry in Task Manager's Startup tab (first byte of the
/// `StartupApproved` value is odd).
#[expect(
    clippy::cast_possible_truncation,
    reason = "registry values here are a few hundred bytes, far below the 4 GiB a u32 holds"
)]
fn disabled_by_user() -> bool {
    let mut data = [0u8; 64];
    let mut size = data.len() as u32;
    // SAFETY: `data` is a live 64-byte buffer and `size` holds that length.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED_KEY,
            VALUE_NAME,
            RRF_RT_REG_BINARY,
            null_mut(),
            data.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    status == ERROR_SUCCESS && size > 0 && data[0] & 1 == 1
}

fn delete_value(subkey: *const u16) -> u32 {
    // SAFETY: `subkey` is a NUL-terminated wide-string constant (every caller passes `RUN_KEY` or `APPROVED_KEY`).
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, subkey, VALUE_NAME) }
}

/// Whether Synk is registered to start at login with the CURRENT exe and not switched off by the user.
pub(crate) fn is_enabled() -> bool {
    let Ok(expected) = run_command() else {
        return false;
    };
    read_run_value().is_some_and(|stored| stored == expected) && !disabled_by_user()
}

/// Register Synk to start silently in the system tray at user login.
#[expect(
    clippy::cast_possible_truncation,
    reason = "registry values here are a few hundred bytes, far below the 4 GiB a u32 holds"
)]
pub(crate) fn enable() -> SynkResult<()> {
    let command = wide(&run_command()?);
    // SAFETY: `command` is a NUL-terminated wide string and the byte length passed is its whole length.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            REG_SZ,
            command.as_ptr().cast(),
            (command.len() * 2) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(registry_error("write", status));
    }

    // Drop a stale "disabled in Task Manager" marker so the entry we just wrote actually runs.
    let status = delete_value(APPROVED_KEY);
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(registry_error("re-enable", status));
    }
    info!("registered Synk login entry");
    Ok(())
}

/// Remove the Synk login entry. Succeeds when it was not registered.
pub(crate) fn disable() -> SynkResult<()> {
    let status = delete_value(RUN_KEY);
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(registry_error("remove", status));
    }
    info!("removed Synk login entry");
    Ok(())
}

/// One-time upgrade step: Synk 0.1 autostarted through a scheduled task. If that task is still
/// registered, delete it and carry the user's choice over to the `Run` entry.
pub(crate) fn migrate_legacy_task() {
    if !task_exists(LEGACY_TASK_NAME) {
        return;
    }
    if !delete_task(LEGACY_TASK_NAME) {
        warn!("could not delete the legacy Synk scheduled task (probably created elevated); leaving autostart as it is");
        return;
    }
    match enable() {
        Ok(()) => info!("migrated Synk autostart from the scheduled task to the Run key"),
        Err(err) => {
            warn!(error = %err, "legacy task deleted but the Run entry could not be written");
        }
    }
}

/// Whether a root-level scheduled task exists. Task Scheduler keeps one file per task under
/// `%SystemRoot%\System32\Tasks`, which can be checked without elevation (the registry task cache
/// cannot be read without it), so this needs no `schtasks.exe` launch.
fn task_exists(name: &str) -> bool {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    Path::new(&root)
        .join("System32")
        .join("Tasks")
        .join(name)
        .exists()
}

fn delete_task(name: &str) -> bool {
    Command::new("schtasks.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/Delete", "/F", "/TN", name])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run value and `StartupApproved` bytes as they were before the test, so they can be put back.
    struct Saved {
        run: Option<String>,
        approved: Option<Vec<u8>>,
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "registry values here are a few hundred bytes, far below the 4 GiB a u32 holds"
    )]
    fn read_approved_raw() -> Option<Vec<u8>> {
        let mut data = [0u8; 64];
        let mut size = data.len() as u32;
        // SAFETY: `data` is a live 64-byte buffer and `size` holds that length.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                APPROVED_KEY,
                VALUE_NAME,
                RRF_RT_REG_BINARY,
                null_mut(),
                data.as_mut_ptr().cast(),
                &raw mut size,
            )
        };
        (status == ERROR_SUCCESS).then(|| data[..size as usize].to_vec())
    }

    impl Saved {
        fn capture() -> Self {
            Self {
                run: read_run_value(),
                approved: read_approved_raw(),
            }
        }
    }

    impl Drop for Saved {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "registry values here are a few hundred bytes, far below the 4 GiB a u32 holds"
        )]
        fn drop(&mut self) {
            use windows_sys::Win32::System::Registry::REG_BINARY;
            match &self.run {
                Some(value) => {
                    let data = wide(value);
                    // SAFETY: `data` is a NUL-terminated wide string and the byte length passed is its whole length.
                    unsafe {
                        RegSetKeyValueW(
                            HKEY_CURRENT_USER,
                            RUN_KEY,
                            VALUE_NAME,
                            REG_SZ,
                            data.as_ptr().cast(),
                            (data.len() * 2) as u32,
                        )
                    };
                }
                None => {
                    delete_value(RUN_KEY);
                }
            }
            match &self.approved {
                Some(bytes) => {
                    // SAFETY: `bytes` is a live slice and the length passed is its own.
                    unsafe {
                        RegSetKeyValueW(
                            HKEY_CURRENT_USER,
                            APPROVED_KEY,
                            VALUE_NAME,
                            REG_BINARY,
                            bytes.as_ptr().cast(),
                            bytes.len() as u32,
                        )
                    };
                }
                None => {
                    delete_value(APPROVED_KEY);
                }
            }
        }
    }

    #[test]
    #[ignore = "writes the real HKCU Run key"]
    fn enable_disable_round_trip_stores_the_quoted_exe_with_minimized() {
        let _restore = Saved::capture();

        enable().expect("enable");
        assert!(is_enabled());
        let exe = std::env::current_exe().expect("exe path");
        assert_eq!(
            read_run_value(),
            Some(format!("\"{}\" --minimized", exe.display()))
        );

        disable().expect("disable");
        assert!(!is_enabled());
        assert_eq!(read_run_value(), None);
        disable().expect("disabling twice is fine");
    }

    #[test]
    #[ignore = "writes the real HKCU Run key"]
    fn a_value_disabled_in_task_manager_reads_as_off_until_re_enabled() {
        use windows_sys::Win32::System::Registry::REG_BINARY;
        let _restore = Saved::capture();

        enable().expect("enable");
        let disabled = [3u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        // SAFETY: `disabled` is a live 12-byte array and 12 is its length.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                APPROVED_KEY,
                VALUE_NAME,
                REG_BINARY,
                disabled.as_ptr().cast(),
                12,
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        assert!(!is_enabled());

        enable().expect("re-enable");
        assert!(is_enabled());
    }

    #[test]
    #[ignore = "creates and deletes a real scheduled task"]
    fn the_legacy_task_probe_sees_a_task_without_elevation() {
        let name = format!("SynkAutostartProbeTest{}", std::process::id());
        let created = Command::new("schtasks.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "/Create", "/SC", "ONCE", "/ST", "00:00", "/TN", &name, "/TR", "cmd", "/F",
            ])
            .output()
            .expect("run schtasks");
        assert!(created.status.success(), "task creation failed");

        let seen = task_exists(&name);
        let deleted = delete_task(&name);
        assert!(seen, "probe missed an existing task");
        assert!(deleted, "task deletion failed");
        assert!(!task_exists(&name), "probe still sees a deleted task");
    }

    #[test]
    #[ignore = "reads the real HKCU Run key"]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "registry values here are a few hundred bytes, far below the 4 GiB a u32 holds"
    )]
    fn a_run_value_for_another_exe_is_not_enabled() {
        let _restore = Saved::capture();
        let other = wide("\"C:\\somewhere\\else\\synk-windows.exe\" --minimized");
        // SAFETY: `other` is a NUL-terminated wide string and the byte length passed is its whole length.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE_NAME,
                REG_SZ,
                other.as_ptr().cast(),
                (other.len() * 2) as u32,
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        assert!(!is_enabled());
    }
}
