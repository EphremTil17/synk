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

    #[error("protocol version {0} not supported; update Synk")]
    ProtocolVersion(u8),

    #[error("pairing was rejected")]
    PairingRejected,

    #[error("pairing failed: {0}")]
    PairingFailed(&'static str),

    /// The peer sent a TLS alert: it rejected us (we are not trusted there, or it is not in pairing mode).
    #[error("the peer rejected the TLS handshake (not trusted or not in pairing mode)")]
    HandshakeRejected,

    /// We rejected the peer's certificate: it is not the pinned one (the peer's identity changed, or
    /// it is a different device).
    #[error("the peer's certificate is not the trusted one (its identity changed, or it is another device)")]
    PeerMismatch,

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}
