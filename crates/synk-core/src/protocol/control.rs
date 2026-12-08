use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::crypto::UdpSessionKey;
use crate::error::{SynkError, SynkResult};

use super::{PROTOCOL_MAGIC, PROTOCOL_VERSION};

/// Hard cap on any single control frame (32 MiB) to prevent memory exhaustion attacks.
pub const MAX_CONTROL_FRAME_BYTES: usize = 32 * 1024 * 1024;
const HEADER_LEN: usize = 8; // [magic:2][version:1][kind:1][payload_len:4]

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Hello = 1,
    PairConfirm = 2,
    UdpSessionKey = 3,
    MouseButton = 4,
    KeyEvent = 5,
    ClipboardText = 6,
    ClipboardImage = 7,
    FileOffer = 8,
    FileChunk = 9,
    FileComplete = 10,
    Ping = 11,
    Pong = 12,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButtonAction {
    LeftDown = 1,
    LeftUp = 2,
    RightDown = 3,
    RightUp = 4,
    MiddleDown = 5,
    MiddleUp = 6,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseButtonFrame {
    pub action: MouseButtonAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEventFrame {
    /// UTF-8 text snippet or single character (when typing from phone keyboard).
    pub text: String,
    /// Optional Win32 virtual-key code (e.g., Backspace=0x08, Enter=0x0D) when `text` is empty.
    pub virtual_key: u16,
    /// True for key down, false for key up (ignored for Unicode text bursts).
    pub is_down: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardTextFrame {
    pub text: String,
    /// Marks short verification codes so Windows excludes them from clipboard history & auto-clears.
    pub is_otp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImageFrame {
    /// Canonical MIME type after sanitization (e.g., "image/png").
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOfferFrame {
    pub transfer_id: u64,
    pub file_name: String,
    pub total_bytes: u64,
    pub sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChunkFrame {
    pub transfer_id: u64,
    pub offset: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCompleteFrame {
    pub transfer_id: u64,
    pub verified: bool,
}

/// All reliable messages sent over the mTLS 1.3 TCP control channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFrame {
    Hello {
        device_id: String,
        device_name: String,
        udp_port: u16,
    },
    PairConfirm {
        accepted: bool,
    },
    UdpSessionKey(UdpSessionKey),
    MouseButton(MouseButtonFrame),
    KeyEvent(KeyEventFrame),
    ClipboardText(ClipboardTextFrame),
    ClipboardImage(ClipboardImageFrame),
    FileOffer(FileOfferFrame),
    FileChunk(FileChunkFrame),
    FileComplete(FileCompleteFrame),
    Ping {
        timestamp_us: u64,
    },
    Pong {
        timestamp_us: u64,
    },
}

/// Encode a `ControlFrame` into `[magic:2][version:1][kind:1][len:4][payload]`.
pub fn encode_frame(frame: &ControlFrame) -> SynkResult<Vec<u8>> {
    let mut payload = Vec::new();
    let kind = match frame {
        ControlFrame::Hello {
            device_id,
            device_name,
            udp_port,
        } => {
            write_str(&mut payload, device_id)?;
            write_str(&mut payload, device_name)?;
            payload.extend_from_slice(&udp_port.to_be_bytes());
            FrameKind::Hello
        }
        ControlFrame::PairConfirm { accepted } => {
            payload.push(u8::from(*accepted));
            FrameKind::PairConfirm
        }
        ControlFrame::UdpSessionKey(session) => {
            payload.extend_from_slice(&session.key);
            payload.extend_from_slice(&session.nonce_prefix);
            FrameKind::UdpSessionKey
        }
        ControlFrame::MouseButton(btn) => {
            payload.push(btn.action as u8);
            FrameKind::MouseButton
        }
        ControlFrame::KeyEvent(ev) => {
            write_str(&mut payload, &ev.text)?;
            payload.extend_from_slice(&ev.virtual_key.to_be_bytes());
            payload.push(u8::from(ev.is_down));
            FrameKind::KeyEvent
        }
        ControlFrame::ClipboardText(clip) => {
            payload.push(u8::from(clip.is_otp));
            write_bytes(&mut payload, clip.text.as_bytes())?;
            FrameKind::ClipboardText
        }
        ControlFrame::ClipboardImage(img) => {
            write_str(&mut payload, &img.mime_type)?;
            write_bytes(&mut payload, &img.bytes)?;
            FrameKind::ClipboardImage
        }
        ControlFrame::FileOffer(offer) => {
            payload.extend_from_slice(&offer.transfer_id.to_be_bytes());
            write_str(&mut payload, &offer.file_name)?;
            payload.extend_from_slice(&offer.total_bytes.to_be_bytes());
            payload.extend_from_slice(&offer.sha256);
            FrameKind::FileOffer
        }
        ControlFrame::FileChunk(chunk) => {
            payload.extend_from_slice(&chunk.transfer_id.to_be_bytes());
            payload.extend_from_slice(&chunk.offset.to_be_bytes());
            write_bytes(&mut payload, &chunk.data)?;
            FrameKind::FileChunk
        }
        ControlFrame::FileComplete(done) => {
            payload.extend_from_slice(&done.transfer_id.to_be_bytes());
            payload.push(u8::from(done.verified));
            FrameKind::FileComplete
        }
        ControlFrame::Ping { timestamp_us } => {
            payload.extend_from_slice(&timestamp_us.to_be_bytes());
            FrameKind::Ping
        }
        ControlFrame::Pong { timestamp_us } => {
            payload.extend_from_slice(&timestamp_us.to_be_bytes());
            FrameKind::Pong
        }
    };

    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(SynkError::Protocol(format!(
            "frame payload {} exceeds limit {MAX_CONTROL_FRAME_BYTES}",
            payload.len()
        )));
    }

    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&PROTOCOL_MAGIC);
    out.push(PROTOCOL_VERSION);
    out.push(kind as u8);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a single complete frame from a byte slice.
pub fn decode_frame(bytes: &[u8]) -> SynkResult<ControlFrame> {
    if bytes.len() < HEADER_LEN {
        return Err(SynkError::Protocol("control frame shorter than header".to_string()));
    }
    if bytes[0..2] != PROTOCOL_MAGIC {
        return Err(SynkError::Protocol("invalid protocol magic bytes".to_string()));
    }
    if bytes[2] != PROTOCOL_VERSION {
        return Err(SynkError::Protocol(format!(
            "unsupported protocol version {}",
            bytes[2]
        )));
    }

    let kind_byte = bytes[3];
    let payload_len = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(SynkError::Protocol(format!(
            "frame payload {payload_len} exceeds limit"
        )));
    }
    if bytes.len() != HEADER_LEN + payload_len {
        return Err(SynkError::Protocol(format!(
            "frame length mismatch: header claims {payload_len}, slice has {}",
            bytes.len() - HEADER_LEN
        )));
    }

    decode_payload(kind_byte, &bytes[HEADER_LEN..])
}

/// Write a framed `ControlFrame` onto any async writer (e.g., TLS stream).
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ControlFrame,
) -> SynkResult<()> {
    let encoded = encode_frame(frame)?;
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a single framed `ControlFrame` from any async reader (e.g., TLS stream).
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> SynkResult<ControlFrame> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header).await?;

    if header[0..2] != PROTOCOL_MAGIC {
        return Err(SynkError::Protocol("invalid protocol magic bytes".to_string()));
    }
    if header[2] != PROTOCOL_VERSION {
        return Err(SynkError::Protocol(format!(
            "unsupported protocol version {}",
            header[2]
        )));
    }

    let kind_byte = header[3];
    let payload_len = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(SynkError::Protocol(format!(
            "frame payload {payload_len} exceeds limit"
        )));
    }

    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).await?;
    decode_payload(kind_byte, &payload)
}

fn decode_payload(kind_byte: u8, payload: &[u8]) -> SynkResult<ControlFrame> {
    let mut cursor = Cursor::new(payload);

    let frame = match kind_byte {
        1 => ControlFrame::Hello {
            device_id: cursor.read_str()?,
            device_name: cursor.read_str()?,
            udp_port: cursor.read_u16()?,
        },
        2 => ControlFrame::PairConfirm {
            accepted: cursor.read_bool()?,
        },
        3 => {
            let key = cursor.read_fixed::<32>()?;
            let nonce_prefix = cursor.read_fixed::<4>()?;
            ControlFrame::UdpSessionKey(UdpSessionKey { key, nonce_prefix })
        }
        4 => {
            let action = match cursor.read_u8()? {
                1 => MouseButtonAction::LeftDown,
                2 => MouseButtonAction::LeftUp,
                3 => MouseButtonAction::RightDown,
                4 => MouseButtonAction::RightUp,
                5 => MouseButtonAction::MiddleDown,
                6 => MouseButtonAction::MiddleUp,
                other => {
                    return Err(SynkError::Protocol(format!(
                        "unknown mouse button action {other}"
                    )))
                }
            };
            ControlFrame::MouseButton(MouseButtonFrame { action })
        }
        5 => ControlFrame::KeyEvent(KeyEventFrame {
            text: cursor.read_str()?,
            virtual_key: cursor.read_u16()?,
            is_down: cursor.read_bool()?,
        }),
        6 => {
            let is_otp = cursor.read_bool()?;
            let raw = cursor.read_bytes()?;
            let text = String::from_utf8(raw)
                .map_err(|_| SynkError::Protocol("clipboard text is not valid UTF-8".to_string()))?;
            ControlFrame::ClipboardText(ClipboardTextFrame { text, is_otp })
        }
        7 => ControlFrame::ClipboardImage(ClipboardImageFrame {
            mime_type: cursor.read_str()?,
            bytes: cursor.read_bytes()?,
        }),
        8 => ControlFrame::FileOffer(FileOfferFrame {
            transfer_id: cursor.read_u64()?,
            file_name: cursor.read_str()?,
            total_bytes: cursor.read_u64()?,
            sha256: cursor.read_fixed::<32>()?,
        }),
        9 => ControlFrame::FileChunk(FileChunkFrame {
            transfer_id: cursor.read_u64()?,
            offset: cursor.read_u64()?,
            data: cursor.read_bytes()?,
        }),
        10 => ControlFrame::FileComplete(FileCompleteFrame {
            transfer_id: cursor.read_u64()?,
            verified: cursor.read_bool()?,
        }),
        11 => ControlFrame::Ping {
            timestamp_us: cursor.read_u64()?,
        },
        12 => ControlFrame::Pong {
            timestamp_us: cursor.read_u64()?,
        },
        other => {
            return Err(SynkError::Protocol(format!(
                "unknown control frame kind {other}"
            )))
        }
    };

    if cursor.remaining() != 0 {
        return Err(SynkError::Protocol(format!(
            "unexpected {} trailing bytes in control frame",
            cursor.remaining()
        )));
    }

    Ok(frame)
}

fn write_str(out: &mut Vec<u8>, s: &str) -> SynkResult<()> {
    let bytes = s.as_bytes();
    if bytes.len() > u16::MAX as usize {
        return Err(SynkError::Protocol("string field exceeds u16 length".to_string()));
    }
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn write_bytes(out: &mut Vec<u8>, data: &[u8]) -> SynkResult<()> {
    if data.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(SynkError::Protocol("byte field exceeds max frame size".to_string()));
    }
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    Ok(())
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> SynkResult<&'a [u8]> {
        if self.remaining() < len {
            return Err(SynkError::Protocol("unexpected EOF in control frame".to_string()));
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_u8(&mut self) -> SynkResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_bool(&mut self) -> SynkResult<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(SynkError::Protocol(format!("invalid bool byte {other}"))),
        }
    }

    fn read_u16(&mut self) -> SynkResult<u16> {
        let bytes: [u8; 2] = self.take(2)?.try_into().unwrap();
        Ok(u16::from_be_bytes(bytes))
    }

    fn read_u32(&mut self) -> SynkResult<u32> {
        let bytes: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(u32::from_be_bytes(bytes))
    }

    fn read_u64(&mut self) -> SynkResult<u64> {
        let bytes: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(u64::from_be_bytes(bytes))
    }

    fn read_fixed<const N: usize>(&mut self) -> SynkResult<[u8; N]> {
        let slice = self.take(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_str(&mut self) -> SynkResult<String> {
        let len = self.read_u16()? as usize;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec())
            .map_err(|_| SynkError::Protocol("string field is not valid UTF-8".to_string()))
    }

    fn read_bytes(&mut self) -> SynkResult<Vec<u8>> {
        let len = self.read_u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_key_control_frames() {
        let frames = vec![
            ControlFrame::Hello {
                device_id: "pixel10".to_string(),
                device_name: "Pixel 10 Pro XL".to_string(),
                udp_port: 41722,
            },
            ControlFrame::UdpSessionKey(UdpSessionKey::generate()),
            ControlFrame::MouseButton(MouseButtonFrame {
                action: MouseButtonAction::LeftDown,
            }),
            ControlFrame::ClipboardText(ClipboardTextFrame {
                text: "482910".to_string(),
                is_otp: true,
            }),
            ControlFrame::FileOffer(FileOfferFrame {
                transfer_id: 99,
                file_name: "photo.jpg".to_string(),
                total_bytes: 1_048_576,
                sha256: [0xAB; 32],
            }),
        ];

        for frame in frames {
            let encoded = encode_frame(&frame).expect("encode frame");
            let decoded = decode_frame(&encoded).expect("decode frame");
            assert_eq!(frame, decoded);
        }
    }
}
