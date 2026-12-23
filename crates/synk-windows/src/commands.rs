//! Thin Tauri IPC command layer exposing daemon actions to the minimal UI.

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tauri::{AppHandle, Manager, State};

use crate::autostart;
use crate::daemon::hub::Deleted;
use crate::daemon::{DaemonSnapshot, DaemonState, SettingsPatch};
use crate::firewall;
use crate::shell;
use crate::tray;

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn get_snapshot(state: State<'_, Arc<DaemonState>>) -> DaemonSnapshot {
    // The window asks when it opens: the network facts it gets now are refreshed right after.
    state.refresh_network();
    state.reread_helper();
    state.snapshot()
}

#[tauri::command]
pub(crate) async fn update_settings(
    state: State<'_, Arc<DaemonState>>,
    patch: SettingsPatch,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        state
            .apply_settings_patch(&patch)
            .map_err(|err| err.to_string())?;
        tray::sync_menu(&state);
        Ok(state.snapshot())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
pub(crate) async fn set_pairing_mode(
    state: State<'_, Arc<DaemonState>>,
    enabled: bool,
) -> Result<DaemonSnapshot, String> {
    state.set_pairing_mode(enabled);
    Ok(state.snapshot())
}

/// Answer the pairing request `request_id`. A request that is no longer pending (answered, expired
/// or replaced) is ignored.
#[tauri::command]
pub(crate) async fn respond_pairing(
    state: State<'_, Arc<DaemonState>>,
    request_id: u64,
    approve: bool,
) -> Result<DaemonSnapshot, String> {
    state.pairing.respond(request_id, approve);
    Ok(state.snapshot())
}

#[tauri::command]
pub(crate) async fn remove_peer(
    state: State<'_, Arc<DaemonState>>,
    device_id: String,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        state
            .remove_peer(&device_id)
            .map_err(|err| err.to_string())?;
        Ok(state.snapshot())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
pub(crate) async fn set_autostart(
    state: State<'_, Arc<DaemonState>>,
    enabled: bool,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        if enabled {
            autostart::enable()
        } else {
            autostart::disable()
        }
        .map_err(|err| err.to_string())?;
        state.autostart_enabled.store(
            autostart::is_enabled(),
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(state.snapshot())
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Open the folder received files go to now.
#[tauri::command]
pub(crate) async fn open_downloads_folder(
    state: State<'_, Arc<DaemonState>>,
) -> Result<(), String> {
    let dir = state.current_save_root();
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        open_path(&dir, false).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Open `path` the way Explorer would, or with `reveal` show it selected in its folder.
pub(crate) fn open_path(path: &Path, reveal: bool) -> std::io::Result<()> {
    Command::new("explorer.exe")
        .raw_arg(explorer_argument(path, reveal))
        .spawn()
        .map(drop)
}

/// Always quoted: Explorer ends an unquoted path at a comma.
fn explorer_argument(path: &Path, reveal: bool) -> OsString {
    let mut argument = OsString::from(if reveal { "/select,\"" } else { "\"" });
    argument.push(path);
    argument.push("\"");
    argument
}

/// The main window's handle, for a dialog that must sit on top of it (0 when it is closed).
fn owner_window(app: &AppHandle) -> isize {
    app.get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
        .map_or(0, |hwnd| hwnd.0 as isize)
}

/// Send files and folders (a drop on the window) to the live phone, or queue them for the next.
#[tauri::command]
pub(crate) async fn send_paths(
    state: State<'_, Arc<DaemonState>>,
    paths: Vec<PathBuf>,
) -> Result<usize, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        state
            .send_paths(&paths, true)
            .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Let the user pick files (several) or one folder, and send what they chose. 0 when dismissed.
#[tauri::command]
pub(crate) async fn pick_and_send(
    app: AppHandle,
    state: State<'_, Arc<DaemonState>>,
    folder: bool,
) -> Result<usize, String> {
    let state = Arc::clone(state.inner());
    let owner = owner_window(&app);
    tauri::async_runtime::spawn_blocking(move || {
        let paths = shell::pick(owner, folder, None).map_err(|err| err.to_string())?;
        state
            .send_paths(&paths, false)
            .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

/// `pause`, `resume`, `cancel`, `retry`, `remove`, `open`, `reveal` or `copy` one transfer row.
#[tauri::command]
pub(crate) async fn transfer_action(
    state: State<'_, Arc<DaemonState>>,
    id: String,
    action: String,
) -> Result<(), String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || state.transfer_action(&id, &action))
        .await
        .map_err(|err| err.to_string())?
}

/// The user is looking at Activity > Transfers.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn mark_transfers_viewed(state: State<'_, Arc<DaemonState>>) {
    state.mark_transfers_viewed();
}

/// Whether a notification asked for Activity > Transfers since the window last looked.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn take_transfers_asked(state: State<'_, Arc<DaemonState>>) -> bool {
    state.take_transfers_asked()
}

/// Take finished rows off the list; with `recycle`, what done rows received goes to the Recycle
/// Bin first. Sent, failed and cancelled rows only leave the list.
#[tauri::command]
pub(crate) async fn delete_transfers(
    state: State<'_, Arc<DaemonState>>,
    ids: Vec<String>,
    recycle: bool,
) -> Result<Deleted, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        state.delete_transfers(&ids, recycle, &shell::ShellRecycleBin)
    })
    .await
    .map_err(|err| err.to_string())
}

/// Remove the finished rows (done, failed, cancelled).
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn clear_transfers(state: State<'_, Arc<DaemonState>>) {
    state.clear_transfers();
}

/// Empty "Other activity"; transfers and everything else stay.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn clear_activity(state: State<'_, Arc<DaemonState>>) -> DaemonSnapshot {
    state.clear_activity();
    state.snapshot()
}

/// Clear the notice about the last run's crash.
#[tauri::command]
pub(crate) async fn dismiss_crash_notice(
    state: State<'_, Arc<DaemonState>>,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        state
            .dismiss_crash_notice()
            .map_err(|err| err.to_string())?;
        Ok(state.snapshot())
    })
    .await
    .map_err(|err| err.to_string())?
}

/// The user answered the Notepad notice with Dismiss.
#[tauri::command]
pub(crate) async fn dismiss_notepad_notice(
    state: State<'_, Arc<DaemonState>>,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        state
            .dismiss_notepad_notice()
            .map_err(|err| err.to_string())?;
        Ok(state.snapshot())
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Ensure an enabled inbound firewall rule for Synk on the current Private or Domain network
/// through one administrator prompt, leaving Public rules untouched, then read the network facts
/// again.
#[tauri::command]
pub(crate) async fn fix_firewall_rule(
    app: AppHandle,
    state: State<'_, Arc<DaemonState>>,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    let owner = owner_window(&app);
    tauri::async_runtime::spawn_blocking(move || {
        let exe = std::env::current_exe().map_err(|err| err.to_string())?;
        state.fix_firewall(&exe, |program, arguments| {
            firewall::run_elevated(owner, program, arguments)
        })
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Turn the admin helper on (also: update or repair it) or off, through one administrator prompt.
#[tauri::command]
pub(crate) async fn set_admin_helper(
    app: AppHandle,
    state: State<'_, Arc<DaemonState>>,
    enabled: bool,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    let owner = owner_window(&app);
    tauri::async_runtime::spawn_blocking(move || {
        state.set_admin_helper(enabled, |program, arguments| {
            firewall::run_elevated(owner, program, arguments)
        })
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Open Windows' network settings, where a network can be made Private.
#[tauri::command]
pub(crate) fn open_network_settings() -> Result<(), String> {
    open_uri("ms-settings:network").map_err(|err| err.to_string())
}

/// Open one of Synk's web pages in the default browser; the window names the page, never a URL.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri passes the argument by value"
)]
pub(crate) fn open_link(state: State<'_, Arc<DaemonState>>, which: String) -> Result<(), String> {
    let version = state.update_version();
    open_uri(&link(&which, version.as_deref())?).map_err(|err| err.to_string())
}

/// Download, verify, and install the offered update, then exit cleanly for hand-over.
#[tauri::command]
pub(crate) async fn update_install(
    app: AppHandle,
    state: State<'_, Arc<DaemonState>>,
) -> Result<DaemonSnapshot, String> {
    state.start_update_install(app)?;
    Ok(state.snapshot())
}

/// Hide the currently offered update version until a newer release exists.
#[tauri::command]
pub(crate) async fn update_dismiss(
    state: State<'_, Arc<DaemonState>>,
    version: String,
) -> Result<DaemonSnapshot, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        state.dismiss_update(&version)?;
        Ok(state.snapshot())
    })
    .await
    .map_err(|err| err.to_string())?
}

const REPO: &str = "https://github.com/EphremTil17/synk";

/// The page `which` names: `report`, `helper_source` or `release_notes` (the release of
/// `update_version`, else the latest). Anything else is refused.
pub(crate) fn link(which: &str, update_version: Option<&str>) -> Result<String, String> {
    match which {
        "report" => Ok(format!("{REPO}/issues/new/choose")),
        "helper_source" => Ok(format!("{REPO}/tree/main/crates/synk-helper")),
        "release_notes" => Ok(update_version.map_or_else(
            || format!("{REPO}/releases/latest"),
            |version| format!("{REPO}/releases/tag/v{version}"),
        )),
        _ => Err(format!("Synk has no page called {which:?}.")),
    }
}

/// Hand `uri` (a web page or a settings page) to Windows, which opens it in its default program.
fn open_uri(uri: &str) -> std::io::Result<()> {
    Command::new("explorer.exe").arg(uri).spawn().map(drop)
}

/// Let the user choose where received files go until Synk restarts; the picker opens at
/// Downloads. Returns the new folder, or `None` when dismissed. The folders the uninstaller deletes
/// with Synk's data are refused: received files are never deleted.
#[tauri::command]
pub(crate) async fn pick_save_dir(
    app: AppHandle,
    state: State<'_, Arc<DaemonState>>,
) -> Result<Option<String>, String> {
    let state = Arc::clone(state.inner());
    let owner = owner_window(&app);
    tauri::async_runtime::spawn_blocking(move || {
        let start = state.default_save_root.parent().map(Path::to_path_buf);
        let picked = shell::pick(owner, true, start.as_deref()).map_err(|err| err.to_string())?;
        let Some(dir) = picked.into_iter().next() else {
            return Ok(None);
        };
        let webview = app
            .path()
            .app_local_data_dir()
            .map_err(|err| err.to_string())?;
        // The uninstaller can delete these: Synk's data, its window's, and where old versions kept theirs.
        let legacy = app
            .path()
            .data_dir()
            .map_err(|err| err.to_string())?
            .join("Synk");
        if [&state.data_dir, &webview, &legacy]
            .into_iter()
            .any(|own| is_within(&dir, own))
        {
            return Err("Synk keeps its own data there. Choose another folder.".into());
        }
        let shown = dir.to_string_lossy().into_owned();
        state.set_save_root(dir);
        Ok(Some(shown))
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Whether `dir` is `folder` or lies inside it, without regard to case.
fn is_within(dir: &Path, folder: &Path) -> bool {
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    lower(dir).starts_with(lower(folder))
}

/// Receive into the default `Downloads\Synk` again; returns it.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn reset_save_dir(state: State<'_, Arc<DaemonState>>) -> String {
    state.set_save_root(state.default_save_root.clone());
    state.default_save_root.to_string_lossy().into_owned()
}

/// Write the PC diagnostic bug report to `report_path` from `state` and `log_file`.
pub(crate) fn write_daemon_bug_report(
    state: &DaemonState,
    log_file: Option<&Path>,
    report_path: &Path,
) -> Result<PathBuf, String> {
    let snap = state.snapshot();
    let status = format!(
        "build={}, pairing_mode={}, trusted_peers={}, connected={}, log_level={}",
        if snap.app.build_commit.is_empty() {
            "unknown"
        } else {
            snap.app.build_commit
        },
        snap.pairing_mode,
        snap.trusted_peers.len(),
        snap.connected_peer
            .as_ref()
            .map_or("none", |p| p.device_name.as_str()),
        snap.config.logging.level
    );

    synk_core::logging::report::write_bug_report_with_crash(
        "Windows",
        &snap.config.device.name,
        &status,
        log_file,
        Some(state.crash_marker()),
        report_path,
    )
    .map_err(|err| err.to_string())
}

#[tauri::command]
pub(crate) async fn export_bug_report(
    state: State<'_, Arc<DaemonState>>,
) -> Result<String, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let log_file = synk_core::logging::current_log_file();
        let report_path = state.data_dir.join("logs").join("synk-bug-report.txt");
        let written = write_daemon_bug_report(&state, log_file.as_deref(), &report_path)?;

        let _ = open_path(&written, true);

        Ok(written.display().to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_gets_the_path_in_quotes() {
        let path = Path::new(r"C:\in\a,b.jpg");
        assert_eq!(explorer_argument(path, true), r#"/select,"C:\in\a,b.jpg""#);
        assert_eq!(explorer_argument(path, false), r#""C:\in\a,b.jpg""#);
    }

    #[test]
    fn a_folder_is_within_itself_and_its_parents_but_not_its_namesakes() {
        let data = Path::new(r"C:\Users\me\AppData\Local\Synk");
        for own in [
            r"C:\Users\me\AppData\Local\Synk",
            r"c:\users\ME\appdata\local\SYNK\",
            r"C:\Users\me\AppData\Local\synk\logs\old",
        ] {
            assert!(is_within(Path::new(own), data), "{own}");
        }
        for other in [
            r"C:\Users\me\AppData\Local\Synk files",
            r"C:\Users\me\AppData\Local",
            r"C:\Users\me\Downloads\Synk",
            r"D:\Users\me\AppData\Local\Synk",
        ] {
            assert!(!is_within(Path::new(other), data), "{other}");
        }
    }

    #[test]
    fn only_the_listed_pages_open() {
        assert_eq!(
            link("report", None).unwrap(),
            "https://github.com/EphremTil17/synk/issues/new/choose"
        );
        assert_eq!(
            link("helper_source", None).unwrap(),
            "https://github.com/EphremTil17/synk/tree/main/crates/synk-helper"
        );
        assert_eq!(
            link("release_notes", None).unwrap(),
            "https://github.com/EphremTil17/synk/releases/latest"
        );
        assert_eq!(
            link("release_notes", Some("0.5.1")).unwrap(),
            "https://github.com/EphremTil17/synk/releases/tag/v0.5.1"
        );
        for other in [
            "",
            "Report",
            "https://example.com",
            "report ",
            "file:///C:/",
        ] {
            assert!(link(other, None).is_err(), "{other:?}");
        }
    }

    /// AC-37 (TRUTH-4): a logged panic followed by 200+ KiB of other log lines still appears
    /// (message, location, and module+offset frames) in the exported bug report.
    #[test]
    fn bug_report_retains_panic_after_200_kib_of_log_lines() {
        let root = std::env::temp_dir().join(format!("synk-truth4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let downloads = root.join("downloads");
        let logs = data.join("logs");
        std::fs::create_dir_all(&logs).unwrap();

        let panic_block = "=== Synk crashed ===\n\
            Version: 0.5.0 (abc123456)\n\
            Timestamp (Unix): 1700000000\n\
            Thread: synk-worker\n\
            Panic: test panic boom\n\
            Location: crates/synk-windows/src/daemon/server.rs:123:4\n\
            Frames (module+offset; every frame but the first is a return address):\n\
              synk_windows.exe+0x1234\n\
              kernel32.dll+0x5678\n\
            Backtrace:\n  0: synk_windows::daemon::server::boom\n";
        let log_file = logs.join("synk.log");
        let marker = crate::crash::marker_for(&log_file);
        std::fs::write(&marker, panic_block).unwrap();

        let mut log_body = String::from(panic_block);
        let filler =
            "2026-12-13T10:00:00Z INFO synk_windows: received file report_chunk_0001.bin\n";
        while log_body.len() < panic_block.len() + 220 * 1024 {
            log_body.push_str(filler);
        }
        std::fs::write(&log_file, &log_body).unwrap();

        let state = DaemonState::with_dirs(data, downloads).unwrap();
        let report_path = logs.join("synk-bug-report.txt");
        write_daemon_bug_report(&state, Some(&log_file), &report_path).unwrap();
        let report = std::fs::read_to_string(&report_path).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            report.contains("Panic: test panic boom"),
            "report must include panic message"
        );
        assert!(
            report.contains("Location: crates/synk-windows/src/daemon/server.rs:123:4"),
            "report must include panic location"
        );
        assert!(
            report.contains("synk_windows.exe+0x1234"),
            "report must include panic frames"
        );
    }
}
