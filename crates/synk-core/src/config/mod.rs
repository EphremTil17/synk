//! Typed configuration branch for Synk.

pub mod defaults;
pub mod store;

use serde::{Deserialize, Serialize};

/// Top-level Synk configuration stored as human-readable TOML.
///
/// Every section and field falls back to its default when missing, and unknown keys are ignored,
/// so files written by older or newer versions still load.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SynkConfig {
    pub device: DeviceConfig,
    pub network: NetworkConfig,
    pub clipboard: ClipboardConfig,
    pub input: InputConfig,
    pub files: FilesConfig,
    pub logging: LogConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DeviceConfig {
    /// Stable UUID-style identifier generated on first launch.
    pub id: String,
    /// Human-readable device name shown during LAN discovery.
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetworkConfig {
    /// TCP port used for mTLS 1.3 control, clicks, clipboard, and file streams.
    pub control_port: u16,
    /// UDP port used for encrypted low-latency mouse movement deltas.
    pub input_udp_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ClipboardConfig {
    /// Master switch for receiving clipboard updates from paired peers.
    pub receive_enabled: bool,
    /// Master switch for automatically pushing clipboard updates to paired peers.
    pub send_enabled: bool,
    /// Allow clipboard images (subject to magic-byte + re-encode sanitization).
    pub allow_images: bool,
    /// Maximum allowed clipboard image payload size in megabytes (1..=32).
    pub max_image_mb: u32,
    /// Auto-clear incoming OTPs from Windows clipboard after N seconds (0 = disabled).
    pub otp_auto_clear_secs: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct InputConfig {
    /// Allow remote mouse and keyboard injection from paired peers.
    pub remote_input_enabled: bool,
    /// Pointer speed multiplier (1.0 = default).
    pub pointer_sensitivity: f32,
    /// Type text from the phone slower, for programs that garble it at full speed.
    pub type_slower: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FilesConfig {
    /// Accept files sent by paired peers.
    pub receive_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LogConfig {
    /// Log verbosity level: "trace", "debug", "info", "warn", or "error".
    pub level: String,
    /// Enable ANSI colored output in terminal logs.
    pub color: bool,
    /// Include source file and line numbers (helpful in debug mode).
    pub show_targets: bool,
}

impl Default for SynkConfig {
    fn default() -> Self {
        defaults::default_config()
    }
}
