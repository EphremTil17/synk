//! Windows login auto-start via Task Scheduler (runs in interactive User Session 1+, NOT Session 0).

use std::os::windows::process::CommandExt;
use std::process::Command;

use synk_core::error::{SynkError, SynkResult};
use tracing::info;

const TASK_NAME: &str = "SynkBackgroundAgent";
/// Win32 process creation flag preventing console window flashes when called from a GUI subsystem exe.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Check whether the Synk Task Scheduler login entry currently exists.
pub fn is_enabled() -> bool {
    Command::new("schtasks.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/QUERY", "/TN", TASK_NAME])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Register Synk to start silently in the system tray at user login.
///
/// Setting `highest_privileges = true` lets remote mouse/keyboard work over elevated
/// Administrator windows (requires an elevated prompt once when enabling).
pub fn enable(highest_privileges: bool) -> SynkResult<()> {
    let exe_path = std::env::current_exe()?;
    let command_str = format!("\"{}\" --minimized", exe_path.display());
    let run_level = if highest_privileges {
        "HIGHEST"
    } else {
        "LIMITED"
    };

    let output = Command::new("schtasks.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "/CREATE",
            "/F",
            "/SC",
            "ONLOGON",
            "/RL",
            run_level,
            "/TN",
            TASK_NAME,
            "/TR",
            &command_str,
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SynkError::Config(format!(
            "failed to register Windows login task: {}",
            stderr.trim()
        )));
    }

    info!(highest_privileges, "registered Synk Task Scheduler login entry");
    Ok(())
}

/// Remove the Synk Task Scheduler login entry.
pub fn disable() -> SynkResult<()> {
    let output = Command::new("schtasks.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/DELETE", "/F", "/TN", TASK_NAME])
        .output()?;

    if !output.status.success() && is_enabled() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SynkError::Config(format!(
            "failed to remove Windows login task: {}",
            stderr.trim()
        )));
    }

    info!("removed Synk Task Scheduler login entry");
    Ok(())
}
