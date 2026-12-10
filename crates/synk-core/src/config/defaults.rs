use super::{
    ClipboardConfig, DeviceConfig, FilesConfig, InputConfig, LogConfig, NetworkConfig, SynkConfig,
};

pub const DEFAULT_CONTROL_PORT: u16 = 41721;
pub const DEFAULT_INPUT_UDP_PORT: u16 = 41722;
pub const DEFAULT_MAX_IMAGE_MB: u32 = 25;
pub const DEFAULT_OTP_CLEAR_SECS: u32 = 60;
pub const DEFAULT_MAX_FILE_MB: u32 = 4096;

/// Build a safe, lean default configuration for first launch.
pub fn default_config() -> SynkConfig {
    SynkConfig {
        device: DeviceConfig::default(),
        network: NetworkConfig::default(),
        clipboard: ClipboardConfig::default(),
        input: InputConfig::default(),
        files: FilesConfig::default(),
        logging: LogConfig::default(),
    }
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            id: generate_device_id(),
            name: default_device_name(),
        }
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            control_port: DEFAULT_CONTROL_PORT,
            input_udp_port: DEFAULT_INPUT_UDP_PORT,
        }
    }
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            receive_enabled: true,
            send_enabled: true,
            allow_images: true,
            max_image_mb: DEFAULT_MAX_IMAGE_MB,
            otp_auto_clear_secs: DEFAULT_OTP_CLEAR_SECS,
        }
    }
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            remote_input_enabled: true,
            pointer_sensitivity: 1.0,
        }
    }
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            receive_enabled: true,
            max_file_mb: DEFAULT_MAX_FILE_MB,
        }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            color: true,
            show_targets: false,
        }
    }
}

/// Generate a 128-bit random hex device ID (32 lowercase hex characters).
pub fn generate_device_id() -> String {
    hex::encode(crate::crypto::random_bytes::<16>())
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
