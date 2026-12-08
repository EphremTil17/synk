//! Event queue pushed from the Rust networking engine to the Kotlin Android layer.

use serde::Serialize;

/// Events emitted by `MobileEngine` and drained by Kotlin UI / ForegroundService.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum MobileEvent {
    HostDiscovered {
        device_id: String,
        device_name: String,
        ip: String,
    },
    Connected {
        host_name: String,
        host_ip: String,
        udp_port: u16,
    },
    Disconnected {
        reason: String,
    },
    PairingPrompt {
        host_name: String,
        sas_code: String,
        fingerprint_short: String,
    },
    IncomingClipboardText {
        text: String,
        is_otp: bool,
    },
    IncomingClipboardImage {
        /// Base64-encoded clean PNG bytes ready for Android clipboard / cache URI.
        png_base64: String,
    },
    TransferStatus {
        file_name: String,
        verified: bool,
    },
    LatencySample {
        rtt_us: u64,
    },
    Error {
        message: String,
    },
}
