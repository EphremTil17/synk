//! ChaCha20-Poly1305 for the phone -> host UDP input datagram.
//!
//! Wire: `[seq: u64 BE][ciphertext][tag: 16]`. The nonce is `[direction, 0, 0, 0] ++ seq_be` and the
//! sequence bytes are also the AAD. Sealing and opening never touch the heap, including on rejection.

use std::fmt;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

use crate::protocol::input_packet::{InputState, INPUT_STATE_PLAIN_LEN, INPUT_STATE_WIRE_LEN};

/// Bytes the AEAD adds around the plaintext: 8-byte sequence number + 16-byte Poly1305 tag.
pub const UDP_CRYPTO_OVERHEAD: usize = SEQ_LEN + TAG_LEN;

/// Nonce direction byte for datagrams sent phone -> host. A host -> phone stream must use `0x02`.
pub const DIRECTION_PHONE_TO_HOST: u8 = 0x01;

const SEQ_LEN: usize = 8;
const TAG_LEN: usize = 16;

fn nonce_for(direction: u8, seq_be: [u8; SEQ_LEN]) -> Nonce {
    let mut raw = [0u8; 12];
    raw[0] = direction;
    raw[4..].copy_from_slice(&seq_be);
    Nonce::assume_unique_for_key(raw)
}

#[expect(
    clippy::expect_used,
    reason = "ChaCha20-Poly1305 takes exactly the 32 bytes the array type guarantees"
)]
fn aead_key(key: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, key).expect("ChaCha20-Poly1305 takes a 32-byte key"),
    )
}

/// Why `UdpOpener::open` refused a datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpReject {
    /// Not exactly `INPUT_STATE_WIRE_LEN` bytes; rejected before any crypto.
    Length,
    /// Sequence number already seen or older than the replay window.
    Replay,
    /// The authentication tag did not verify.
    Auth,
    /// Authenticated, but the plaintext is not an input-state record.
    Kind,
}

impl fmt::Display for UdpReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Length => "datagram has the wrong length",
            Self::Replay => "stale or replayed datagram",
            Self::Auth => "datagram failed authentication",
            Self::Kind => "datagram is not an input state",
        })
    }
}

impl std::error::Error for UdpReject {}

/// Encrypts input states under one key for one direction.
pub(crate) struct UdpSealer {
    key: LessSafeKey,
    direction: u8,
}

impl UdpSealer {
    pub(crate) fn new(key: &[u8; 32], direction: u8) -> Self {
        Self {
            key: aead_key(key),
            direction,
        }
    }

    /// Encrypt `state` with sequence number `seq` into a complete wire datagram.
    #[expect(
        clippy::expect_used,
        reason = "sealing a fixed 14-byte buffer with a tag-sized slot cannot fail"
    )]
    pub(crate) fn seal(&self, seq: u64, state: &InputState) -> [u8; INPUT_STATE_WIRE_LEN] {
        let seq_be = seq.to_be_bytes();
        let mut wire = [0u8; INPUT_STATE_WIRE_LEN];
        wire[..SEQ_LEN].copy_from_slice(&seq_be);
        let payload_end = SEQ_LEN + INPUT_STATE_PLAIN_LEN;
        wire[SEQ_LEN..payload_end].copy_from_slice(&state.encode());
        let tag = self
            .key
            .seal_in_place_separate_tag(
                nonce_for(self.direction, seq_be),
                Aad::from(seq_be),
                &mut wire[SEQ_LEN..payload_end],
            )
            .expect("sealing a fixed 14-byte buffer cannot fail");
        wire[payload_end..].copy_from_slice(tag.as_ref());
        wire
    }
}

/// Host-side decryptor for one session: the session key plus its replay window.
pub struct UdpOpener {
    key: LessSafeKey,
    replay: ReplayWindow,
}

impl UdpOpener {
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            key: aead_key(key),
            replay: ReplayWindow::new(),
        }
    }

    /// Authenticate and decode one datagram.
    ///
    /// Checks the exact length, then the replay window, then the AEAD (in place on a stack copy), and
    /// only advances the window once everything verified, so a forged packet can never burn a sequence
    /// number.
    pub fn open(&mut self, wire: &[u8]) -> Result<(u64, InputState), UdpReject> {
        if wire.len() != INPUT_STATE_WIRE_LEN {
            return Err(UdpReject::Length);
        }
        let (seq_bytes, sealed) = wire.split_at(SEQ_LEN);
        let seq_be: [u8; SEQ_LEN] = seq_bytes.try_into().map_err(|_| UdpReject::Length)?;
        let seq = u64::from_be_bytes(seq_be);
        if !self.replay.would_accept(seq) {
            return Err(UdpReject::Replay);
        }

        let mut buf = [0u8; INPUT_STATE_PLAIN_LEN + TAG_LEN];
        buf.copy_from_slice(sealed);
        let plain = self
            .key
            .open_in_place(
                nonce_for(DIRECTION_PHONE_TO_HOST, seq_be),
                Aad::from(seq_be),
                &mut buf,
            )
            .map_err(|_| UdpReject::Auth)?;
        let state = InputState::decode(plain).ok_or(UdpReject::Kind)?;

        self.replay.mark_accepted(seq);
        Ok((seq, state))
    }
}

/// 64-packet sliding-window replay guard (RFC 6479 style).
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
    pub const fn would_accept(&self, seq: u64) -> bool {
        if !self.initialized || seq > self.highest_seq {
            return true;
        }
        let diff = self.highest_seq - seq;
        diff < 64 && (self.bitmap & (1u64 << diff)) == 0
    }

    /// Record an authenticated sequence number in the sliding window.
    pub const fn mark_accepted(&mut self, seq: u64) {
        if !self.initialized {
            self.highest_seq = seq;
            self.bitmap = 1;
            self.initialized = true;
        } else if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            self.bitmap = if shift >= 64 {
                1
            } else {
                (self.bitmap << shift) | 1
            };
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
    use crate::crypto::random_bytes;

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the press counter wraps by design; only the low byte matters"
    )]
    fn state(n: i16) -> InputState {
        InputState {
            buttons: 1,
            press: [n as u8, 0, 0],
            modifiers: 0,
            dx: n,
            dy: -n,
            wheel_y: 120,
            wheel_x: -120,
        }
    }

    fn pair() -> ([u8; 32], UdpSealer, UdpOpener) {
        let key = random_bytes::<32>();
        (
            key,
            UdpSealer::new(&key, DIRECTION_PHONE_TO_HOST),
            UdpOpener::new(&key),
        )
    }

    #[test]
    fn seal_open_roundtrip_and_replay() {
        let (_, sealer, mut opener) = pair();
        let wire = sealer.seal(1, &state(5));
        assert_eq!(opener.open(&wire), Ok((1, state(5))));
        assert_eq!(opener.open(&wire), Err(UdpReject::Replay));
    }

    #[test]
    fn wrong_key_is_rejected() {
        let (_, sealer, _) = pair();
        let mut other = UdpOpener::new(&random_bytes::<32>());
        assert_eq!(other.open(&sealer.seal(1, &state(1))), Err(UdpReject::Auth));
    }

    #[test]
    fn every_single_byte_flip_is_rejected_without_advancing_the_window() {
        let (_, sealer, mut opener) = pair();
        let wire = sealer.seal(7, &state(3));
        for i in 0..INPUT_STATE_WIRE_LEN {
            let mut bad = wire;
            bad[i] ^= 0x01;
            assert!(opener.open(&bad).is_err(), "flip at byte {i} was accepted");
        }
        assert_eq!(opener.open(&wire), Ok((7, state(3))));
    }

    #[test]
    fn wrong_lengths_fail_as_length_errors() {
        let (_, sealer, mut opener) = pair();
        let wire = sealer.seal(1, &state(1));
        let mut long = [0u8; INPUT_STATE_WIRE_LEN + 1];
        long[..INPUT_STATE_WIRE_LEN].copy_from_slice(&wire);
        assert_eq!(
            opener.open(&wire[..INPUT_STATE_WIRE_LEN - 1]),
            Err(UdpReject::Length)
        );
        assert_eq!(opener.open(&long), Err(UdpReject::Length));
        assert_eq!(opener.open(&[]), Err(UdpReject::Length));
        assert_eq!(opener.open(&wire), Ok((1, state(1))));
    }

    #[test]
    fn datagram_older_than_the_window_is_rejected() {
        let (_, sealer, mut opener) = pair();
        assert!(opener.open(&sealer.seal(1, &state(1))).is_ok());
        assert!(opener.open(&sealer.seal(100, &state(2))).is_ok());
        assert_eq!(
            opener.open(&sealer.seal(36, &state(3))),
            Err(UdpReject::Replay)
        );
        assert!(opener.open(&sealer.seal(37, &state(3))).is_ok());
    }

    #[test]
    fn reordered_packets_within_the_window_open_exactly_once() {
        let (_, sealer, mut opener) = pair();
        for seq in [3u64, 1, 5, 2, 4] {
            let wire = sealer.seal(seq, &state(i16::try_from(seq).unwrap()));
            assert_eq!(opener.open(&wire).map(|(s, _)| s), Ok(seq));
            assert_eq!(opener.open(&wire), Err(UdpReject::Replay));
        }
    }

    #[test]
    fn opposite_direction_does_not_open() {
        let key = random_bytes::<32>();
        let host_to_phone = UdpSealer::new(&key, 0x02);
        let mut opener = UdpOpener::new(&key);
        assert_eq!(
            opener.open(&host_to_phone.seal(1, &state(1))),
            Err(UdpReject::Auth)
        );
    }

    #[test]
    fn authentic_non_input_plaintext_is_a_kind_error() {
        let (key, _, mut opener) = pair();
        let mut wire = [0u8; INPUT_STATE_WIRE_LEN];
        wire[..SEQ_LEN].copy_from_slice(&1u64.to_be_bytes());
        wire[SEQ_LEN] = 0x01;
        let tag = aead_key(&key)
            .seal_in_place_separate_tag(
                nonce_for(DIRECTION_PHONE_TO_HOST, 1u64.to_be_bytes()),
                Aad::from(1u64.to_be_bytes()),
                &mut wire[SEQ_LEN..SEQ_LEN + INPUT_STATE_PLAIN_LEN],
            )
            .unwrap();
        wire[SEQ_LEN + INPUT_STATE_PLAIN_LEN..].copy_from_slice(tag.as_ref());
        assert_eq!(opener.open(&wire), Err(UdpReject::Kind));
    }

    #[test]
    fn window_semantics() {
        let mut w = ReplayWindow::new();
        assert!(w.would_accept(0));
        w.mark_accepted(64);
        assert!(w.would_accept(1));
        assert!(!w.would_accept(0));
        assert!(!w.would_accept(64));
        w.mark_accepted(1);
        assert!(!w.would_accept(1));
        w.mark_accepted(200);
        assert!(!w.would_accept(136));
        assert!(w.would_accept(137));
    }
}
