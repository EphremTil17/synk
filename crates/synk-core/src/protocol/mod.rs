//! Compact versioned binary wire protocol for Synk.
//!
//! - `input_packet`: fixed-size zero-allocation UDP packet carrying pointer motion, wheel and button state
//! - `control`: length-prefixed TCP frames for pairing, keys, clipboard, transfers and keepalive

mod chunk;
pub mod control;
pub mod input_packet;

pub const PROTOCOL_MAGIC: [u8; 2] = [0x53, 0x59]; // "SY"
pub const PROTOCOL_VERSION: u8 = 4;

/// Largest data slice of one `TransferChunk`: the whole frame (header, ids, length, data) fits one
/// 16 KiB TLS record.
pub const TRANSFER_CHUNK_BYTES: usize = 16 * 1024 - 64;

pub use chunk::ChunkData;
pub use control::{
    decode_frame, encode_chunk_into, encode_frame, encode_into, AskAction, ClipboardTextFrame,
    ControlFrame, KeyEventFrame, TransferGroup, TransferKind, FEATURE_USER_INITIATED,
    MAX_APP_VERSION_BYTES, MAX_PEER_NAME_BYTES, MAX_RESULT_REASON_BYTES,
};
pub use input_packet::{InputState, INPUT_STATE_PLAIN_LEN, INPUT_STATE_WIRE_LEN, MODIFIER_CTRL};
