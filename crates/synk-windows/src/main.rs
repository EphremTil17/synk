//! `synk-windows`: pure-Rust Windows user-session daemon + minimal destroy-on-close Tauri v2 UI.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod clipboard;
mod commands;
mod daemon;
mod files;
mod input;
mod single_instance;
mod tray;

use std::sync::Arc;

use synk_core::logging::init_logging_with_file;
use tauri::{Manager, RunEvent};
use tracing::info;

use daemon::server::spawn_daemon_loops;
use daemon::DaemonState;
use single_instance::SingleInstanceGuard;

fn main() {
    // Enforce single running daemon BEFORE binding ports or creating tray/UI.
    let Some(_instance_guard) = SingleInstanceGuard::acquire_or_notify() else {
        return;
    };

    let state = DaemonState::initialize().expect("failed to initialize Synk daemon state");

    {
        let cfg = state.config.read().unwrap();
        let log_path = state.data_dir.join("logs").join("synk.log");
        init_logging_with_file(&cfg.logging, Some(log_path));
    }

    let start_minimized = std::env::args().any(|arg| arg == "--minimized");
    info!(
        start_minimized,
        data_dir = %state.data_dir.display(),
        "starting Synk Windows daemon"
    );

    let daemon_state = Arc::clone(&state);
    let tray_state = Arc::clone(&state);

    let app = tauri::Builder::default()
        .manage(state)
        .setup(move |app| {
            daemon_state.attach_app_handle(app.handle().clone());

            // Spawn pure-Rust LAN discovery, mTLS control, UDP input, and clipboard loops.
            let runtime_state = Arc::clone(&daemon_state);
            tauri::async_runtime::spawn(async move {
                spawn_daemon_loops(runtime_state);
            });

            tray::init_tray(app.handle(), Arc::clone(&tray_state))?;

            // If launched at login with `--minimized`, destroy WebView2 immediately so RAM stays ~10 MB.
            if start_minimized {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.close();
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_snapshot,
            commands::update_settings,
            commands::set_pairing_mode,
            commands::respond_pairing,
            commands::remove_peer,
            commands::set_autostart,
            commands::open_downloads_folder,
            commands::export_bug_report,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build Synk Tauri application");

    // Closing the UI window destroys WebView2 completely while keeping the pure-Rust tray daemon alive.
    app.run(|_app_handle, event| {
        if let RunEvent::ExitRequested { api, code, .. } = event {
            if code.is_none() {
                api.prevent_exit();
            }
        }
    });
}
