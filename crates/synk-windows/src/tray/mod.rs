//! System tray branch + destroy-on-close WebView2 window recreation.

use std::sync::Arc;

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use tracing::info;

use crate::daemon::{DaemonState, SettingsPatch};

const ICON_PNG: &[u8] = include_bytes!("../../icons/icon.png");

/// Create or focus the main Synk window (recreates WebView2 fresh after close-to-tray).
pub fn open_or_focus_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }

    let built = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("Synk")
        .inner_size(420.0, 640.0)
        .min_inner_size(380.0, 540.0)
        .decorations(false)
        .center()
        .build();

    if let Ok(window) = built {
        let _ = window.set_focus();
    }
}

/// Build the monochrome system tray icon and lean context menu.
pub fn init_tray(app: &AppHandle, state: Arc<DaemonState>) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open", "Open Synk", true, None::<&str>)?;
    let toggle_clip = MenuItem::with_id(
        app,
        "toggle_clipboard",
        "Toggle Clipboard Sync",
        true,
        None::<&str>,
    )?;
    let toggle_input = MenuItem::with_id(
        app,
        "toggle_input",
        "Toggle Remote Input",
        true,
        None::<&str>,
    )?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Synk", true, None::<&str>)?;

    let menu = Menu::with_items(app, &[&open_item, &toggle_clip, &toggle_input, &quit_item])?;

    let decoded = image::load_from_memory(ICON_PNG)
        .expect("embedded tray icon PNG must decode")
        .to_rgba8();
    let (w, h) = decoded.dimensions();
    let tray_image = Image::new_owned(decoded.into_raw(), w, h);

    let menu_state = Arc::clone(&state);
    TrayIconBuilder::with_id("synk-tray")
        .icon(tray_image)
        .tooltip("Synk — LAN Companion")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "open" => open_or_focus_main_window(app),
            "toggle_clipboard" => {
                let current = menu_state.config.read().unwrap().clipboard.receive_enabled;
                let _ = menu_state.apply_settings_patch(SettingsPatch {
                    device_name: None,
                    receive_enabled: Some(!current),
                    send_enabled: Some(!current),
                    allow_images: None,
                    max_image_mb: None,
                    otp_auto_clear_secs: None,
                    remote_input_enabled: None,
                    target_polling_hz: None,
                    pointer_sensitivity: None,
                    log_level: None,
                });
                menu_state.notify_ui();
                info!(enabled = !current, "toggled clipboard sync from tray");
            }
            "toggle_input" => {
                let current = menu_state.config.read().unwrap().input.remote_input_enabled;
                let _ = menu_state.apply_settings_patch(SettingsPatch {
                    device_name: None,
                    receive_enabled: None,
                    send_enabled: None,
                    allow_images: None,
                    max_image_mb: None,
                    otp_auto_clear_secs: None,
                    remote_input_enabled: Some(!current),
                    target_polling_hz: None,
                    pointer_sensitivity: None,
                    log_level: None,
                });
                menu_state.notify_ui();
                info!(enabled = !current, "toggled remote input from tray");
            }
            "quit" => {
                info!("quitting Synk from system tray");
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                open_or_focus_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}
