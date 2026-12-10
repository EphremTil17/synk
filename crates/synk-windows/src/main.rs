//! `synk-windows`: pure-Rust Windows user-session daemon + minimal destroy-on-close Tauri v2 UI.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod clipboard;
mod commands;
mod daemon;
mod files;
mod notify;
mod single_instance;
mod tray;

use std::fmt::Write;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use synk_core::config::LogConfig;
use synk_core::logging::{init_logging_with_file, set_runtime_level};
use tauri::RunEvent;
use tracing::{error, info};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

use daemon::server::spawn_daemon_loops;
use daemon::{DaemonState, Dirs};
use single_instance::SingleInstanceGuard;

/// What the error box says when Synk cannot start.
fn startup_failure_text(problem: &str, log_dir: Option<&Path>) -> String {
    let mut text = format!("Synk could not start.\n\n{problem}");
    if let Some(dir) = log_dir {
        let _ = write!(text, "\n\nThe log folder may say more:\n{}", dir.display());
    }
    text
}

/// Tell the user why Synk cannot start (there is no console in a release build) and exit with a
/// failure code.
fn startup_failed(problem: &str, log_dir: Option<&Path>) -> ! {
    let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let text = wide(&startup_failure_text(problem, log_dir));
    let title = wide("Synk");
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call; a null owner is allowed.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
    std::process::exit(1)
}

fn main() {
    let start_minimized = std::env::args().any(|arg| arg == "--minimized");

    // Enforce single running daemon BEFORE binding ports or creating tray/UI. A second launch asks the
    // first one to show its window and exits quietly.
    let Some(instance_guard) = SingleInstanceGuard::acquire_or_notify(start_minimized) else {
        return;
    };

    let dirs = Dirs::resolve().unwrap_or_else(|err| startup_failed(&err.to_string(), None));
    let log_dir = dirs.log_dir();

    // The old data folder moves before anything is created in the new one; the move is logged as
    // soon as the logger runs, which is before the state loads, so a config reset and a trust
    // store set aside are logged too. The logger starts at the default level.
    let legacy_move = dirs.migrate_legacy();
    init_logging_with_file(&LogConfig::default(), Some(dirs.log_file()));
    legacy_move.log();
    let state = DaemonState::with_dirs(dirs.data, dirs.downloads).unwrap_or_else(|err| {
        error!(error = %err, "could not load the Synk data");
        startup_failed(
            &format!("Its data could not be loaded: {err}"),
            Some(&log_dir),
        )
    });
    if std::env::var_os("RUST_LOG").is_none() {
        set_runtime_level(&state.config_snapshot().logging.level);
    }

    autostart::migrate_legacy_task();
    state
        .autostart_enabled
        .store(autostart::is_enabled(), Ordering::Relaxed);

    info!(
        start_minimized,
        data_dir = %state.data_dir.display(),
        "starting Synk Windows daemon"
    );

    let daemon_state = Arc::clone(&state);
    let tray_state = Arc::clone(&state);
    let exit_state = Arc::clone(&state);
    let wake_event = instance_guard.wake_event();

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

            let handle = app.handle().clone();
            single_instance::spawn_wake_listener(wake_event, move || {
                tray::show_main_window(&handle);
            });

            // The main window is declared with `"create": false`: a `--minimized` login start never
            // boots WebView2, and everyone else gets it from the same code path as the tray.
            if !start_minimized {
                tray::show_main_window(app.handle());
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
        .unwrap_or_else(|err| {
            error!(error = %err, "could not build the Synk application");
            startup_failed(
                &format!("The window system failed to start: {err}"),
                Some(&log_dir),
            )
        });

    // Closing the UI window destroys WebView2 completely while keeping the pure-Rust tray daemon alive.
    app.run(move |_app_handle, event| match event {
        RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
        RunEvent::Exit => {
            exit_state.clipboard.clear_pending_sensitive();
            exit_state.shutdown();
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_startup_error_names_the_problem_and_the_log_folder() {
        let text =
            startup_failure_text("Its data could not be loaded.", Some(Path::new("C:\\logs")));
        assert!(text.contains("Its data could not be loaded."));
        assert!(text.contains("C:\\logs"));
        assert!(!startup_failure_text("No folder.", None).contains("log folder"));
    }
}
