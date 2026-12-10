//! Thin Tauri IPC command layer exposing daemon actions to the minimal UI.

use std::process::Command;
use std::sync::Arc;

use tauri::State;

use crate::autostart;
use crate::daemon::{DaemonSnapshot, DaemonState, SettingsPatch};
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

#[tauri::command]
pub(crate) async fn open_downloads_folder(
    state: State<'_, Arc<DaemonState>>,
) -> Result<(), String> {
    let dir = state.downloads_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        Command::new("explorer.exe")
            .arg(&dir)
            .spawn()
            .map_err(|err| err.to_string())?;
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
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
