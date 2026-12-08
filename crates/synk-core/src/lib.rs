//! Shared core engine for Synk (Windows host & Android client).
//!
//! Organized in a tree-branch hierarchy:
//! - `config`: typed user configuration and TOML persistence
//! - `logging`: single unified colored `tracing` logger
//! - `crypto`: TOFU identity certificates, mTLS 1.3, and ChaCha20-Poly1305 UDP cipher
//! - `protocol`: compact versioned binary wire framing
//! - `sanitize`: magic-byte image inspection and NTFS-safe path guards
//! - `discovery`: LAN UDP device discovery beacons
//! - `transport`: hybrid TCP (reliable control/clipboard/files) + UDP (low-latency mouse)

pub mod config;
pub mod crypto;
pub mod discovery;
pub mod error;
pub mod logging;
pub mod protocol;
pub mod sanitize;
pub mod transport;

pub use error::{SynkError, SynkResult};
