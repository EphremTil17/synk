//! Compact versioned binary wire protocol for Synk.
//!
//! - `input_packet`: fixed-size zero-allocation UDP packets for mouse deltas & scroll
//! - `control`: length-prefixed TCP frames for pairing, clicks, keys, clipboard, and files

pub mod control;
pub mod input_packet;

pub const PROTOCOL_MAGIC: [u8; 2] = [0x53, 0x59]; // "SY"
pub const PROTOCOL_VERSION: u8 = 1;

pub use control::{
    decode_frame, encode_frame, read_frame, write_frame, ClipboardImageFrame, ClipboardTextFrame,
    ControlFrame, FileChunkFrame, FileCompleteFrame, FileOfferFrame, KeyEventFrame,
    MouseButtonAction, MouseButtonFrame, MAX_CONTROL_FRAME_BYTES,
};
pub use input_packet::{InputDatagram, INPUT_DATAGRAM_PLAIN_LEN, INPUT_DATAGRAM_WIRE_LEN};
