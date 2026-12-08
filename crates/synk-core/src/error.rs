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

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}
