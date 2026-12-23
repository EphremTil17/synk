//! `synk-windows`: pure-Rust Windows user-session daemon + minimal destroy-on-close Tauri v2 UI.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod clipboard;
mod commands;
mod crash;
mod daemon;
mod files;
mod firewall;
mod helper;
mod notify;
mod shell;
mod single_instance;
mod tray;
mod update;

use std::ffi::OsString;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use synk_core::config::LogConfig;
use synk_core::logging::{init_logging_with_file, set_runtime_level};
use tauri::RunEvent;
use tracing::{error, info, warn};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

use daemon::server::spawn_daemon_loops;
use daemon::{DaemonState, Dirs};
use notify::NativeNotifier;
use single_instance::{long_path, QuitOutcome, Request, SingleInstanceGuard};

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

/// What Synk was started with: `--minimized` (the login start), `-Embedding` (Windows, to deliver a
/// click on a notification: a quiet start too), `--quit` (ask any running Synk to
/// exit cleanly and exit at once), `--update-failed[=<version>]` (restarted by a failed silent
/// installer so the update banner reports `failed`), `--send <paths...>` (Explorer's Send to,
/// which appends the selected paths). Relative paths are made absolute here, against this launch's
/// working directory, before they go to a Synk that may run elsewhere.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    minimized: bool,
    quit: bool,
    /// Optional output path for `--quit --write-paths=<file>` used by setup to list running copies.
    write_paths: Option<PathBuf>,
    /// `Some(version)` when started with `--update-failed=<version>`, or `Some("")` for bare
    /// `--update-failed`.
    update_failed: Option<String>,
    send: Option<Vec<PathBuf>>,
}

impl Args {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Self {
        let mut parsed = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--minimized" || arg == notify::EMBEDDING_ARG {
                parsed.minimized = true;
            } else if arg == "--quit" {
                parsed.quit = true;
            } else if let Some(path) = arg.to_str().and_then(|s| s.strip_prefix("--write-paths=")) {
                if !path.is_empty() {
                    parsed.write_paths = Some(PathBuf::from(path));
                }
            } else if arg == "--update-failed" {
                parsed.update_failed = Some(String::new());
            } else if let Some(ver) = arg
                .to_str()
                .and_then(|s| s.strip_prefix("--update-failed="))
            {
                parsed.update_failed = Some(ver.to_owned());
            } else if arg == shell::SEND_ARG {
                parsed.send = Some(
                    args.by_ref()
                        .map(|p| long_path(&std::path::absolute(&p).unwrap_or_else(|_| p.into())))
                        .collect(),
                );
            }
        }
        parsed
    }

    /// Whether the user just started Synk, with nothing particular to do.
    fn is_plain(&self) -> bool {
        self.request() == Some(Request::Show) && self.update_failed.is_none()
    }

    /// What a running Synk is asked to do: quit, send the paths, show the window, or (the silent
    /// login start) nothing.
    fn request(&self) -> Option<Request> {
        if self.quit {
            return Some(Request::Quit);
        }
        match &self.send {
            Some(paths) => Some(Request::Send(paths.clone())),
            None if self.minimized => None,
            None => Some(Request::Show),
        }
    }
}

/// Exit code for `synk-windows.exe --quit`: 0 when no Synk ran or the running instance
/// acknowledged the quit request; non-zero when a running instance did not answer in time.
const fn quit_exit_code(outcome: QuitOutcome) -> i32 {
    match outcome {
        QuitOutcome::NotRunning | QuitOutcome::Delivered => 0,
        QuitOutcome::NoAnswer => 1,
    }
}

fn main() {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = firewall::maybe_run_elevated(&raw_args) {
        std::process::exit(code);
    }
    let args = Args::parse(raw_args);
    if args.quit {
        if let Some(dest) = &args.write_paths {
            single_instance::write_running_synk_paths(dest);
        }
        let code = quit_exit_code(single_instance::request_quit());
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    // A Send to launch that becomes Synk itself starts in the tray; notifications tell the rest.
    let start_minimized = args.minimized || args.send.is_some();

    if args.is_plain() {
        single_instance::explain_administrator_launch();
    }

    // Enforce single running daemon BEFORE binding ports or creating tray/UI. A later launch hands
    // its request to the running one and exits quietly.
    let Some(instance_guard) = SingleInstanceGuard::acquire_or_forward(args.request().as_ref())
    else {
        return;
    };

    let dirs = Dirs::resolve().unwrap_or_else(|err| startup_failed(&err.to_string(), None));
    let log_dir = dirs.log_dir();

    // The old data folder moves before anything is created in the new one; the move is logged as
    // soon as the logger runs, which is before the state loads, so a config reset and a trust
    // store set aside are logged too. The logger starts at the default level.
    let legacy_move = dirs.migrate_legacy();
    init_logging_with_file(&LogConfig::default(), Some(dirs.log_file()));
    crash::install(dirs.log_file());
    legacy_move.log();
    let send_to = dirs.send_to.clone();
    let state = DaemonState::with_dirs_and_failed_update(
        dirs.data,
        dirs.save_root,
        args.update_failed.as_deref(),
    )
    .unwrap_or_else(|err| {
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
    if let Some(dir) = send_to {
        state.set_send_to_dir(dir);
        let shell_state = Arc::clone(&state);
        let _ = std::thread::Builder::new()
            .name("synk-send-to".into())
            .spawn(move || {
                if let Err(err) = shell_state.sync_send_to_menu() {
                    warn!(error = %err, "could not update the Send to entry");
                }
            });
    }

    info!(
        start_minimized,
        data_dir = %state.data_dir.display(),
        "starting Synk Windows daemon"
    );

    let daemon_state = Arc::clone(&state);
    let tray_state = Arc::clone(&state);
    let exit_state = Arc::clone(&state);
    let initial_send = args.send.unwrap_or_default();
    let pipe = instance_guard.pipe().to_owned();
    let hand_off_exiting = Arc::clone(&state.exiting);

    let builder = tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            commands::get_snapshot,
            commands::update_settings,
            commands::set_pairing_mode,
            commands::respond_pairing,
            commands::remove_peer,
            commands::set_autostart,
            commands::open_downloads_folder,
            commands::export_bug_report,
            commands::send_paths,
            commands::pick_and_send,
            commands::transfer_action,
            commands::delete_transfers,
            commands::clear_transfers,
            commands::mark_transfers_viewed,
            commands::take_transfers_asked,
            commands::clear_activity,
            commands::dismiss_crash_notice,
            commands::dismiss_notepad_notice,
            commands::fix_firewall_rule,
            commands::set_admin_helper,
            commands::open_network_settings,
            commands::open_link,
            commands::pick_save_dir,
            commands::reset_save_dir,
            commands::update_install,
            commands::update_dismiss,
        ]);
    let app = builder
        .setup(move |app| {
            daemon_state.attach_app_handle(app.handle().clone());
            // Before anything can send: a hand-off's "Will send ..." must be shown too.
            let clicked = Arc::downgrade(&daemon_state);
            daemon_state.set_notifier(Arc::new(NativeNotifier::start(Arc::new(move |click| {
                if let Some(state) = clicked.upgrade() {
                    state.on_click(&click);
                }
            }))));

            // Spawn pure-Rust LAN discovery, mTLS control, UDP input, and clipboard loops.
            let runtime_state = Arc::clone(&daemon_state);
            tauri::async_runtime::spawn(async move {
                spawn_daemon_loops(runtime_state, initial_send);
            });

            tray::init_tray(app.handle(), Arc::clone(&tray_state))?;

            let handle = app.handle().clone();
            let hand_off_state = Arc::clone(&daemon_state);
            let on_request = move |request: Request| match request {
                Request::Show => {
                    let window = handle.clone();
                    let _ = handle.run_on_main_thread(move || tray::show_main_window(&window));
                }
                Request::Send(paths) => {
                    if let Err(err) = hand_off_state.send_paths(&paths, true) {
                        warn!(error = %err, "could not send what Explorer passed");
                    }
                }
                Request::Quit => {
                    info!("received --quit hand-off request; exiting");
                    let app = handle.clone();
                    hand_off_state.exit_with(|| {
                        let _ = handle.run_on_main_thread(move || app.exit(0));
                    });
                }
            };
            let served = single_instance::serve(&pipe, hand_off_exiting, on_request);
            if let Err(err) = served {
                warn!(error = %err, "could not open the hand-off pipe; later launches cannot reach Synk");
            }

            // The main window is declared with `"create": false`: a `--minimized` login start never
            // boots WebView2, and everyone else gets it from the same code path as the tray.
            if !start_minimized {
                tray::show_main_window(app.handle());
            }
            Ok(())
        })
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
    fn send_to_arguments_become_a_send_request() {
        let parse = |args: &[&str]| Args::parse(args.iter().map(OsString::from));
        assert_eq!(parse(&[]).request(), Some(Request::Show));
        assert_eq!(parse(&["--minimized"]).request(), None);
        assert_eq!(parse(&["-Embedding"]), parse(&["--minimized"]));
        assert!(parse(&[]).is_plain());
        for args in [
            &["--minimized"][..],
            &["-Embedding"],
            &["--quit"],
            &["--send", "C:\\x"],
            &["--update-failed=0.5.1"],
        ] {
            assert!(!parse(args).is_plain(), "{args:?}");
        }
        assert_eq!(parse(&["--quit"]).request(), Some(Request::Quit));
        assert!(parse(&["--quit"]).quit);
        assert_eq!(
            parse(&["--quit", r"--write-paths=C:\tmp\paths.txt"]).write_paths,
            Some(PathBuf::from(r"C:\tmp\paths.txt"))
        );
        assert_eq!(
            parse(&["--update-failed=0.5.1"]).update_failed,
            Some("0.5.1".to_owned())
        );
        assert_eq!(
            parse(&["--update-failed"]).update_failed,
            Some(String::new())
        );
        let missing = r"C:\not here\a b.txt";
        let args = parse(&["--send", missing, r"D:\x", r"not here\rel.txt"]);
        let here = std::env::current_dir().unwrap();
        assert_eq!(
            args.request(),
            Some(Request::Send(vec![
                missing.into(),
                r"D:\x".into(),
                here.join(r"not here\rel.txt")
            ]))
        );
        assert_eq!(
            parse(&["--send"]).request(),
            Some(Request::Send(Vec::new()))
        );
    }

    #[test]
    fn quit_exit_code_is_zero_when_idle_or_delivered_and_nonzero_on_no_answer() {
        assert_eq!(quit_exit_code(QuitOutcome::NotRunning), 0);
        assert_eq!(quit_exit_code(QuitOutcome::Delivered), 0);
        assert_ne!(quit_exit_code(QuitOutcome::NoAnswer), 0);
    }

    #[test]
    fn the_startup_error_names_the_problem_and_the_log_folder() {
        let text =
            startup_failure_text("Its data could not be loaded.", Some(Path::new("C:\\logs")));
        assert!(text.contains("Its data could not be loaded."));
        assert!(text.contains("C:\\logs"));
        assert!(!startup_failure_text("No folder.", None).contains("log folder"));
    }

    #[test]
    fn elevated_firewall_mode_short_circuits_before_daemon_startup() {
        let mut ran = None;
        assert_eq!(
            firewall::dispatch_elevated(
                &[
                    OsString::from("--fix-firewall"),
                    OsString::from("allow-private")
                ],
                |action| {
                    ran = Some(action);
                    Ok(())
                }
            ),
            Some(0)
        );
        assert_eq!(
            ran,
            Some(firewall::ElevatedAction::Allow(
                firewall::TargetProfile::Private
            ))
        );
        assert_eq!(
            firewall::dispatch_elevated(
                &[OsString::from("--fix-firewall"), OsString::from("bad")],
                |_| unreachable!("invalid arguments must not run"),
            ),
            Some(2)
        );
        assert_eq!(
            firewall::dispatch_elevated(&[OsString::from("--minimized")], |_| unreachable!()),
            None
        );
    }
}
