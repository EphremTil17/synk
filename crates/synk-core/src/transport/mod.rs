//! Hybrid network transport branch:
//! - `tcp_channel`: mTLS 1.3 reliable channel (`TCP_NODELAY`, keepalive) for control, clipboard and transfers
//! - `udp_channel`: ChaCha20-Poly1305 encrypted low-latency channel (DSCP-marked) for pointer input

pub mod tcp_channel;
pub mod udp_channel;

pub use tcp_channel::{accept_mtls, connect_mtls, FrameReader, FrameWriter, MtlsPeerStream};
pub use udp_channel::{UdpInputReceiver, UdpInputSender, UdpOpener, UdpReject, UdpSendError};
