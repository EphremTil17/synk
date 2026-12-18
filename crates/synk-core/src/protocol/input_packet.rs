use crate::crypto::udp_cipher::UDP_CRYPTO_OVERHEAD;

/// Fixed plaintext size of an input-state record.
pub const INPUT_STATE_PLAIN_LEN: usize = 14;

/// Total encrypted UDP datagram size on the wire.
pub const INPUT_STATE_WIRE_LEN: usize = INPUT_STATE_PLAIN_LEN + UDP_CRYPTO_OVERHEAD;

const KIND_INPUT_STATE: u8 = 0x02;

/// `InputState::modifiers` bit: hold Ctrl for this packet's wheel (pinch to zoom).
pub const MODIFIER_CTRL: u8 = 1;

/// Phone -> host pointer state, sent over encrypted UDP. Plaintext layout (big-endian):
///
/// ```text
/// [0] kind = 0x02   [1] buttons (bit0 left, bit1 right, bit2 middle)   [2..5] press counts L/R/M
/// [5] modifiers (bit0 Ctrl with this packet's wheel)   [6..8] dx   [8..10] dy   [10..12] wheel_y
/// [12..14] wheel_x
/// ```
///
/// `dx`/`dy` are 1/8 dp, wheel values are Windows wheel units (120 per notch). `press` counts wrap and
/// let the host recover button edges that were lost with a dropped datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputState {
    pub buttons: u8,
    pub press: [u8; 3],
    /// `MODIFIER_CTRL` while a pinch turns the wheel into zoom; other bits are zero.
    pub modifiers: u8,
    pub dx: i16,
    pub dy: i16,
    pub wheel_y: i16,
    pub wheel_x: i16,
}

impl InputState {
    /// Encode into a fixed stack array.
    pub fn encode(&self) -> [u8; INPUT_STATE_PLAIN_LEN] {
        let mut buf = [0u8; INPUT_STATE_PLAIN_LEN];
        buf[0] = KIND_INPUT_STATE;
        buf[1] = self.buttons;
        buf[2..5].copy_from_slice(&self.press);
        buf[5] = self.modifiers;
        buf[6..8].copy_from_slice(&self.dx.to_be_bytes());
        buf[8..10].copy_from_slice(&self.dy.to_be_bytes());
        buf[10..12].copy_from_slice(&self.wheel_y.to_be_bytes());
        buf[12..14].copy_from_slice(&self.wheel_x.to_be_bytes());
        buf
    }

    /// Decode a decrypted record; `None` when the length or kind byte is wrong.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let b: &[u8; INPUT_STATE_PLAIN_LEN] = bytes.try_into().ok()?;
        if b[0] != KIND_INPUT_STATE {
            return None;
        }
        Some(Self {
            buttons: b[1],
            press: [b[2], b[3], b[4]],
            modifiers: b[5],
            dx: i16::from_be_bytes([b[6], b[7]]),
            dy: i16::from_be_bytes([b[8], b[9]]),
            wheel_y: i16::from_be_bytes([b[10], b[11]]),
            wheel_x: i16::from_be_bytes([b[12], b[13]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_extremes_and_every_button_and_press_combination() {
        for dx in [i16::MIN, -1, 0, 1, i16::MAX] {
            let state = InputState {
                buttons: 0b101,
                press: [255, 0, 128],
                modifiers: MODIFIER_CTRL,
                dx,
                dy: i16::MIN,
                wheel_y: i16::MAX,
                wheel_x: -120,
            };
            assert_eq!(InputState::decode(&state.encode()), Some(state));
        }
        for buttons in 0..8u8 {
            for press in [[0, 0, 0], [1, 2, 3], [255, 255, 255], [0, 255, 7]] {
                let state = InputState {
                    buttons,
                    press,
                    modifiers: buttons,
                    dx: 7,
                    dy: -7,
                    wheel_y: 0,
                    wheel_x: 0,
                };
                assert_eq!(InputState::decode(&state.encode()), Some(state));
            }
        }
    }

    #[test]
    fn layout_matches_the_contract() {
        let state = InputState {
            buttons: 3,
            press: [4, 5, 6],
            modifiers: MODIFIER_CTRL,
            dx: 0x0102,
            dy: -2,
            wheel_y: 0x0304,
            wheel_x: 0x0506,
        };
        assert_eq!(
            state.encode(),
            [0x02, 3, 4, 5, 6, 1, 0x01, 0x02, 0xFF, 0xFE, 0x03, 0x04, 0x05, 0x06]
        );
    }

    #[test]
    fn decode_keeps_modifiers_and_rejects_bad_kind_or_length() {
        let mut bytes = InputState::default().encode();
        bytes[5] = 0xAA;
        assert_eq!(
            InputState::decode(&bytes),
            Some(InputState {
                modifiers: 0xAA,
                ..InputState::default()
            })
        );
        bytes[0] = 0x01;
        assert_eq!(InputState::decode(&bytes), None);
        assert_eq!(InputState::decode(&bytes[..13]), None);
        assert_eq!(InputState::decode(&[0x02; 15]), None);
    }
}
