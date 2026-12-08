use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use rand::RngCore;

use crate::error::{SynkError, SynkResult};

/// Overhead added to every encrypted UDP packet:
/// 8-byte monotonic sequence number + 16-byte Poly1305 authentication tag.
pub const UDP_CRYPTO_OVERHEAD: usize = 8 + 16;

/// Ephemeral 256-bit ChaCha20-Poly1305 session key + 32-bit random nonce prefix.
///
/// Negotiated inside the authenticated mTLS 1.3 control channel on each session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpSessionKey {
    pub key: [u8; 32],
    pub nonce_prefix: [u8; 4],
}

impl UdpSessionKey {
    /// Generate a fresh random session key for a new connection.
    pub fn generate() -> Self {
        let mut key = [0u8; 32];
        let mut nonce_prefix = [0u8; 4];
        let mut rng = rand::thread_rng();
        rng.fill_bytes(&mut key);
        rng.fill_bytes(&mut nonce_prefix);
        Self { key, nonce_prefix }
    }
}

/// Zero-allocation ChaCha20-Poly1305 encryptor/decryptor for high-rate UDP input packets.
pub struct UdpCipher {
    cipher: ChaCha20Poly1305,
    nonce_prefix: [u8; 4],
}

impl UdpCipher {
    pub fn new(session: &UdpSessionKey) -> Self {
        let key = Key::from_slice(&session.key);
        Self {
            cipher: ChaCha20Poly1305::new(key),
            nonce_prefix: session.nonce_prefix,
        }
    }

    /// Encrypt `plaintext` in place into `out_buf` with layout:
    /// `[seq: u64 BE][ciphertext][tag: 16 bytes]`.
    ///
    /// Returns the total byte length written into `out_buf`.
    pub fn seal_into(
        &self,
        seq: u64,
        plaintext: &[u8],
        out_buf: &mut [u8],
    ) -> SynkResult<usize> {
        let total_len = plaintext.len() + UDP_CRYPTO_OVERHEAD;
        if out_buf.len() < total_len {
            return Err(SynkError::Crypto("UDP seal output buffer too small".to_string()));
        }

        let seq_bytes = seq.to_be_bytes();
        out_buf[0..8].copy_from_slice(&seq_bytes);

        let payload_end = 8 + plaintext.len();
        out_buf[8..payload_end].copy_from_slice(plaintext);

        let nonce = self.make_nonce(seq);
        let tag = self
            .cipher
            .encrypt_in_place_detached(&nonce, &seq_bytes, &mut out_buf[8..payload_end])
            .map_err(|_| SynkError::Crypto("ChaCha20-Poly1305 encryption failed".to_string()))?;

        out_buf[payload_end..total_len].copy_from_slice(tag.as_slice());
        Ok(total_len)
    }

    /// Decrypt and authenticate a UDP datagram into `out_plaintext`, enforcing replay protection.
    ///
    /// Returns `(seq, plaintext_len)`.
    pub fn open_into(
        &self,
        datagram: &[u8],
        replay: &mut ReplayWindow,
        out_plaintext: &mut [u8],
    ) -> SynkResult<(u64, usize)> {
        if datagram.len() < UDP_CRYPTO_OVERHEAD {
            return Err(SynkError::Crypto("UDP datagram shorter than crypto overhead".to_string()));
        }

        let seq_bytes: [u8; 8] = datagram[0..8]
            .try_into()
            .map_err(|_| SynkError::Crypto("missing UDP sequence number".to_string()))?;
        let seq = u64::from_be_bytes(seq_bytes);

        // Fast pre-check before touching crypto or advancing the replay window.
        if !replay.would_accept(seq) {
            return Err(SynkError::Crypto(format!(
                "dropped stale or replayed UDP packet seq={seq}"
            )));
        }

        let payload_len = datagram.len() - UDP_CRYPTO_OVERHEAD;
        if out_plaintext.len() < payload_len {
            return Err(SynkError::Crypto(
                "UDP open plaintext buffer too small".to_string(),
            ));
        }

        let tag_start = 8 + payload_len;
        out_plaintext[0..payload_len].copy_from_slice(&datagram[8..tag_start]);
        let tag = Tag::from_slice(&datagram[tag_start..]);

        let nonce = self.make_nonce(seq);
        self.cipher
            .decrypt_in_place_detached(&nonce, &seq_bytes, &mut out_plaintext[0..payload_len], tag)
            .map_err(|_| SynkError::Crypto("UDP packet authentication failed".to_string()))?;

        // Only advance the replay window AFTER authentication succeeds.
        replay.mark_accepted(seq);
        Ok((seq, payload_len))
    }

    fn make_nonce(&self, seq: u64) -> Nonce {
        let mut raw = [0u8; 12];
        raw[0..4].copy_from_slice(&self.nonce_prefix);
        raw[4..12].copy_from_slice(&seq.to_be_bytes());
        *Nonce::from_slice(&raw)
    }
}

/// 64-packet sliding-window replay guard (RFC 6479 style) for UDP datagrams.
#[derive(Debug, Default, Clone)]
pub struct ReplayWindow {
    highest_seq: u64,
    bitmap: u64,
    initialized: bool,
}

impl ReplayWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check whether `seq` is fresh without mutating state.
    pub fn would_accept(&self, seq: u64) -> bool {
        if !self.initialized {
            return true;
        }
        if seq > self.highest_seq {
            return true;
        }
        let diff = self.highest_seq - seq;
        if diff >= 64 {
            return false;
        }
        (self.bitmap & (1u64 << diff)) == 0
    }

    /// Record an authenticated sequence number in the sliding window.
    pub fn mark_accepted(&mut self, seq: u64) {
        if !self.initialized {
            self.highest_seq = seq;
            self.bitmap = 1;
            self.initialized = true;
            return;
        }

        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            if shift >= 64 {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_seq = seq;
        } else {
            let diff = self.highest_seq - seq;
            if diff < 64 {
                self.bitmap |= 1u64 << diff;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_and_reject_replay_or_tamper() {
        let session = UdpSessionKey::generate();
        let cipher = UdpCipher::new(&session);
        let mut replay = ReplayWindow::new();

        let plaintext = b"hello-mouse-delta";
        let mut wire = [0u8; 64];
        let wire_len = cipher
            .seal_into(1, plaintext, &mut wire)
            .expect("seal packet");

        let mut decoded = [0u8; 64];
        let (seq, len) = cipher
            .open_into(&wire[..wire_len], &mut replay, &mut decoded)
            .expect("open packet");
        assert_eq!(seq, 1);
        assert_eq!(&decoded[..len], plaintext);

        // Replaying packet #1 must fail.
        assert!(cipher
            .open_into(&wire[..wire_len], &mut replay, &mut decoded)
            .is_err());

        // Tampering with packet #2 must fail and NOT advance replay window.
        let wire_len2 = cipher
            .seal_into(2, plaintext, &mut wire)
            .expect("seal packet 2");
        let mut tampered = wire;
        tampered[10] ^= 0xFF;
        assert!(cipher
            .open_into(&tampered[..wire_len2], &mut replay, &mut decoded)
            .is_err());

        // Genuine packet #2 must still succeed after tampered copy failed.
        let (seq2, _) = cipher
            .open_into(&wire[..wire_len2], &mut replay, &mut decoded)
            .expect("genuine packet 2 succeeds");
        assert_eq!(seq2, 2);
    }
}
