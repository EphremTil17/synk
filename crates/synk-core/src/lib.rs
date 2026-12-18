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
//! - `host_input`: (Windows only) the `SendInput` injector and the input state machine shared by the daemon and the benchmark
//! - `session`: handshake and pairing, and the cancel-safe session runner
//! - `transfer`: the resumable, verified file-transfer engine (wire protocol v4), names and categories

pub mod config;
pub mod crypto;
pub mod discovery;
pub mod error;
pub mod fsutil;
#[cfg(windows)]
pub mod host_input;
pub mod logging;
pub mod protocol;
pub mod sanitize;
pub mod session;
pub mod transfer;
pub mod transport;

pub use error::{SynkError, SynkResult};

/// This build's app version: the workspace version, such as "0.5.0".
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The commit this build was made from: the first 9 characters of `SYNK_BUILD_COMMIT` at build
/// time, or "" when it was not set.
pub const BUILD_COMMIT: &str = match option_env!("SYNK_BUILD_COMMIT") {
    Some(commit) if commit.len() > 9 => commit.split_at(9).0,
    Some(commit) => commit,
    None => "",
};
