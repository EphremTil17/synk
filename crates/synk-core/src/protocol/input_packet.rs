use crate::crypto::udp_cipher::UDP_CRYPTO_OVERHEAD;
use crate::error::{SynkError, SynkResult};

/// Fixed plaintext size (18 bytes):
/// `[kind:1][flags:1][timestamp_us:8][dx:2][dy:2][scroll_x:2][scroll_y:2]`
pub const INPUT_DATAGRAM_PLAIN_LEN: usize = 18;

/// Total encrypted UDP datagram size on the wire (42 bytes).
pub const INPUT_DATAGRAM_WIRE_LEN: usize = INPUT_DATAGRAM_PLAIN_LEN + UDP_CRYPTO_OVERHEAD;

const KIND_POINTER_DELTA: u8 = 0x01;

/// Ultra-compact real-time pointer movement / scroll packet sent over encrypted UDP.
///
/// Designed for zero heap allocations on both Android JNI and Windows `SendInput` hot paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputDatagram {
    /// Sender monotonic timestamp in microseconds (used for latency/jitter telemetry).
    pub timestamp_us: u64,
    /// Relative horizontal pointer delta in pixels (scaled by sensitivity on host).
    pub dx: i16,
    /// Relative vertical pointer delta in pixels.
    pub dy: i16,
    /// Horizontal scroll delta (wheel units).
    pub scroll_x: i16,
    /// Vertical scroll delta (wheel units).
    pub scroll_y: i16,
    /// Optional bitflags (bit 0 = high-precision trackpad gesture).
    pub flags: u8,
}

impl InputDatagram {
    pub fn pointer_move(timestamp_us: u64, dx: i16, dy: i16) -> Self {
        Self {
            timestamp_us,
            dx,
            dy,
            scroll_x: 0,
            scroll_y: 0,
            flags: 0,
        }
    }

    pub fn scroll(timestamp_us: u64, scroll_x: i16, scroll_y: i16) -> Self {
        Self {
            timestamp_us,
            dx: 0,
            dy: 0,
            scroll_x,
            scroll_y,
            flags: 0,
        }
    }

    /// Encode directly into a fixed 18-byte stack array.
    pub fn to_bytes(&self) -> [u8; INPUT_DATAGRAM_PLAIN_LEN] {
        let mut buf = [0u8; INPUT_DATAGRAM_PLAIN_LEN];
        buf[0] = KIND_POINTER_DELTA;
        buf[1] = self.flags;
        buf[2..10].copy_from_slice(&self.timestamp_us.to_be_bytes());
        buf[10..12].copy_from_slice(&self.dx.to_be_bytes());
        buf[12..14].copy_from_slice(&self.dy.to_be_bytes());
        buf[14..16].copy_from_slice(&self.scroll_x.to_be_bytes());
        buf[16..18].copy_from_slice(&self.scroll_y.to_be_bytes());
        buf
    }

    /// Decode from an 18-byte decrypted payload slice.
    pub fn from_bytes(bytes: &[u8]) -> SynkResult<Self> {
        if bytes.len() != INPUT_DATAGRAM_PLAIN_LEN {
            return Err(SynkError::Protocol(format!(
                "expected {INPUT_DATAGRAM_PLAIN_LEN}-byte input datagram, got {}",
                bytes.len()
            )));
        }
        if bytes[0] != KIND_POINTER_DELTA {
            return Err(SynkError::Protocol(format!(
                "unknown input datagram kind: 0x{:02x}",
                bytes[0]
            )));
        }

        Ok(Self {
            flags: bytes[1],
            timestamp_us: u64::from_be_bytes(bytes[2..10].try_into().unwrap()),
            dx: i16::from_be_bytes(bytes[10..12].try_into().unwrap()),
            dy: i16::from_be_bytes(bytes[12..14].try_into().unwrap()),
            scroll_x: i16::from_be_bytes(bytes[14..16].try_into().unwrap()),
            scroll_y: i16::from_be_bytes(bytes[16..18].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_input_datagram() {
        let original = InputDatagram {
            timestamp_us: 123_456_789,
            dx: -42,
            dy: 17,
            scroll_x: 0,
            scroll_y: -120,
            flags: 1,
        };
        let bytes = original.to_bytes();
        let decoded = InputDatagram::from_bytes(&bytes).expect("decode datagram");
        assert_eq!(original, decoded);
    }
}
