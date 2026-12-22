use crate::error::{SynkError, SynkResult};
use crate::sanitize::MAX_CLIPBOARD_TEXT_BYTES;

use super::{ChunkData, PROTOCOL_MAGIC, PROTOCOL_VERSION, TRANSFER_CHUNK_BYTES};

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
const KIND_TRANSFER_STOP: u8 = 12;
const KIND_PING: u8 = 13;
const KIND_PONG: u8 = 14;
const KIND_TRANSFER_ACCEPT: u8 = 15;
const KIND_TRANSFER_ASK: u8 = 16;
const KIND_TRANSFER_CREDIT: u8 = 17;
const KIND_HOST_NOTICE: u8 = 18;
const KIND_HOST_BUSY: u8 = 19;
const KIND_NOTEPAD_TIP: u8 = 20;

/// `Hello.features` bit 0 (phone -> PC): the user explicitly started this connect (tap Connect),
/// so the PC may take over an active session with another phone instead of replying `HostBusy`.
pub const FEATURE_USER_INITIATED: u32 = 1 << 0;

const SMALL_FRAME_MAX: usize = 4 * 1024;
const KEY_EVENT_MAX: usize = 16 * 1024;
const CLIPBOARD_TEXT_MAX: usize = MAX_CLIPBOARD_TEXT_BYTES + 64;
const TRANSFER_CHUNK_MAX: usize = TRANSFER_CHUNK_BYTES + 64;
/// Largest payload of a frame kind this build does not know; after the handshake such a frame is
/// read and dropped, so a newer peer can add kinds without a version bump.
const UNKNOWN_FRAME_MAX: usize = 64 * 1024;

/// Longest `Hello::app_version`, in bytes.
pub const MAX_APP_VERSION_BYTES: usize = 32;
/// Longest `HostBusy::peer_name`, in bytes.
pub const MAX_PEER_NAME_BYTES: usize = 128;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferKind {
    File = 1,
    ClipboardImage = 2,
    /// A directory of a folder transfer (size 0, no data), so empty ones survive.
    Directory = 3,
}

/// What a receiver asks the sender to do with a stopped or failed transfer, and the sender's
/// answer when it cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskAction {
    /// Offer it again; it continues from what the receiver kept.
    Resume = 1,
    /// Offer it again after a failure.
    Retry = 2,
    /// End the job; the receiver has already dropped what it kept.
    Cancel = 3,
    /// The sender's answer: it no longer holds that job (the reason says why).
    Unavailable = 4,
}

/// The folder a member of a folder transfer belongs to; every member offer carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferGroup {
    /// Stable for this folder transfer across resumes and restarts; chosen by the sender.
    pub key: [u8; 16],
    /// The folder's own name (untrusted: the receiver sanitizes it).
    pub folder: String,
    /// Files in the whole folder transfer (directories not counted).
    pub files: u64,
    /// Bytes in the whole folder transfer.
    pub bytes: u64,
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
        /// The sender's app version ("0.5.0"), at most `MAX_APP_VERSION_BYTES`.
        app_version: String,
        /// Feature bits (bit 0 = `FEATURE_USER_INITIATED`).
        features: u32,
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
        /// A single image shared to Synk from another app: the receiver saves it like any file and
        /// also puts it on its clipboard. Every other file, image or not, is only saved.
        to_clipboard: bool,
        /// Stable for this file across resumes and restarts; chosen by the sender.
        file_key: [u8; 16],
        /// The file name, or for a folder member its `/`-separated path inside the folder.
        name: String,
        size: u64,
        /// Modified time in milliseconds since the Unix epoch; 0 when unknown.
        mtime_ms: u64,
        group: Option<TransferGroup>,
    },
    /// The receiver takes the offer. It already holds the first `resume_pieces` pieces, whose
    /// chaining values hash to `prefix_fingerprint` (0 pieces: start fresh).
    TransferAccept {
        transfer_id: u64,
        resume_pieces: u64,
        prefix_fingerprint: [u8; 32],
    },
    TransferChunk {
        transfer_id: u64,
        offset: u64,
        data: ChunkData,
    },
    TransferComplete {
        transfer_id: u64,
        /// BLAKE3 of the whole file.
        root: [u8; 32],
    },
    TransferResult {
        transfer_id: u64,
        ok: bool,
        reason: String,
    },
    /// The receiver asks the sender about a file it is no longer receiving (`key` is a
    /// `file_key`, or a group key with `whole_group`); the sender answers `Unavailable` with a
    /// reason when it cannot do it.
    TransferAsk {
        key: [u8; 16],
        whole_group: bool,
        action: AskAction,
        /// Empty except in an `Unavailable` answer.
        reason: String,
    },
    /// Either side ends a transfer; the receiver keeps its partial data for a later resume
    /// (pause) or discards it (cancel). No `TransferResult` follows.
    TransferStop {
        transfer_id: u64,
        keep_partial: bool,
    },
    /// The receiver has written the file up to `written` (an offset from the start of the file):
    /// the sender may send up to a window beyond it. `u64::MAX` answers a `TransferStop`: every
    /// chunk of that transfer sent before the stop has passed the receiver.
    TransferCredit {
        transfer_id: u64,
        written: u64,
    },
    Ping {
        timestamp_us: u64,
    },
    Pong {
        timestamp_us: u64,
    },
    /// PC -> phone: whether Windows lets the phone's input through, and whether the admin helper is on.
    HostNotice {
        /// 0 input reaches Windows, 1 an administrator window is in front, 2 a UAC prompt is up,
        /// 3 the PC is locked, 4 remote input is turned off on the PC. Sent as is; the phone reads
        /// values it does not know as 2.
        input_block: u8,
        helper_on: bool,
    },
    /// PC -> phone (after handshake, then the PC closes): another phone owns the PC, or took over.
    HostBusy {
        /// Name of the phone that owns the PC (sanitised, capped at `MAX_PEER_NAME_BYTES`).
        peer_name: String,
    },
    /// PC -> phone: whether the PC's notice about text garbled in Notepad is open. A session starts
    /// at false.
    NotepadTip {
        open: bool,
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
            Self::TransferAccept { .. } => "TransferAccept",
            Self::TransferChunk { .. } => "TransferChunk",
            Self::TransferComplete { .. } => "TransferComplete",
            Self::TransferResult { .. } => "TransferResult",
            Self::TransferStop { .. } => "TransferStop",
            Self::TransferAsk { .. } => "TransferAsk",
            Self::TransferCredit { .. } => "TransferCredit",
            Self::Ping { .. } => "Ping",
            Self::Pong { .. } => "Pong",
            Self::HostNotice { .. } => "HostNotice",
            Self::HostBusy { .. } => "HostBusy",
            Self::NotepadTip { .. } => "NotepadTip",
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

/// Largest payload a frame of this kind may carry; `None` for a kind this build does not know.
const fn max_payload(kind: u8) -> Option<usize> {
    match kind {
        KIND_HELLO
        | KIND_PAIR_CONFIRM
        | KIND_PAIR_COMMIT
        | KIND_PAIR_NONCE
        | KIND_PAIR_REVEAL
        | KIND_TRANSFER_OFFER
        | KIND_TRANSFER_ACCEPT
        | KIND_TRANSFER_COMPLETE
        | KIND_TRANSFER_RESULT
        | KIND_TRANSFER_STOP
        | KIND_TRANSFER_ASK
        | KIND_TRANSFER_CREDIT
        | KIND_PING
        | KIND_PONG
        | KIND_HOST_NOTICE
        | KIND_HOST_BUSY
        | KIND_NOTEPAD_TIP => Some(SMALL_FRAME_MAX),
        KIND_KEY_EVENT => Some(KEY_EVENT_MAX),
        KIND_CLIPBOARD_TEXT => Some(CLIPBOARD_TEXT_MAX),
        KIND_TRANSFER_CHUNK => Some(TRANSFER_CHUNK_MAX),
        _ => None,
    }
}

/// True for the frame kinds this build decodes; the reader skips the others after the handshake.
pub(crate) const fn is_known_kind(kind: u8) -> bool {
    max_payload(kind).is_some()
}

/// The 8 bytes a host answers a first frame of another protocol version with: a `Hello` header of
/// its own version and no payload, so the peer's decoder names the mismatch instead of seeing the
/// connection close.
pub(crate) const fn version_answer() -> [u8; HEADER_LEN] {
    [
        PROTOCOL_MAGIC[0],
        PROTOCOL_MAGIC[1],
        PROTOCOL_VERSION,
        KIND_HELLO,
        0,
        0,
        0,
        0,
    ]
}

/// Validate an 8-byte header and return `(kind, payload_len)`. Everything a receiver needs to decide
/// whether to buffer the payload is checked here, so nothing is allocated for a bad header. A kind
/// this build does not know may carry up to `UNKNOWN_FRAME_MAX`; whether it is legal at all is the
/// reader's call.
pub(crate) fn parse_header(header: &[u8]) -> SynkResult<(u8, usize)> {
    debug_assert!(header.len() >= HEADER_LEN);
    if header[0..2] != PROTOCOL_MAGIC {
        return Err(SynkError::Protocol("invalid protocol magic bytes".into()));
    }
    if header[2] != PROTOCOL_VERSION {
        return Err(SynkError::ProtocolVersion(header[2]));
    }
    let kind = header[3];
    let max = max_payload(kind).unwrap_or(UNKNOWN_FRAME_MAX);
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
            app_version,
            features,
        } => {
            if app_version.len() > MAX_APP_VERSION_BYTES {
                return Err(SynkError::Protocol("app version too long".into()));
            }
            begin_frame(buf, KIND_HELLO);
            write_str(buf, device_id)?;
            write_str(buf, device_name)?;
            buf.extend_from_slice(&udp_port.to_be_bytes());
            buf.push(u8::from(*knows_peer));
            write_str(buf, app_version)?;
            buf.extend_from_slice(&features.to_be_bytes());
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
            to_clipboard,
            file_key,
            name,
            size,
            mtime_ms,
            group,
        } => {
            begin_frame(buf, KIND_TRANSFER_OFFER);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.push(*kind as u8);
            buf.push(u8::from(*to_clipboard));
            buf.extend_from_slice(file_key);
            write_str(buf, name)?;
            buf.extend_from_slice(&size.to_be_bytes());
            buf.extend_from_slice(&mtime_ms.to_be_bytes());
            match group {
                None => buf.push(0),
                Some(group) => {
                    buf.push(1);
                    buf.extend_from_slice(&group.key);
                    write_str(buf, &group.folder)?;
                    buf.extend_from_slice(&group.files.to_be_bytes());
                    buf.extend_from_slice(&group.bytes.to_be_bytes());
                }
            }
            KIND_TRANSFER_OFFER
        }
        ControlFrame::TransferAccept {
            transfer_id,
            resume_pieces,
            prefix_fingerprint,
        } => {
            begin_frame(buf, KIND_TRANSFER_ACCEPT);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.extend_from_slice(&resume_pieces.to_be_bytes());
            buf.extend_from_slice(prefix_fingerprint);
            KIND_TRANSFER_ACCEPT
        }
        ControlFrame::TransferChunk {
            transfer_id,
            offset,
            data,
        } => return encode_chunk_into(buf, *transfer_id, *offset, data),
        ControlFrame::TransferComplete { transfer_id, root } => {
            begin_frame(buf, KIND_TRANSFER_COMPLETE);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.extend_from_slice(root);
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
        ControlFrame::TransferStop {
            transfer_id,
            keep_partial,
        } => {
            begin_frame(buf, KIND_TRANSFER_STOP);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.push(u8::from(*keep_partial));
            KIND_TRANSFER_STOP
        }
        ControlFrame::TransferCredit {
            transfer_id,
            written,
        } => {
            begin_frame(buf, KIND_TRANSFER_CREDIT);
            buf.extend_from_slice(&transfer_id.to_be_bytes());
            buf.extend_from_slice(&written.to_be_bytes());
            KIND_TRANSFER_CREDIT
        }
        ControlFrame::TransferAsk {
            key,
            whole_group,
            action,
            reason,
        } => {
            if reason.len() > MAX_RESULT_REASON_BYTES {
                return Err(SynkError::Protocol("transfer ask reason too long".into()));
            }
            begin_frame(buf, KIND_TRANSFER_ASK);
            buf.extend_from_slice(key);
            buf.push(u8::from(*whole_group));
            buf.push(*action as u8);
            write_str(buf, reason)?;
            KIND_TRANSFER_ASK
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
        ControlFrame::HostNotice {
            input_block,
            helper_on,
        } => {
            begin_frame(buf, KIND_HOST_NOTICE);
            buf.push(*input_block);
            buf.push(u8::from(*helper_on));
            KIND_HOST_NOTICE
        }
        ControlFrame::HostBusy { peer_name } => {
            begin_frame(buf, KIND_HOST_BUSY);
            write_str(buf, peer_name)?;
            KIND_HOST_BUSY
        }
        ControlFrame::NotepadTip { open } => {
            begin_frame(buf, KIND_NOTEPAD_TIP);
            buf.push(u8::from(*open));
            KIND_NOTEPAD_TIP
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

/// Strip control and bidi-override characters from untrusted peer text and cap it at `max_bytes`
/// on a UTF-8 character boundary.
fn sanitize_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

/// Decode the payload of a known kind. Bytes after the fields this build knows are ignored, so a
/// newer peer can append fields without a version bump.
pub(crate) fn decode_payload(kind: u8, payload: &[u8]) -> SynkResult<ControlFrame> {
    let mut cursor = Cursor::new(payload);
    Ok(match kind {
        KIND_HELLO => {
            let device_id = cursor.read_str()?;
            let device_name = cursor.read_str()?;
            let udp_port = cursor.read_u16()?;
            let knows_peer = cursor.read_bool()?;
            let app_version = sanitize_text(&cursor.read_str()?, MAX_APP_VERSION_BYTES);
            ControlFrame::Hello {
                device_id,
                device_name,
                udp_port,
                knows_peer,
                app_version,
                features: cursor.read_u32()?,
            }
        }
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
                3 => TransferKind::Directory,
                other => {
                    return Err(SynkError::Protocol(format!(
                        "unknown transfer kind {other}"
                    )))
                }
            },
            to_clipboard: cursor.read_bool()?,
            file_key: cursor.read_fixed()?,
            name: cursor.read_str()?,
            size: cursor.read_u64()?,
            mtime_ms: cursor.read_u64()?,
            group: if cursor.read_bool()? {
                Some(TransferGroup {
                    key: cursor.read_fixed()?,
                    folder: cursor.read_str()?,
                    files: cursor.read_u64()?,
                    bytes: cursor.read_u64()?,
                })
            } else {
                None
            },
        },
        KIND_TRANSFER_ACCEPT => ControlFrame::TransferAccept {
            transfer_id: cursor.read_u64()?,
            resume_pieces: cursor.read_u64()?,
            prefix_fingerprint: cursor.read_fixed()?,
        },
        KIND_TRANSFER_CHUNK => ControlFrame::TransferChunk {
            transfer_id: cursor.read_u64()?,
            offset: cursor.read_u64()?,
            data: ChunkData::copy_from(cursor.read_bytes()?),
        },
        KIND_TRANSFER_COMPLETE => ControlFrame::TransferComplete {
            transfer_id: cursor.read_u64()?,
            root: cursor.read_fixed()?,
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
        KIND_TRANSFER_STOP => ControlFrame::TransferStop {
            transfer_id: cursor.read_u64()?,
            keep_partial: cursor.read_bool()?,
        },
        KIND_TRANSFER_CREDIT => ControlFrame::TransferCredit {
            transfer_id: cursor.read_u64()?,
            written: cursor.read_u64()?,
        },
        KIND_TRANSFER_ASK => {
            let key = cursor.read_fixed()?;
            let whole_group = cursor.read_bool()?;
            let action = match cursor.read_u8()? {
                1 => AskAction::Resume,
                2 => AskAction::Retry,
                3 => AskAction::Cancel,
                4 => AskAction::Unavailable,
                other => return Err(SynkError::Protocol(format!("unknown transfer ask {other}"))),
            };
            let reason = cursor.read_str()?;
            if reason.len() > MAX_RESULT_REASON_BYTES {
                return Err(SynkError::Protocol("transfer ask reason too long".into()));
            }
            ControlFrame::TransferAsk {
                key,
                whole_group,
                action,
                reason,
            }
        }
        KIND_PING => ControlFrame::Ping {
            timestamp_us: cursor.read_u64()?,
        },
        KIND_PONG => ControlFrame::Pong {
            timestamp_us: cursor.read_u64()?,
        },
        KIND_HOST_NOTICE => ControlFrame::HostNotice {
            input_block: cursor.read_u8()?,
            helper_on: cursor.read_bool()?,
        },
        KIND_HOST_BUSY => ControlFrame::HostBusy {
            peer_name: sanitize_text(&cursor.read_str()?, MAX_PEER_NAME_BYTES),
        },
        KIND_NOTEPAD_TIP => ControlFrame::NotepadTip {
            open: cursor.read_bool()?,
        },
        other => {
            return Err(SynkError::Protocol(format!(
                "unknown control frame kind {other}"
            )))
        }
    })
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
                app_version: "0.5.0".to_string(),
                features: 0x8000_0001,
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
                to_clipboard: false,
                file_key: [0x44; 16],
                name: "photo.jpg".to_string(),
                size: 1_048_576,
                mtime_ms: 1_765_400_000_000,
                group: None,
            },
            ControlFrame::TransferOffer {
                transfer_id: 101,
                kind: TransferKind::File,
                to_clipboard: true,
                file_key: [0x48; 16],
                name: "PXL_20261211.jpg".to_string(),
                size: 4_200_000,
                mtime_ms: 1_765_400_000_000,
                group: None,
            },
            ControlFrame::TransferOffer {
                transfer_id: 100,
                kind: TransferKind::Directory,
                to_clipboard: false,
                file_key: [0x45; 16],
                name: "Holiday/day 1".to_string(),
                size: 0,
                mtime_ms: 0,
                group: Some(TransferGroup {
                    key: [0x46; 16],
                    folder: "Holiday".to_string(),
                    files: 124,
                    bytes: 3_435_973_836,
                }),
            },
            ControlFrame::TransferAccept {
                transfer_id: 99,
                resume_pieces: 4,
                prefix_fingerprint: [0x47; 32],
            },
            ControlFrame::TransferChunk {
                transfer_id: 99,
                offset: 16_320,
                data: vec![7; 1000].into(),
            },
            ControlFrame::TransferComplete {
                transfer_id: 99,
                root: [0xAB; 32],
            },
            ControlFrame::TransferResult {
                transfer_id: 99,
                ok: false,
                reason: "disk full".to_string(),
            },
            ControlFrame::TransferStop {
                transfer_id: 99,
                keep_partial: true,
            },
            ControlFrame::TransferCredit {
                transfer_id: 99,
                written: 9 << 20,
            },
            ControlFrame::TransferAsk {
                key: [0x48; 16],
                whole_group: true,
                action: AskAction::Resume,
                reason: String::new(),
            },
            ControlFrame::TransferAsk {
                key: [0x49; 16],
                whole_group: false,
                action: AskAction::Unavailable,
                reason: "the PC no longer has this file".into(),
            },
            ControlFrame::Ping { timestamp_us: 5 },
            ControlFrame::Pong { timestamp_us: 6 },
            ControlFrame::HostNotice {
                input_block: 3,
                helper_on: true,
            },
            ControlFrame::NotepadTip { open: true },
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
            data: data.into(),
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
    fn an_older_header_is_a_clear_version_error_naming_both_versions() {
        let mut bytes = encode_frame(&ControlFrame::Ping { timestamp_us: 1 }).unwrap();
        bytes[2] = 3;
        let err = decode_frame(&bytes).unwrap_err();
        assert!(matches!(err, SynkError::ProtocolVersion(3)));
        let text = err.to_string();
        assert!(
            text.contains("version 3") && text.contains("version 4"),
            "{text}"
        );
    }

    /// A 0.4.0 phone's first frame, recorded from the v3 encoder: `Hello{device_id: "phone-1",
    /// device_name: "Pixel", udp_port: 41722, knows_peer: false}`.
    const V3_HELLO: [u8; 27] = [
        0x53, 0x59, 0x03, 0x01, 0x00, 0x00, 0x00, 0x13, 0x00, 0x07, b'p', b'h', b'o', b'n', b'e',
        b'-', b'1', 0x00, 0x05, b'P', b'i', b'x', b'e', b'l', 0xA2, 0xFA, 0x00,
    ];

    #[test]
    fn a_recorded_v3_hello_is_a_version_error_naming_version_3() {
        assert!(matches!(
            decode_frame(&V3_HELLO),
            Err(SynkError::ProtocolVersion(3))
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
        assert!(parse_header(&header(KIND_TRANSFER_ACCEPT, 4096)).is_ok());
        assert!(parse_header(&header(KIND_TRANSFER_ASK, 4096)).is_ok());
        assert!(parse_header(&header(KIND_TRANSFER_CREDIT, 4096)).is_ok());
        assert!(parse_header(&header(KIND_HOST_NOTICE, 4096)).is_ok());
        assert!(parse_header(&header(KIND_HOST_BUSY, 4096)).is_ok());
        // A kind this build does not know may carry up to 64 KiB, and no more.
        for kind in [0, 21, 200, 255] {
            assert_eq!(
                parse_header(&header(kind, UNKNOWN_FRAME_MAX as u32)).unwrap(),
                (kind, UNKNOWN_FRAME_MAX)
            );
            assert!(parse_header(&header(kind, UNKNOWN_FRAME_MAX as u32 + 1)).is_err());
        }
    }

    #[test]
    fn decoding_is_strict_about_what_it_knows() {
        let mut ping = encode_frame(&ControlFrame::Ping { timestamp_us: 1 }).unwrap();
        ping.push(0);
        assert!(decode_frame(&ping).is_err(), "length mismatch");

        let mut bad_bool = encode_frame(&ControlFrame::PairConfirm { accepted: true }).unwrap();
        bad_bool[HEADER_LEN] = 2;
        assert!(decode_frame(&bad_bool).is_err(), "bad bool");

        let mut bad_kind = encode_frame(&ControlFrame::Ping { timestamp_us: 1 }).unwrap();
        bad_kind[3] = 200;
        assert!(decode_frame(&bad_kind).is_err(), "unknown kind");
    }

    #[test]
    fn bytes_after_the_known_fields_of_every_kind_are_ignored() {
        for frame in sample_frames() {
            let mut bytes = encode_frame(&frame).unwrap();
            let extra = [0xEE_u8; 300];
            bytes.extend_from_slice(&extra);
            let len = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            bytes[4..HEADER_LEN].copy_from_slice(&(len + 300).to_be_bytes());
            if parse_header(&bytes).is_ok() {
                assert_eq!(
                    decode_frame(&bytes).unwrap(),
                    frame,
                    "{}",
                    frame.kind_name()
                );
            }
        }
    }

    #[test]
    fn hello_carries_the_app_version_and_features_at_its_end() {
        let hello = |app_version: String| ControlFrame::Hello {
            device_id: "p".into(),
            device_name: "P".into(),
            udp_port: 1,
            knows_peer: false,
            app_version,
            features: 0x0102_0304,
        };
        let bytes = encode_frame(&hello("0.5.0".into())).unwrap();
        assert!(bytes.ends_with(&[0, 5, b'0', b'.', b'5', b'.', b'0', 1, 2, 3, 4]));

        let long = "9".repeat(MAX_APP_VERSION_BYTES + 1);
        assert!(encode_frame(&hello(long.clone())).is_err());
        let mut payload = Vec::new();
        write_str(&mut payload, "p").unwrap();
        write_str(&mut payload, "P").unwrap();
        payload.extend_from_slice(&[0, 1, 0]);
        write_str(&mut payload, &long).unwrap();
        payload.extend_from_slice(&[0; 4]);
        let decoded = decode_payload(KIND_HELLO, &payload).unwrap();
        assert_eq!(
            decoded,
            ControlFrame::Hello {
                device_id: "p".into(),
                device_name: "P".into(),
                udp_port: 1,
                knows_peer: false,
                app_version: "9".repeat(MAX_APP_VERSION_BYTES),
                features: 0,
            },
            "decoder caps oversized peer app_version instead of rejecting"
        );
    }

    #[test]
    fn the_version_answer_is_a_bare_hello_header_of_this_version() {
        let answer = version_answer();
        assert_eq!(parse_header(&answer).unwrap(), (KIND_HELLO, 0));
        assert_eq!(answer[2], PROTOCOL_VERSION);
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

    #[test]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the payload lengths here are a few hundred bytes"
    )]
    fn transfer_payloads_with_lying_lengths_or_junk_are_refused() {
        let mut rng = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for kind in [
            KIND_TRANSFER_OFFER,
            KIND_TRANSFER_ACCEPT,
            KIND_TRANSFER_CHUNK,
            KIND_TRANSFER_COMPLETE,
            KIND_TRANSFER_RESULT,
            KIND_TRANSFER_STOP,
            KIND_TRANSFER_ASK,
            KIND_TRANSFER_CREDIT,
        ] {
            for _ in 0..2000 {
                let len = (next() % 300) as usize;
                let payload: Vec<u8> = (0..len).map(|_| next() as u8).collect();
                // Anything may come of random bytes except a panic, and what decodes re-encodes to
                // the bytes it was read from (anything after them is ignored).
                if let Ok(frame) = decode_payload(kind, &payload) {
                    let encoded = encode_frame(&frame).unwrap();
                    assert!(payload.starts_with(&encoded[HEADER_LEN..]));
                }
            }
        }
        // A chunk whose inner length claims more than the frame holds.
        let mut chunk = encode_frame(&ControlFrame::TransferChunk {
            transfer_id: 1,
            offset: 0,
            data: vec![1; 10].into(),
        })
        .unwrap();
        chunk[HEADER_LEN + 16..HEADER_LEN + 20].copy_from_slice(&11u32.to_be_bytes());
        assert!(decode_frame(&chunk).is_err());
        // An offer with a group flag that is neither 0 nor 1.
        let mut offer = encode_frame(&ControlFrame::TransferOffer {
            transfer_id: 1,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: [0; 16],
            name: "a".into(),
            size: 1,
            mtime_ms: 0,
            group: None,
        })
        .unwrap();
        *offer.last_mut().unwrap() = 2;
        assert!(decode_frame(&offer).is_err());
        // An offer with a clipboard mark that is neither 0 nor 1 (it follows the id and kind).
        *offer.last_mut().unwrap() = 0;
        assert!(decode_frame(&offer).is_ok());
        offer[HEADER_LEN + 9] = 2;
        assert!(decode_frame(&offer).is_err());
        let names: Vec<&str> = sample_frames()
            .iter()
            .map(ControlFrame::kind_name)
            .collect();
        assert!(names.contains(&"TransferAccept") && names.contains(&"TransferStop"));
    }

    #[test]
    fn host_busy_frame_kind_19_round_trips_sanitizes_and_is_post_auth_only() {
        assert!(!kind_allowed_before_auth(KIND_HOST_BUSY));
        let frame = ControlFrame::HostBusy {
            peer_name: "Pixel\x00\x1b[31m\n\u{202e} 9".into(),
        };
        let encoded = encode_frame(&frame).unwrap();
        assert_eq!(encoded[3], 19);
        assert_eq!(
            decode_frame(&encoded).unwrap(),
            ControlFrame::HostBusy {
                peer_name: "Pixel[31m 9".into(),
            }
        );
        let long = ControlFrame::HostBusy {
            peer_name: "a".repeat(300),
        };
        let decoded = decode_frame(&encode_frame(&long).unwrap()).unwrap();
        let ControlFrame::HostBusy { peer_name } = decoded else {
            panic!("expected HostBusy");
        };
        assert_eq!(peer_name.len(), MAX_PEER_NAME_BYTES);
    }
}
