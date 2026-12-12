//! Cryptography branch: device identity, TOFU mTLS 1.3, SAS pairing codes and the UDP input AEAD.
//!
//! Every primitive comes from `ring`, which rustls already links.

pub mod identity;
pub mod sas;
pub mod tls;
pub mod udp_cipher;

use ring::digest::{self, SHA256};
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
    fn sha256_known_vector() {
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(hex::encode(sha256(b"abc")), expected);
    }

    #[test]
    fn random_bytes_are_not_constant() {
        assert_ne!(random_bytes::<32>(), random_bytes::<32>());
        assert_ne!(random_bytes::<16>(), [0u8; 16]);
    }
}
