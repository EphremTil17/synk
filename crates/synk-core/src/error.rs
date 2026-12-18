use thiserror::Error;

/// Unified result alias used across every Synk crate.
pub type SynkResult<T> = Result<T, SynkError>;

/// Explicit, named errors returned by `synk-core`.
#[derive(Debug, Error)]
pub enum SynkError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("cryptographic error: {0}")]
    Crypto(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("sanitization rejected payload: {0}")]
    Sanitize(String),

    #[error("network transport error: {0}")]
    Transport(String),

    #[error("device not trusted or pairing required: {0}")]
    UntrustedPeer(String),

    #[error("timed out: {0}")]
    Timeout(&'static str),

    #[error("peer closed the connection")]
    PeerClosed,

    /// The peer speaks another protocol version (the one it sent). No compatibility layer exists:
    /// the message names both versions so the UI can say which device to update.
    #[error("{}", version_mismatch(*.0))]
    ProtocolVersion(u8),

    #[error("pairing was rejected")]
    PairingRejected,

    #[error("pairing failed: {0}")]
    PairingFailed(&'static str),

    /// The peer sent a TLS alert: it rejected us (we are not trusted there, or it is not in pairing mode).
    #[error("the peer rejected the TLS handshake (not trusted or not in pairing mode)")]
    HandshakeRejected,

    /// A pairing attempt was refused in TLS because the peer is not accepting new devices.
    #[error("the peer is not accepting new devices")]
    PairingClosed,

    /// We rejected the peer's certificate: it is not the pinned one (the peer's identity changed, or
    /// it is a different device).
    #[error("the peer's certificate is not the trusted one (its identity changed, or it is another device)")]
    PeerMismatch,

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    /// A refusal meant for the other device, shown there exactly as written ("Phone storage is
    /// full").
    #[error("{0}")]
    Refused(String),
}

fn version_mismatch(peer: u8) -> String {
    let ours = crate::protocol::PROTOCOL_VERSION;
    let older = if peer < ours {
        "the other device"
    } else {
        "this device"
    };
    format!(
        "the other device speaks Synk protocol version {peer} and this one version {ours}; update Synk on {older}"
    )
}
