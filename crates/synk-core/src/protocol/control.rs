use crate::error::{SynkError, SynkResult};
use crate::sanitize::MAX_CLIPBOARD_TEXT_BYTES;

use super::{PROTOCOL_MAGIC, PROTOCOL_VERSION, TRANSFER_CHUNK_BYTES};

pub(crate) const HEADER_LEN: usize = 8; // [magic:2][version:1][kind:1][payload_len:4]

/// Longest `TransferResult::reason`, in bytes.
pub const MAX_RESULT_REASON_BYTES: usize = 256;

const KIND_HELLO: u8 = 1;
const KIND_PAIR_CONFIRM: u8 = 2;
const KIND_PAIR_COMMIT: u8 = 3;
const KIND_PAIR_NONCE: u8 = 4;
const KIND_PAIR_REVEAL: u8 = 5;
const KIND_KEY_EVENT: u8 = 6;
const KIND_CLIPBOARD_TEXT: u8 = 7;
const KIND_TRANSFER_OFFER: u8 = 8;
const KIND_TRANSFER_CHUNK: u8 = 9;
const KIND_TRANSFER_COMPLETE: u8 = 10;
const KIND_TRANSFER_RESULT: u8 = 11;
const KIND_TRANSFER_CANCEL: u8 = 12;
const KIND_PING: u8 = 13;
const KIND_PONG: u8 = 14;

const SMALL_FRAME_MAX: usize = 4 * 1024;
const KEY_EVENT_MAX: usize = 16 * 1024;
const CLIPBOARD_TEXT_MAX: usize = MAX_CLIPBOARD_TEXT_BYTES + 64;
const TRANSFER_CHUNK_MAX: usize = TRANSFER_CHUNK_BYTES + 64;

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
    /// Excluded from clipboard history and cloud sync, and auto-cleared after the configured delay
    /// (one-time codes and password-manager copies).
    pub sensitive: bool,
}

/// What a transfer carries; decides which size limit and destination the receiver applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    File = 1,
    ClipboardImage = 2,
}

/// All reliable messages sent over the mTLS 1.3 TCP control channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFrame {
    Hello {
        device_id: String,
        device_name: String,
        udp_port: u16,
        /// True when the sender already trusts the receiver's certificate fingerprint.
        knows_peer: bool,
    },
    PairConfirm {
        accepted: bool,
    },
    PairCommit {
        commitment: [u8; 32],
    },
    PairNonce {
        nonce: [u8; 32],
    },
    PairReveal {
        nonce: [u8; 32],
    },
    KeyEvent(KeyEventFrame),
    ClipboardText(ClipboardTextFrame),
    TransferOffer {
        transfer_id: u64,
        kind: TransferKind,
        name: String,
        total_bytes: u64,
    },
    TransferChunk {
        transfer_id: u64,
        offset: u64,
        data: Vec<u8>,
    },
    TransferComplete {
        transfer_id: u64,
        sha256: [u8; 32],
    },
    TransferResult {
        transfer_id: u64,
        ok: bool,
        reason: String,
    },
    TransferCancel {
        transfer_id: u64,
    },
    Ping {
        timestamp_us: u64,
    },
    Pong {
        timestamp_us: u64,
    },
}

impl ControlFrame {
    /// A `TransferResult` whose reason is cut to `MAX_RESULT_REASON_BYTES` at a character boundary.
    pub fn transfer_result(transfer_id: u64, ok: bool, reason: &str) -> Self {
        let mut end = reason.len().min(MAX_RESULT_REASON_BYTES);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        Self::TransferResult {
            transfer_id,
            ok,
            reason: reason[..end].to_owned(),
        }
    }

    /// Short frame name for logs and errors; never includes payload contents.
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "Hello",
            Self::PairConfirm { .. } => "PairConfirm",
            Self::PairCommit { .. } => "PairCommit",
            Self::PairNonce { .. } => "PairNonce",
            Self::PairReveal { .. } => "PairReveal",
            Self::KeyEvent(_) => "KeyEvent",
            Self::ClipboardText(_) => "ClipboardText",
            Self::TransferOffer { .. } => "TransferOffer",
            Self::TransferChunk { .. } => "TransferChunk",
            Self::TransferComplete { .. } => "TransferComplete",
            Self::TransferResult { .. } => "TransferResult",
            Self::TransferCancel { .. } => "TransferCancel",
            Self::Ping { .. } => "Ping",
            Self::Pong { .. } => "Pong",
        }
    }
}

/// True for the only frame kinds a peer may send before the handshake has completed. Decided from
/// the header alone, before any payload is buffered; the one list of pre-authentication kinds.
pub(crate) const fn kind_allowed_before_auth(kind: u8) -> bool {
    matches!(
        kind,
        KIND_HELLO | KIND_PAIR_CONFIRM | KIND_PAIR_COMMIT | KIND_PAIR_NONCE | KIND_PAIR_REVEAL
    )
}

/// Largest payload a frame of this kind may carry; `None` for an unknown kind.
const fn max_payload(kind: u8) -> Option<usize> {
    match kind {
        KIND_HELLO
        | KIND_PAIR_CONFIRM
        | KIND_PAIR_COMMIT
        | KIND_PAIR_NONCE
        | KIND_PAIR_REVEAL
        | KIND_TRANSFER_OFFER
        | KIND_TRANSFER_COMPLETE
        | KIND_TRANSFER_RESULT
        | KIND_TRANSFER_CANCEL
        | KIND_PING
        | KIND_PONG => Some(SMALL_FRAME_MAX),
        KIND_KEY_EVENT => Some(KEY_EVENT_MAX),
        KIND_CLIPBOARD_TEXT => Some(CLIPBOARD_TEXT_MAX),
        KIND_TRANSFER_CHUNK => Some(TRANSFER_CHUNK_MAX),
        _ => None,
    }
}

/// Validate an 8-byte header and return `(kind, payload_len)`. Everything a receiver needs to decide
/// whether to buffer the payload is checked here, so nothing is allocated for a bad header.
pub(crate) fn parse_header(header: &[u8]) -> SynkResult<(u8, usize)> {
    debug_assert!(header.len() >= HEADER_LEN);
    if header[0..2] != PROTOCOL_MAGIC {
        return Err(SynkError::Protocol("invalid protocol magic bytes".into()));
    }
    if header[2] != PROTOCOL_VERSION {
        return Err(SynkError::ProtocolVersion(header[2]));
    }
    let kind = header[3];
    let max = max_payload(kind)
        .ok_or_else(|| SynkError::Protocol(format!("unknown control frame kind {kind}")))?;
    let len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > max {
        return Err(SynkError::Protocol(format!(
            "frame kind {kind} payload {len} exceeds limit {max}"
        )));
    }
    Ok((kind, len))
}

fn begin_frame(buf: &mut Vec<u8>, kind: u8) {
    buf.clear();
    buf.extend_from_slice(&PROTOCOL_MAGIC);
    buf.push(PROTOCOL_VERSION);
    buf.push(kind);
    buf.extend_from_slice(&[0; 4]);
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the payload is checked against the kind's limit, which is far below u32::MAX"
)]
fn finish_frame(buf: &mut [u8], kind: u8) -> SynkResult<()> {
    let payload = buf.len() - HEADER_LEN;
    let max = max_payload(kind)
        .ok_or_else(|| SynkError::Protocol(format!("unknown control frame kind {kind}")))?;
    if payload > max {
        return Err(SynkError::Protocol(format!(
            "frame kind {kind} payload {payload} exceeds limit {max}"
        )));
    }
    buf[4..HEADER_LEN].copy_from_slice(&(payload as u32).to_be_bytes());
    Ok(())
}

/// Encode `frame` into `buf` (cleared first) as `[magic:2][version:1][kind:1][len:4][payload]`.
///
/// The header is written in place, so the frame is built once. A frame whose payload exceeds its
/// kind's limit is a local error; nothing is partially valid in `buf` afterwards.
pub fn encode_into(buf: &mut Vec<u8>, frame: &ControlFrame) -> SynkResult<()> {
    let kind = match frame {
        ControlFrame::Hello {
            device_id,
            device_name,
            udp_port,
            knows_peer,
        } => {
            begin_frame(buf, KIND_HELLO);
            write_str(buf, device_id)?;
            write_str(buf, device_name)?;
            buf.extend_from_slice(&udp_port.to_be_bytes());
            buf.push(u8::from(*knows_peer));
            KIND_HELLO
        }
        ControlFrame::PairConfirm { accepted } => {
            begin_frame(buf, KIND_PAIR_CONFIRM);
            buf.push(u8::from(*accepted));
            KIND_PAIR_CONFIRM
        }
        ControlFrame::PairCommit { commitment } => {
            begin_frame(buf, KIND_PAIR_COMMIT);
            buf.extend_from_slice(commitment);
            KIND_PAIR_COMMIT
        }
        ControlFrame::PairNonce { nonce } => {
            begin_frame(buf, KIND_PAIR_NONCE);
            buf.extend_from_slice(nonce);
            KIND_PAIR_NONCE
        }
        ControlFrame::PairReveal { nonce } => {
            begin_frame(buf, KIND_PAIR_REVEAL);
            buf.extend_from_slice(nonce);
            KIND_PAIR_REVEAL
        }
        ControlFrame::KeyEvent(ev) => {
            begin_frame(buf, KIND_KEY_EVENT);
            write_str(buf, &ev.text)?;
            buf.extend_from_slice(&ev.virtual_key.to_be_bytes());
            buf.push(u8::from(ev.is_down));
            KIND_KEY_EVENT
        }
        ControlFrame::ClipboardText(clip) => {
            begin_frame(buf, KIND_CLIPBOARD_TEXT);
            write_bytes(buf, clip.text.as_bytes());
            buf.push(u8::from(clip.sensitive));
            KIND_CLIPBOARD_TEXT
        }
        ControlFrame::TransferOffer {
            transfer_id,
            kind,
            name,
            total_bytes,
        } => {
            begin_frame(buf, KIND_TRANSFER_OFFER);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.push(*kind as u8);
            write_str(buf, name)?;
            buf.extend_from_slice(&total_bytes.to_be_bytes());
            KIND_TRANSFER_OFFER
        }
        ControlFrame::TransferChunk {
            transfer_id,
            offset,
            data,
        } => return encode_chunk_into(buf, *transfer_id, *offset, data),
        ControlFrame::TransferComplete {
            transfer_id,
            sha256,
        } => {
            begin_frame(buf, KIND_TRANSFER_COMPLETE);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.extend_from_slice(sha256);
            KIND_TRANSFER_COMPLETE
        }
        ControlFrame::TransferResult {
            transfer_id,
            ok,
            reason,
        } => {
            if reason.len() > MAX_RESULT_REASON_BYTES {
                return Err(SynkError::Protocol(
                    "transfer result reason too long".into(),
                ));
            }
            begin_frame(buf, KIND_TRANSFER_RESULT);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.push(u8::from(*ok));
            write_str(buf, reason)?;
            KIND_TRANSFER_RESULT
        }
        ControlFrame::TransferCancel { transfer_id } => {
            begin_frame(buf, KIND_TRANSFER_CANCEL);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            KIND_TRANSFER_CANCEL
        }
        ControlFrame::Ping { timestamp_us } => {
            begin_frame(buf, KIND_PING);
            buf.extend_from_slice(&timestamp_us.to_be_bytes());
            KIND_PING
        }
        ControlFrame::Pong { timestamp_us } => {
            begin_frame(buf, KIND_PONG);
            buf.extend_from_slice(&timestamp_us.to_be_bytes());
            KIND_PONG
        }
    };
    finish_frame(buf, kind)
}

/// Encode a `TransferChunk` straight from `data` into `buf` (cleared first), without building a
/// `ControlFrame` that owns a copy.
pub fn encode_chunk_into(
    buf: &mut Vec<u8>,
    transfer_id: u64,
    offset: u64,
    data: &[u8],
) -> SynkResult<()> {
    if data.len() > TRANSFER_CHUNK_BYTES {
        return Err(SynkError::Protocol(format!(
            "transfer chunk of {} bytes exceeds {TRANSFER_CHUNK_BYTES}",
            data.len()
        )));
    }
    buf.clear();
    buf.reserve(HEADER_LEN + 20 + data.len());
    begin_frame(buf, KIND_TRANSFER_CHUNK);
    buf.extend_from_slice(&transfer_id.to_be_bytes());
    buf.extend_from_slice(&offset.to_be_bytes());
    write_bytes(buf, data);
    finish_frame(buf, KIND_TRANSFER_CHUNK)
}

/// Encode a `ControlFrame` into a fresh buffer.
pub fn encode_frame(frame: &ControlFrame) -> SynkResult<Vec<u8>> {
    let mut buf = Vec::new();
    encode_into(&mut buf, frame)?;
    Ok(buf)
}

/// Decode a single complete frame from a byte slice.
pub fn decode_frame(bytes: &[u8]) -> SynkResult<ControlFrame> {
    if bytes.len() < HEADER_LEN {
        return Err(SynkError::Protocol(
            "control frame shorter than header".to_string(),
        ));
    }
    let (kind, payload_len) = parse_header(bytes)?;
    if bytes.len() != HEADER_LEN + payload_len {
        return Err(SynkError::Protocol(format!(
            "frame length mismatch: header claims {payload_len}, slice has {}",
            bytes.len() - HEADER_LEN
        )));
    }
    decode_payload(kind, &bytes[HEADER_LEN..])
}

pub(crate) fn decode_payload(kind: u8, payload: &[u8]) -> SynkResult<ControlFrame> {
    let mut cursor = Cursor::new(payload);

    let frame = match kind {
        KIND_HELLO => ControlFrame::Hello {
            device_id: cursor.read_str()?,
            device_name: cursor.read_str()?,
            udp_port: cursor.read_u16()?,
            knows_peer: cursor.read_bool()?,
        },
        KIND_PAIR_CONFIRM => ControlFrame::PairConfirm {
            accepted: cursor.read_bool()?,
        },
        KIND_PAIR_COMMIT => ControlFrame::PairCommit {
            commitment: cursor.read_fixed()?,
        },
        KIND_PAIR_NONCE => ControlFrame::PairNonce {
            nonce: cursor.read_fixed()?,
        },
        KIND_PAIR_REVEAL => ControlFrame::PairReveal {
            nonce: cursor.read_fixed()?,
        },
        KIND_KEY_EVENT => ControlFrame::KeyEvent(KeyEventFrame {
            text: cursor.read_str()?,
            virtual_key: cursor.read_u16()?,
            is_down: cursor.read_bool()?,
        }),
        KIND_CLIPBOARD_TEXT => {
            let raw = cursor.read_bytes()?;
            let text = std::str::from_utf8(raw)
                .map_err(|_| SynkError::Protocol("clipboard text is not valid UTF-8".to_string()))?
                .to_owned();
            ControlFrame::ClipboardText(ClipboardTextFrame {
                text,
                sensitive: cursor.read_bool()?,
            })
        }
        KIND_TRANSFER_OFFER => ControlFrame::TransferOffer {
            transfer_id: cursor.read_u64()?,
            kind: match cursor.read_u8()? {
                1 => TransferKind::File,
                2 => TransferKind::ClipboardImage,
                other => {
                    return Err(SynkError::Protocol(format!(
                        "unknown transfer kind {other}"
                    )))
                }
            },
            name: cursor.read_str()?,
            total_bytes: cursor.read_u64()?,
        },
        KIND_TRANSFER_CHUNK => ControlFrame::TransferChunk {
            transfer_id: cursor.read_u64()?,
            offset: cursor.read_u64()?,
            data: cursor.read_bytes()?.to_vec(),
        },
        KIND_TRANSFER_COMPLETE => ControlFrame::TransferComplete {
            transfer_id: cursor.read_u64()?,
            sha256: cursor.read_fixed()?,
        },
        KIND_TRANSFER_RESULT => {
            let transfer_id = cursor.read_u64()?;
            let ok = cursor.read_bool()?;
            let reason = cursor.read_str()?;
            if reason.len() > MAX_RESULT_REASON_BYTES {
                return Err(SynkError::Protocol(
                    "transfer result reason too long".into(),
                ));
            }
            ControlFrame::TransferResult {
                transfer_id,
                ok,
                reason,
            }
        }
        KIND_TRANSFER_CANCEL => ControlFrame::TransferCancel {
            transfer_id: cursor.read_u64()?,
        },
        KIND_PING => ControlFrame::Ping {
            timestamp_us: cursor.read_u64()?,
        },
        KIND_PONG => ControlFrame::Pong {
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
    let len = u16::try_from(bytes.len())
        .map_err(|_| SynkError::Protocol("string field exceeds u16 length".to_string()))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

/// Callers bound `data` by the frame kind's limit, which is far below `u32::MAX`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "callers bound `data` by the frame kind's limit, which is far below u32::MAX"
)]
fn write_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    const fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> SynkResult<&'a [u8]> {
        if self.remaining() < len {
            return Err(SynkError::Protocol(
                "unexpected EOF in control frame".to_string(),
            ));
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
        Ok(u16::from_be_bytes(self.read_fixed()?))
    }

    fn read_u32(&mut self) -> SynkResult<u32> {
        Ok(u32::from_be_bytes(self.read_fixed()?))
    }

    fn read_u64(&mut self) -> SynkResult<u64> {
        Ok(u64::from_be_bytes(self.read_fixed()?))
    }

    fn read_fixed<const N: usize>(&mut self) -> SynkResult<[u8; N]> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn read_str(&mut self) -> SynkResult<String> {
        let len = self.read_u16()? as usize;
        std::str::from_utf8(self.take(len)?)
            .map(str::to_owned)
            .map_err(|_| SynkError::Protocol("string field is not valid UTF-8".to_string()))
    }

    fn read_bytes(&mut self) -> SynkResult<&'a [u8]> {
        let len = self.read_u32()? as usize;
        self.take(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frames() -> Vec<ControlFrame> {
        vec![
            ControlFrame::Hello {
                device_id: "pixel10".to_string(),
                device_name: "Pixel 10 Pro XL".to_string(),
                udp_port: 41722,
                knows_peer: true,
            },
            ControlFrame::PairConfirm { accepted: false },
            ControlFrame::PairCommit {
                commitment: [0x11; 32],
            },
            ControlFrame::PairNonce { nonce: [0x22; 32] },
            ControlFrame::PairReveal { nonce: [0x33; 32] },
            ControlFrame::KeyEvent(KeyEventFrame {
                text: "héllo".to_string(),
                virtual_key: 0x08,
                is_down: true,
            }),
            ControlFrame::ClipboardText(ClipboardTextFrame {
                text: "482910".to_string(),
                sensitive: true,
            }),
            ControlFrame::TransferOffer {
                transfer_id: 99,
                kind: TransferKind::ClipboardImage,
                name: "photo.jpg".to_string(),
                total_bytes: 1_048_576,
            },
            ControlFrame::TransferChunk {
                transfer_id: 99,
                offset: 16_320,
                data: vec![7; 1000],
            },
            ControlFrame::TransferComplete {
                transfer_id: 99,
                sha256: [0xAB; 32],
            },
            ControlFrame::TransferResult {
                transfer_id: 99,
                ok: false,
                reason: "disk full".to_string(),
            },
            ControlFrame::TransferCancel { transfer_id: 99 },
            ControlFrame::Ping { timestamp_us: 5 },
            ControlFrame::Pong { timestamp_us: 6 },
        ]
    }

    #[test]
    fn roundtrip_every_frame_kind() {
        let mut buf = Vec::new();
        for frame in sample_frames() {
            encode_into(&mut buf, &frame).expect("encode frame");
            assert_eq!(decode_frame(&buf).expect("decode frame"), frame);
            assert_eq!(encode_frame(&frame).unwrap(), buf);
        }
    }

    #[test]
    fn chunk_encoder_matches_frame_encoder() {
        let data = vec![9u8; TRANSFER_CHUNK_BYTES];
        let mut direct = Vec::new();
        encode_chunk_into(&mut direct, 4, 32, &data).unwrap();
        let via_frame = encode_frame(&ControlFrame::TransferChunk {
            transfer_id: 4,
            offset: 32,
            data,
        })
        .unwrap();
        assert_eq!(direct, via_frame);
        assert!(encode_chunk_into(&mut direct, 4, 0, &[0; TRANSFER_CHUNK_BYTES + 1]).is_err());
    }

    #[test]
    fn only_handshake_kinds_are_allowed_before_auth() {
        for frame in sample_frames() {
            let expected = matches!(
                frame.kind_name(),
                "Hello" | "PairConfirm" | "PairCommit" | "PairNonce" | "PairReveal"
            );
            let kind = encode_frame(&frame).unwrap()[3];
            assert_eq!(
                kind_allowed_before_auth(kind),
                expected,
                "{}",
                frame.kind_name()
            );
        }
    }

    #[test]
    fn v1_header_is_a_clear_version_error() {
        let mut bytes = encode_frame(&ControlFrame::Ping { timestamp_us: 1 }).unwrap();
        bytes[2] = 1;
        assert!(matches!(
            decode_frame(&bytes),
            Err(SynkError::ProtocolVersion(1))
        ));
    }

    #[test]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the limits under test are well below u32::MAX"
    )]
    fn header_limits_are_per_kind_and_checked_before_the_payload_exists() {
        let header = |kind: u8, len: u32| {
            let mut h = vec![PROTOCOL_MAGIC[0], PROTOCOL_MAGIC[1], PROTOCOL_VERSION, kind];
            h.extend_from_slice(&len.to_be_bytes());
            h
        };
        assert!(parse_header(&header(KIND_HELLO, 4096)).is_ok());
        assert!(parse_header(&header(KIND_HELLO, 4097)).is_err());
        assert!(parse_header(&header(KIND_HELLO, u32::MAX)).is_err());
        assert!(parse_header(&header(KIND_KEY_EVENT, 16 * 1024 + 1)).is_err());
        assert!(parse_header(&header(KIND_TRANSFER_CHUNK, TRANSFER_CHUNK_MAX as u32)).is_ok());
        assert!(parse_header(&header(KIND_TRANSFER_CHUNK, TRANSFER_CHUNK_MAX as u32 + 1)).is_err());
        assert!(parse_header(&header(KIND_CLIPBOARD_TEXT, CLIPBOARD_TEXT_MAX as u32)).is_ok());
        assert!(parse_header(&header(0, 1)).is_err());
        assert!(parse_header(&header(15, 1)).is_err());
    }

    #[test]
    fn decoding_is_strict() {
        let mut ping = encode_frame(&ControlFrame::Ping { timestamp_us: 1 }).unwrap();
        ping.push(0);
        assert!(decode_frame(&ping).is_err(), "length mismatch");

        // Trailing byte accounted for by the header is still rejected.
        let mut padded = encode_frame(&ControlFrame::PairConfirm { accepted: true }).unwrap();
        padded.push(0);
        padded[7] += 1;
        assert!(decode_frame(&padded).is_err(), "trailing bytes");

        let mut bad_bool = encode_frame(&ControlFrame::PairConfirm { accepted: true }).unwrap();
        bad_bool[HEADER_LEN] = 2;
        assert!(decode_frame(&bad_bool).is_err(), "bad bool");

        let mut bad_kind = encode_frame(&ControlFrame::Ping { timestamp_us: 1 }).unwrap();
        bad_kind[3] = 200;
        assert!(decode_frame(&bad_kind).is_err(), "unknown kind");
    }

    #[test]
    fn oversized_local_frames_are_encode_errors() {
        let big = ControlFrame::KeyEvent(KeyEventFrame {
            text: "x".repeat(KEY_EVENT_MAX),
            virtual_key: 0,
            is_down: true,
        });
        assert!(encode_frame(&big).is_err());

        let long_reason = ControlFrame::TransferResult {
            transfer_id: 1,
            ok: false,
            reason: "r".repeat(MAX_RESULT_REASON_BYTES + 1),
        };
        assert!(encode_frame(&long_reason).is_err());
    }

    #[test]
    fn transfer_result_helper_truncates_on_a_char_boundary() {
        let reason = "é".repeat(200); // 400 bytes
        let ControlFrame::TransferResult { reason: cut, .. } =
            ControlFrame::transfer_result(1, false, &reason)
        else {
            unreachable!()
        };
        assert_eq!(cut.len(), 256);
        assert!(encode_frame(&ControlFrame::transfer_result(1, false, &reason)).is_ok());
    }

    #[test]
    fn decoder_survives_every_prefix_and_byte_flip_of_every_kind() {
        for frame in sample_frames() {
            let bytes = encode_frame(&frame).unwrap();
            for cut in 0..bytes.len() {
                assert!(decode_frame(&bytes[..cut]).is_err());
            }
            for i in 0..bytes.len() {
                let mut mutated = bytes.clone();
                mutated[i] ^= 0xFF;
                let _ = decode_frame(&mutated);
            }
        }
    }
}
