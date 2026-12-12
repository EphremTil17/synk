//! Thin Tauri IPC command layer exposing daemon actions to the minimal UI.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tauri::{AppHandle, Manager, State};

use crate::autostart;
use crate::daemon::hub::Deleted;
use crate::daemon::{DaemonSnapshot, DaemonState, SettingsPatch};
use crate::shell;
use crate::tray;

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn get_snapshot(state: State<'_, Arc<DaemonState>>) -> DaemonSnapshot {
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
    let mut explorer = Command::new("explorer.exe");
    if reveal {
        let mut arg = OsString::from("/select,");
        arg.push(path);
        explorer.arg(arg);
    } else {
        explorer.arg(path);
    }
    explorer.spawn().map(drop)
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

/// `pause`, `resume`, `cancel`, `retry`, `remove`, `open` or `reveal` one transfer row.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects `State` by value"
)]
pub(crate) fn transfer_action(
    state: State<'_, Arc<DaemonState>>,
    id: String,
    action: String,
) -> Result<(), String> {
    state.transfer_action(&id, &action)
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

/// Let the user choose where received files go until Synk restarts; the picker opens at
/// Downloads. Returns the new folder, or `None` when dismissed.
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
        Ok(picked.into_iter().next().map(|dir| {
            let shown = dir.to_string_lossy().into_owned();
            state.set_save_root(dir);
            shown
        }))
    })
    .await
    .map_err(|err| err.to_string())?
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

#[tauri::command]
pub(crate) async fn export_bug_report(
    state: State<'_, Arc<DaemonState>>,
) -> Result<String, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let snap = state.snapshot();
        let status = format!(
            "pairing_mode={}, trusted_peers={}, connected={}, log_level={}",
            snap.pairing_mode,
            snap.trusted_peers.len(),
            snap.connected_peer
                .as_ref()
                .map_or("none", |p| p.device_name.as_str()),
            snap.config.logging.level
        );

        let log_file = synk_core::logging::current_log_file();
        let report_path = state.data_dir.join("logs").join("synk-bug-report.txt");
        let written = synk_core::logging::report::write_bug_report(
            "Windows",
            &snap.config.device.name,
            &status,
            log_file.as_deref(),
            &report_path,
        )
        .map_err(|err| err.to_string())?;

        let _ = Command::new("explorer.exe")
            .arg(format!("/select,{}", written.display()))
            .spawn();

        Ok(written.display().to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}
