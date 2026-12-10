//! System tray branch + destroy-on-close `WebView2` window creation.

use std::sync::{Arc, OnceLock};

use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WebviewWindowBuilder, Wry};
use tracing::{info, warn};

use synk_core::config::SynkConfig;

use crate::daemon::{DaemonState, SettingsPatch};

/// The checkable tray items, kept so settings changed elsewhere can update their check marks.
struct MenuItems {
    receive: CheckMenuItem<Wry>,
    send: CheckMenuItem<Wry>,
    input: CheckMenuItem<Wry>,
}

/// A quick setting the tray flips. Each one writes only its own field.
#[derive(Clone, Copy)]
enum Toggle {
    ReceiveClipboard,
    SendClipboard,
    RemoteInput,
}

impl Toggle {
    fn from_menu_id(id: &str) -> Option<Self> {
        match id {
            "toggle_receive" => Some(Self::ReceiveClipboard),
            "toggle_send" => Some(Self::SendClipboard),
            "toggle_input" => Some(Self::RemoteInput),
            _ => None,
        }
    }

    /// The patch that flips this setting and nothing else.
    fn patch(self, cfg: &SynkConfig) -> SettingsPatch {
        let mut patch = SettingsPatch::default();
        match self {
            Self::ReceiveClipboard => patch.receive_enabled = Some(!cfg.clipboard.receive_enabled),
            Self::SendClipboard => patch.send_enabled = Some(!cfg.clipboard.send_enabled),
            Self::RemoteInput => patch.remote_input_enabled = Some(!cfg.input.remote_input_enabled),
        }
        patch
    }
}

static MENU_ITEMS: OnceLock<MenuItems> = OnceLock::new();

/// Create or focus the main Synk window. The window is defined once, in `tauri.conf.json`
/// (`"create": false`), so `WebView2` only exists while the window does.
pub(crate) fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }

    let Some(config) = app.config().app.windows.iter().find(|w| w.label == "main") else {
        warn!("tauri.conf.json defines no \"main\" window");
        return;
    };
    match WebviewWindowBuilder::from_config(app, config).and_then(WebviewWindowBuilder::build) {
        Ok(window) => {
            let _ = window.set_focus();
        }
        Err(err) => warn!(error = %err, "failed to open the main window"),
    }
}

/// Bring the tray check marks in line with `state`'s config. Blocks on the UI thread when called from
/// another thread, so never call it while holding a daemon lock.
pub(crate) fn sync_menu(state: &DaemonState) {
    let Some(items) = MENU_ITEMS.get() else {
        return;
    };
    let cfg = state.config_snapshot();
    let _ = items.receive.set_checked(cfg.clipboard.receive_enabled);
    let _ = items.send.set_checked(cfg.clipboard.send_enabled);
    let _ = items.input.set_checked(cfg.input.remote_input_enabled);
}

/// Flip a setting from a tray click and persist it off the UI thread.
fn toggle_from_tray(state: Arc<DaemonState>, toggle: Toggle) {
    tauri::async_runtime::spawn_blocking(move || {
        let patch = toggle.patch(&state.config_snapshot());
        match state.apply_settings_patch(&patch) {
            Ok(_) => info!("toggled setting from tray"),
            Err(err) => warn!(error = %err, "could not save the tray setting"),
        }
        sync_menu(&state);
        state.notify_ui();
    });
}

/// Build the system tray icon and its context menu.
pub(crate) fn init_tray(app: &AppHandle, state: Arc<DaemonState>) -> tauri::Result<()> {
    let cfg = state.config_snapshot();

    let open_item = MenuItem::with_id(app, "open", "Open Synk", true, None::<&str>)?;
    let receive_item = CheckMenuItem::with_id(
        app,
        "toggle_receive",
        "Receive clipboard from phone",
        true,
        cfg.clipboard.receive_enabled,
        None::<&str>,
    )?;
    let send_item = CheckMenuItem::with_id(
        app,
        "toggle_send",
        "Send clipboard to phone",
        true,
        cfg.clipboard.send_enabled,
        None::<&str>,
    )?;
    let input_item = CheckMenuItem::with_id(
        app,
        "toggle_input",
        "Remote input",
        true,
        cfg.input.remote_input_enabled,
        None::<&str>,
    )?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Synk", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &open_item,
            &receive_item,
            &send_item,
            &input_item,
            &quit_item,
        ],
    )?;
    let _ = MENU_ITEMS.set(MenuItems {
        receive: receive_item,
        send: send_item,
        input: input_item,
    });

    TrayIconBuilder::with_id("synk-tray")
        .icon(tauri::include_image!("icons/icon.png"))
        .tooltip("Synk — LAN Companion")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "quit" => {
                info!("quitting Synk from system tray");
                app.exit(0);
            }
            id => {
                if let Some(toggle) = Toggle::from_menu_id(id) {
                    toggle_from_tray(Arc::clone(&state), toggle);
                }
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(receive: bool, send: bool, input: bool) -> SynkConfig {
        let mut cfg = SynkConfig::default();
        cfg.clipboard.receive_enabled = receive;
        cfg.clipboard.send_enabled = send;
        cfg.input.remote_input_enabled = input;
        cfg
    }

    /// Which of the three fields the patch sets, and to what.
    fn set_fields(patch: &SettingsPatch) -> (Option<bool>, Option<bool>, Option<bool>) {
        (
            patch.receive_enabled,
            patch.send_enabled,
            patch.remote_input_enabled,
        )
    }

    #[test]
    fn each_toggle_writes_only_its_own_field() {
        let cfg = cfg(true, false, true);
        assert_eq!(
            set_fields(&Toggle::ReceiveClipboard.patch(&cfg)),
            (Some(false), None, None)
        );
        assert_eq!(
            set_fields(&Toggle::SendClipboard.patch(&cfg)),
            (None, Some(true), None)
        );
        assert_eq!(
            set_fields(&Toggle::RemoteInput.patch(&cfg)),
            (None, None, Some(false))
        );
    }

    #[test]
    fn a_direction_the_user_turned_off_stays_off_when_the_other_flips() {
        let cfg = cfg(true, false, true);
        let patch = Toggle::ReceiveClipboard.patch(&cfg);
        assert_eq!(patch.send_enabled, None, "send_enabled is not touched");
    }

    #[test]
    fn menu_ids_map_to_their_toggles() {
        for (id, expected) in [
            ("toggle_receive", (Some(true), None, None)),
            ("toggle_send", (None, Some(true), None)),
            ("toggle_input", (None, None, Some(true))),
        ] {
            let toggle = Toggle::from_menu_id(id).expect(id);
            assert_eq!(
                set_fields(&toggle.patch(&cfg(false, false, false))),
                expected
            );
        }
        assert!(Toggle::from_menu_id("open").is_none());
        assert!(Toggle::from_menu_id("quit").is_none());
    }
}
