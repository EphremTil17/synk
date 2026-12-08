use rand::RngCore;

use super::{
    ClipboardConfig, DeviceConfig, InputConfig, LogConfig, NetworkConfig, SynkConfig,
};

pub const DEFAULT_DISCOVERY_PORT: u16 = 41720;
pub const DEFAULT_CONTROL_PORT: u16 = 41721;
pub const DEFAULT_INPUT_UDP_PORT: u16 = 41722;
pub const DEFAULT_MAX_IMAGE_MB: u32 = 25;
pub const DEFAULT_OTP_CLEAR_SECS: u32 = 60;
pub const DEFAULT_TARGET_POLLING_HZ: u16 = 240;

/// Build a safe, lean default configuration for first launch.
pub fn default_config() -> SynkConfig {
    SynkConfig {
        device: DeviceConfig {
            id: generate_device_id(),
            name: default_device_name(),
        },
        network: NetworkConfig {
            discovery_port: DEFAULT_DISCOVERY_PORT,
            control_port: DEFAULT_CONTROL_PORT,
            input_udp_port: DEFAULT_INPUT_UDP_PORT,
        },
        clipboard: ClipboardConfig {
            receive_enabled: true,
            send_enabled: true,
            allow_images: true,
            max_image_mb: DEFAULT_MAX_IMAGE_MB,
            otp_auto_clear_secs: DEFAULT_OTP_CLEAR_SECS,
        },
        input: InputConfig {
            remote_input_enabled: true,
            target_polling_hz: DEFAULT_TARGET_POLLING_HZ,
            pointer_sensitivity: 1.0,
        },
        logging: LogConfig {
            level: "info".to_string(),
            color: true,
            show_targets: false,
        },
    }
}

/// Generate a 128-bit random hex device ID (32 lowercase hex characters).
pub fn generate_device_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn default_device_name() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        if !name.trim().is_empty() {
            return name;
        }
    }
    if let Ok(name) = std::env::var("HOSTNAME") {
        if !name.trim().is_empty() {
            return name;
        }
    }
    "Synk-Device".to_string()
}
