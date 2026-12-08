//! Background daemon state, filesystem layout, pairing coordination, and telemetry.

pub mod server;
pub mod trust_store;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use synk_core::config::{store, SynkConfig};
use synk_core::crypto::DeviceIdentity;
use synk_core::error::SynkResult;
use tauri::{AppHandle, Emitter};
use tokio::sync::oneshot;

use crate::autostart;
use crate::clipboard::WindowsClipboard;
use trust_store::{TrustStore, TrustedPeer};

const MAX_RECENT_EVENTS: usize = 20;

/// Pending 6-digit SAS pairing request awaiting user approval in the Windows UI.
#[derive(Debug, Clone, Serialize)]
pub struct PendingPairingView {
    pub device_id: String,
    pub device_name: String,
    pub sas_code: String,
    pub fingerprint_short: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivityItem {
    pub kind: String,
    pub summary: String,
    pub timestamp_unix: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectedPeerView {
    pub device_id: String,
    pub device_name: String,
    pub ip: String,
    pub udp_packets_received: u64,
    pub last_rtt_us: u64,
}

/// Complete read-only UI state snapshot returned to the minimal frontend via Tauri IPC.
#[derive(Debug, Clone, Serialize)]
pub struct DaemonSnapshot {
    pub host_name: String,
    pub host_id: String,
    pub control_port: u16,
    pub input_udp_port: u16,
    pub pairing_mode: bool,
    pub autostart_enabled: bool,
    pub connected_peer: Option<ConnectedPeerView>,
    pub pending_pairing: Option<PendingPairingView>,
    pub trusted_peers: Vec<TrustedPeer>,
    pub recent_activity: Vec<ActivityItem>,
    pub config: SynkConfig,
}

/// Subset of user-editable settings pushed from the Settings UI.
#[derive(Debug, Clone, Deserialize)]
pub struct SettingsPatch {
    pub device_name: Option<String>,
    pub receive_enabled: Option<bool>,
    pub send_enabled: Option<bool>,
    pub allow_images: Option<bool>,
    pub max_image_mb: Option<u32>,
    pub otp_auto_clear_secs: Option<u32>,
    pub remote_input_enabled: Option<bool>,
    pub target_polling_hz: Option<u16>,
    pub pointer_sensitivity: Option<f32>,
    pub log_level: Option<String>,
}

pub struct PendingPairingSlot {
    pub view: PendingPairingView,
    pub responder: oneshot::Sender<bool>,
}

/// Shared application state owned by the background Rust daemon.
pub struct DaemonState {
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub downloads_dir: PathBuf,
    pub identity: DeviceIdentity,
    pub clipboard: WindowsClipboard,
    pub config: RwLock<SynkConfig>,
    pub trust_store: RwLock<TrustStore>,
    pub pairing_mode: RwLock<bool>,
    pub autostart_enabled: AtomicBool,
    pub connected_peer: RwLock<Option<ConnectedPeerView>>,
    pub pending_pairing: tokio::sync::Mutex<Option<PendingPairingSlot>>,
    pub recent_activity: RwLock<VecDeque<ActivityItem>>,
    ui_handle: RwLock<Option<AppHandle>>,
}

impl DaemonState {
    pub fn initialize() -> SynkResult<Arc<Self>> {
        let data_dir = resolve_data_dir();
        let config_path = data_dir.join("config.toml");
        let trust_path = data_dir.join("trusted_peers.toml");
        let downloads_dir = resolve_downloads_dir();

        let config = store::load_or_create(&config_path)?;
        let identity = DeviceIdentity::load_or_create(&data_dir.join("identity"), &config.device.id)?;
        let trust_store = TrustStore::load_or_create(trust_path)?;

        Ok(Arc::new(Self {
            data_dir,
            config_path,
            downloads_dir,
            identity,
            clipboard: WindowsClipboard::new(),
            config: RwLock::new(config),
            trust_store: RwLock::new(trust_store),
            pairing_mode: RwLock::new(false),
            autostart_enabled: AtomicBool::new(autostart::is_enabled()),
            connected_peer: RwLock::new(None),
            pending_pairing: tokio::sync::Mutex::new(None),
            recent_activity: RwLock::new(VecDeque::with_capacity(MAX_RECENT_EVENTS)),
            ui_handle: RwLock::new(None),
        }))
    }

    /// Attach the Tauri `AppHandle` once at startup so backend state transitions push directly to the UI.
    pub fn attach_app_handle(&self, handle: AppHandle) {
        if let Ok(mut slot) = self.ui_handle.write() {
            *slot = Some(handle);
        }
    }

    /// Push a fresh state snapshot to the UI window (no-op when closed to tray; zero polling).
    pub fn notify_ui(&self) {
        let handle = self.ui_handle.read().ok().and_then(|slot| slot.clone());
        if let Some(app) = handle {
            let _ = app.emit("synk://state", self.snapshot());
        }
    }

    pub fn snapshot(&self) -> DaemonSnapshot {
        let cfg = self.config.read().unwrap().clone();
        let trusted = self.trust_store.read().unwrap().list();
        let pairing_mode = *self.pairing_mode.read().unwrap();
        let connected = self.connected_peer.read().unwrap().clone();
        let recent: Vec<ActivityItem> = self
            .recent_activity
            .read()
            .unwrap()
            .iter()
            .cloned()
            .collect();

        let pending_pairing = self
            .pending_pairing
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|s| s.view.clone()));

        DaemonSnapshot {
            host_name: cfg.device.name.clone(),
            host_id: cfg.device.id.clone(),
            control_port: cfg.network.control_port,
            input_udp_port: cfg.network.input_udp_port,
            pairing_mode,
            autostart_enabled: self.autostart_enabled.load(Ordering::Relaxed),
            connected_peer: connected,
            pending_pairing,
            trusted_peers: trusted,
            recent_activity: recent,
            config: cfg,
        }
    }

    pub fn push_activity(&self, kind: &str, summary: impl Into<String>) {
        let mut list = self.recent_activity.write().unwrap();
        if list.len() >= MAX_RECENT_EVENTS {
            list.pop_back();
        }
        list.push_front(ActivityItem {
            kind: kind.to_string(),
            summary: summary.into(),
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        });
        drop(list);
        self.notify_ui();
    }

    pub fn apply_settings_patch(&self, patch: SettingsPatch) -> SynkResult<SynkConfig> {
        let mut cfg = self.config.write().unwrap();
        if let Some(name) = patch.device_name {
            if !name.trim().is_empty() {
                cfg.device.name = name.trim().to_string();
            }
        }
        if let Some(v) = patch.receive_enabled {
            cfg.clipboard.receive_enabled = v;
        }
        if let Some(v) = patch.send_enabled {
            cfg.clipboard.send_enabled = v;
        }
        if let Some(v) = patch.allow_images {
            cfg.clipboard.allow_images = v;
        }
        if let Some(v) = patch.max_image_mb {
            cfg.clipboard.max_image_mb = v;
        }
        if let Some(v) = patch.otp_auto_clear_secs {
            cfg.clipboard.otp_auto_clear_secs = v;
        }
        if let Some(v) = patch.remote_input_enabled {
            cfg.input.remote_input_enabled = v;
        }
        if let Some(v) = patch.target_polling_hz {
            cfg.input.target_polling_hz = v;
        }
        if let Some(v) = patch.pointer_sensitivity {
            cfg.input.pointer_sensitivity = v;
        }
        if let Some(v) = patch.log_level {
            synk_core::logging::set_runtime_level(&v);
            cfg.logging.level = v;
        }

        store::save(&self.config_path, &cfg)?;
        Ok(cfg.clone())
    }
}

fn resolve_data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("Synk");
    }
    PathBuf::from(".").join(".synk-data")
}

fn resolve_downloads_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join("Downloads").join("Synk");
    }
    PathBuf::from(".").join("Downloads").join("Synk")
}
