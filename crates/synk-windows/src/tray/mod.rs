//! System tray branch + destroy-on-close `WebView2` window creation.

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WebviewWindowBuilder, Wry};
use tracing::{info, warn};
use windows_sys::w;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetSystemMetrics, MessageBoxW, MB_ICONERROR, MB_OK, SM_CXSMICON,
};

use synk_core::config::SynkConfig;

use crate::daemon::{DaemonState, SettingsPatch};

/// Exact sizes embedded in `icons/icon.ico` so every Windows DPI scaling (100%..300%+) and
/// Explorer icon view finds an unscaled frame.
#[cfg(test)]
const EXPECTED_ICO_SIZES: [u16; 10] = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256];

/// Effective DPI of the Windows taskbar (falling back to the system DPI, then 96).
fn current_tray_dpi() -> u32 {
    // SAFETY: `Shell_TrayWnd` is a NUL-terminated static literal; null window name matches any title.
    let tray_hwnd = unsafe { FindWindowW(w!("Shell_TrayWnd"), null()) };
    if !tray_hwnd.is_null() {
        // SAFETY: `tray_hwnd` is a non-null HWND just returned by `FindWindowW`.
        let dpi = unsafe { GetDpiForWindow(tray_hwnd) };
        if dpi > 0 {
            return dpi;
        }
    }
    // SAFETY: plain query with no parameters.
    let system_dpi = unsafe { GetDpiForSystem() };
    if system_dpi > 0 {
        system_dpi
    } else {
        96
    }
}

/// Desired square pixel dimension for the system tray icon at `dpi` (e.g. 16 at 96, 20 at 120,
/// 24 at 144, 32 at 192).
fn tray_icon_size_for_dpi(dpi: u32) -> u32 {
    let dpi = dpi.max(96);
    // SAFETY: `SM_CXSMICON` is a valid system metric index and `dpi >= 96`.
    let metric = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
    if metric > 0 {
        return metric.cast_unsigned();
    }
    // SAFETY: `SM_CXSMICON` is a valid system metric index.
    let fallback = unsafe { GetSystemMetrics(SM_CXSMICON) };
    if fallback > 0 {
        return fallback.cast_unsigned();
    }
    (dpi.saturating_mul(16) + 48) / 96
}

/// Select the DPI-appropriate tray icon from the embedded multi-resolution `icon.ico`,
/// falling back cleanly if the Win32 resource lookup fails.
fn tray_icon_for_current_dpi() -> Image<'static> {
    let size = tray_icon_size_for_dpi(current_tray_dpi());
    Image::from_app_icon_resource(size)
        .unwrap_or_else(|_| tauri::include_image!("icons/icon.png").to_owned())
}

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
static WINDOW_OPEN_ERROR_SHOWN: AtomicBool = AtomicBool::new(false);

const WEBVIEW2_DOWNLOAD_URL: &str =
    "https://developer.microsoft.com/en-us/microsoft-edge/webview2/";

fn webview2_missing_text(err: &str) -> String {
    format!(
        "Synk could not open its window because Microsoft Edge WebView2 Runtime is missing or could not start.\n\n\
         Install the Evergreen WebView2 Runtime from:\n\
         {WEBVIEW2_DOWNLOAD_URL}\n\n\
         Details: {err}"
    )
}

fn show_webview2_error_box(body: &str) {
    let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let text = wide(body);
    let title = wide("Synk");
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call; a null owner is allowed.
    unsafe {
        MessageBoxW(
            null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Handle a `WebviewWindowBuilder::build` failure: always log, and show a Windows error box once
/// per run explaining that `WebView2` is missing.
fn report_window_open_failure(err: &str, shown: &AtomicBool, notify: impl FnOnce(&str)) {
    warn!(error = %err, "failed to open the main window");
    if !shown.swap(true, Ordering::AcqRel) {
        notify(&webview2_missing_text(err));
    }
}

/// Create or focus the main Synk window. The window is defined once, in `tauri.conf.json`
/// (`"create": false`), so `WebView2` only exists while the window does.
pub(crate) fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        if let Some(state) = app.try_state::<Arc<DaemonState>>() {
            state.refresh_network();
            state.maybe_check_update_on_open();
        }
        return;
    }

    let Some(config) = app.config().app.windows.iter().find(|w| w.label == "main") else {
        warn!("tauri.conf.json defines no \"main\" window");
        return;
    };
    match WebviewWindowBuilder::from_config(app, config).and_then(WebviewWindowBuilder::build) {
        Ok(window) => {
            let _ = window.set_focus();
            if let Some(state) = app.try_state::<Arc<DaemonState>>() {
                state.maybe_check_update_on_open();
            }
        }
        Err(err) => report_window_open_failure(
            &err.to_string(),
            &WINDOW_OPEN_ERROR_SHOWN,
            show_webview2_error_box,
        ),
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
        .icon(tray_icon_for_current_dpi())
        .tooltip("Synk — LAN Companion")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "quit" => {
                info!("quitting Synk from system tray");
                state.exit_with(|| app.exit(0));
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

    #[test]
    fn icon_ico_contains_expected_dpi_sizes() {
        let bytes = include_bytes!("../../icons/icon.ico");
        assert!(bytes.len() >= 6);
        assert_eq!(u16::from_le_bytes([bytes[0], bytes[1]]), 0);
        assert_eq!(u16::from_le_bytes([bytes[2], bytes[3]]), 1);
        let count = usize::from(u16::from_le_bytes([bytes[4], bytes[5]]));
        assert_eq!(count, EXPECTED_ICO_SIZES.len());

        let mut sizes = Vec::with_capacity(count);
        for i in 0..count {
            let entry = &bytes[6 + i * 16..6 + (i + 1) * 16];
            let w = if entry[0] == 0 {
                256
            } else {
                u16::from(entry[0])
            };
            let h = if entry[1] == 0 {
                256
            } else {
                u16::from(entry[1])
            };
            assert_eq!(w, h, "entry {i} must be square");
            let bpp = u16::from_le_bytes([entry[6], entry[7]]);
            assert_eq!(bpp, 32, "entry {w} must be 32bpp");
            let len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
            let off = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
            let payload = &bytes[off..off + len];
            sizes.push(w);

            if w == 256 {
                assert!(payload.starts_with(b"\x89PNG\r\n\x1a\n"), "256 must be PNG");
            } else {
                let n = usize::from(w);
                let header_sz = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let dib_w = i32::from_le_bytes(payload[4..8].try_into().unwrap());
                let dib_h = i32::from_le_bytes(payload[8..12].try_into().unwrap());
                let dib_bpp = u16::from_le_bytes([payload[14], payload[15]]);
                let mask_row_stride = n.div_ceil(8).div_ceil(4) * 4;
                assert_eq!(header_sz, 40);
                assert_eq!(dib_w, i32::from(w));
                assert_eq!(dib_h, i32::from(w) * 2);
                assert_eq!(dib_bpp, 32);
                assert_eq!(payload.len(), 40 + n * n * 4 + mask_row_stride * n);
            }
        }
        assert_eq!(sizes, EXPECTED_ICO_SIZES);
    }

    #[test]
    fn tray_icon_size_follows_windows_dpi() {
        assert_eq!(tray_icon_size_for_dpi(96), 16);
        assert_eq!(tray_icon_size_for_dpi(120), 20);
        assert_eq!(tray_icon_size_for_dpi(144), 24);
        assert_eq!(tray_icon_size_for_dpi(192), 32);
        assert_eq!(tray_icon_size_for_dpi(240), 40);
        assert_eq!(tray_icon_size_for_dpi(288), 48);
    }

    #[test]
    fn embedded_app_icon_loads_every_size_from_exe_resource() {
        for &size in &EXPECTED_ICO_SIZES {
            let img = Image::from_app_icon_resource(u32::from(size))
                .unwrap_or_else(|err| panic!("from_app_icon_resource failed for {size}: {err}"));
            assert_eq!(img.width(), u32::from(size));
            assert_eq!(img.height(), u32::from(size));
            assert_eq!(img.rgba().len(), usize::from(size) * usize::from(size) * 4);
        }
    }

    #[test]
    fn window_build_failure_notifies_user_about_webview2_once() {
        // AC-34 (ENVIRONMENT-4 / LIFECYCLE-6): when Synk cannot create its window, it must notify
        // the user that WebView2 is missing (once per run) instead of only logging.
        let shown = AtomicBool::new(false);
        let mut messages = Vec::new();
        report_window_open_failure("WebView2 runtime not found", &shown, |msg| {
            messages.push(msg.to_owned());
        });
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].contains("WebView2"),
            "error box must name WebView2: {}",
            messages[0]
        );
        assert!(
            messages[0].contains("https://developer.microsoft.com/en-us/microsoft-edge/webview2/"),
            "error box must say where to get WebView2: {}",
            messages[0]
        );

        // A second failure in the same run must not spam another dialog.
        report_window_open_failure("still missing", &shown, |msg| {
            messages.push(msg.to_owned());
        });
        assert_eq!(messages.len(), 1);
    }
}
