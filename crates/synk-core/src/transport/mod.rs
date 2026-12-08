//! Hybrid network transport branch:
//! - `tcp_channel`: mTLS 1.3 reliable channel (`TCP_NODELAY`) for control, clicks, keys, clipboard, files
//! - `udp_channel`: ChaCha20-Poly1305 encrypted low-latency channel (`IP_TOS`) for mouse deltas

pub mod tcp_channel;
pub mod udp_channel;

pub use tcp_channel::{accept_mtls, connect_mtls, MtlsPeerStream};
pub use udp_channel::EncryptedUdpChannel;
