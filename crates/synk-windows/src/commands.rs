//! Thin Tauri IPC command layer exposing daemon actions to the minimal UI.

use std::process::Command;
use std::sync::Arc;

use tauri::State;

use crate::autostart;
use crate::daemon::{DaemonSnapshot, DaemonState, SettingsPatch};

#[tauri::command]
pub fn get_snapshot(state: State<'_, Arc<DaemonState>>) -> DaemonSnapshot {
    state.snapshot()
}

#[tauri::command]
pub fn update_settings(
    state: State<'_, Arc<DaemonState>>,
    patch: SettingsPatch,
) -> Result<DaemonSnapshot, String> {
    state
        .apply_settings_patch(patch)
        .map_err(|err| err.to_string())?;
    Ok(state.snapshot())
}

#[tauri::command]
pub fn set_pairing_mode(
    state: State<'_, Arc<DaemonState>>,
    enabled: bool,
) -> DaemonSnapshot {
    *state.pairing_mode.write().unwrap() = enabled;
    state.snapshot()
}

#[tauri::command]
pub async fn respond_pairing(
    state: State<'_, Arc<DaemonState>>,
    approve: bool,
) -> Result<DaemonSnapshot, String> {
    let pending = {
        let mut slot = state.pending_pairing.lock().await;
        slot.take()
    };

    if let Some(slot) = pending {
        let _ = slot.responder.send(approve);
    }

    Ok(state.snapshot())
}

#[tauri::command]
pub fn remove_peer(
    state: State<'_, Arc<DaemonState>>,
    device_id: String,
) -> Result<DaemonSnapshot, String> {
    state
        .trust_store
        .write()
        .unwrap()
        .remove_by_id(&device_id)
        .map_err(|err| err.to_string())?;
    Ok(state.snapshot())
}

#[tauri::command]
pub fn set_autostart(
    state: State<'_, Arc<DaemonState>>,
    enabled: bool,
    highest_privileges: bool,
) -> Result<DaemonSnapshot, String> {
    if enabled {
        autostart::enable(highest_privileges).map_err(|err| err.to_string())?;
    } else {
        autostart::disable().map_err(|err| err.to_string())?;
    }
    state
        .autostart_enabled
        .store(enabled, std::sync::atomic::Ordering::Relaxed);
    Ok(state.snapshot())
}

#[tauri::command]
pub fn open_downloads_folder(state: State<'_, Arc<DaemonState>>) -> Result<(), String> {
    std::fs::create_dir_all(&state.downloads_dir).map_err(|err| err.to_string())?;
    Command::new("explorer.exe")
        .arg(&state.downloads_dir)
        .spawn()
        .map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn export_bug_report(state: State<'_, Arc<DaemonState>>) -> Result<String, String> {
    let snap = state.snapshot();
    let status = format!(
        "pairing_mode={}, trusted_peers={}, connected={}, log_level={}",
        snap.pairing_mode,
        snap.trusted_peers.len(),
        snap.connected_peer
            .as_ref()
            .map(|p| p.device_name.as_str())
            .unwrap_or("none"),
        snap.config.logging.level
    );

    let log_file = synk_core::logging::current_log_file();
    let report_path = state.data_dir.join("logs").join("synk-bug-report.txt");
    let written = synk_core::logging::report::write_bug_report(
        "Windows",
        &snap.host_name,
        &status,
        log_file.as_deref(),
        &report_path,
    )
    .map_err(|err| err.to_string())?;

    let _ = Command::new("explorer.exe")
        .arg(format!("/select,{}", written.display()))
        .spawn();

    Ok(written.display().to_string())
}
