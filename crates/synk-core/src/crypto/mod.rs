//! Cryptography branch: device identity, TOFU mTLS 1.3, SAS pairing codes and the UDP input AEAD.
//!
//! Every primitive comes from `ring`, which rustls already links.

pub mod identity;
pub mod sas;
pub mod tls;
pub mod udp_cipher;

use ring::digest::{self, Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};

pub use identity::DeviceIdentity;
pub use sas::{derive_pairing_code, sas_commitment};
pub use tls::{build_client_config, build_server_config, PeerTrustMode};
pub use udp_cipher::{ReplayWindow, UdpOpener, UdpReject};

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest::digest(&SHA256, data).as_ref());
    out
}

/// Incremental SHA-256 for streams that are never held in memory whole.
pub struct Sha256Stream(Context);

impl Sha256Stream {
    pub fn new() -> Self {
        Self(Context::new(&SHA256))
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finish(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(self.0.finish().as_ref());
        out
    }
}

impl Default for Sha256Stream {
    fn default() -> Self {
        Self::new()
    }
}

/// `N` bytes from the operating system's CSPRNG.
///
/// # Panics
/// Panics if the OS random source fails, which leaves no safe way to continue.
#[expect(
    clippy::expect_used,
    reason = "without the OS random source no key or nonce is safe to make"
)]
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    SystemRandom::new()
        .fill(&mut out)
        .expect("operating system random source failed");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector_and_stream_agree() {
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(hex::encode(sha256(b"abc")), expected);

        let mut stream = Sha256Stream::new();
        stream.update(b"a");
        stream.update(b"");
        stream.update(b"bc");
        assert_eq!(hex::encode(stream.finish()), expected);
    }

    #[test]
    fn random_bytes_are_not_constant() {
        assert_ne!(random_bytes::<32>(), random_bytes::<32>());
        assert_ne!(random_bytes::<16>(), [0u8; 16]);
    }
}
