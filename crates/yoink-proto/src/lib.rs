//! Wire types, framing, versioning and protocol limits for Yoink.
//! Pure serialisation logic: this crate performs no I/O and depends on no
//! other Yoink crate. It must never allocate before checking a length
//! against the protocol limits (invariant I8).
//!
//! A frame is a 4-byte big-endian payload length followed by a postcard
//! payload. [`PairMessage`] is only valid on ALPN `yoink-pair/1`;
//! [`ControlMessage`] only on `yoink/1`, and [`InputMessage`] on the
//! input channel's stream of the same connection (motion travels as
//! unframed QUIC datagrams). Decoded messages are checked
//! against the limits below and their names sanitised before use.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod clipboard_wire;
pub mod error;
pub mod files_wire;
pub mod frame;
pub mod ids;
pub mod input_wire;
pub mod layout_wire;
pub mod messages;
pub mod sanitize;
pub mod window_wire;

pub use clipboard_wire::{
    ClipboardMessage, decode_clipboard_frame, decode_clipboard_payload, encode_clipboard,
};
pub use error::CodecError;
pub use files_wire::{
    FILE_BLOCK_BYTES, FileEntry, FileTrouble, MAX_FILE_ENTRIES, MAX_FILE_PATH_UTF16,
    MAX_TRANSFER_FRAME_BYTES, Manifest, TransferMessage, check_path, decode_transfer_frame,
    decode_transfer_payload, encode_transfer,
};
pub use frame::{
    check_frame_len, check_frame_len_within, decode_control_frame, decode_control_payload,
    decode_pair_frame, decode_pair_payload, encode_control, encode_pair,
};
pub use ids::{Capabilities, CertFingerprint, DeviceId, ProtocolVersion, RoomId};
pub use input_wire::{
    BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, BUTTON_X1, BUTTON_X2, Carried, DATAGRAM_TAG_MOTION,
    EnterAnswer, FaultKind, InputMessage, MAX_GRIP, MOD_LALT, MOD_LCTRL, MOD_LSHIFT, MOD_LWIN,
    MOD_RALT, MOD_RCTRL, MOD_RSHIFT, MOD_RWIN, MotionDatagram, Refusal, decode_input_frame,
    decode_input_payload, decode_motion, encode_input, encode_motion,
};
pub use layout_wire::{
    WireEdgeRef, WireLayout, WireLink, WireLinkDirection, WireMonitor, WirePosition, WireSide,
    WireSpan, check_layout, check_monitors,
};
pub use messages::{
    CLIPBOARD_OFFER_YOURS, ClipboardText, ControlMessage, Hello, JoinDecision, PairMessage,
    PairOutcome, WireCode, WireDeviceInfo, WireErrorCode, WireMember, WireRememberedDevice,
    WireSuccession,
};
pub use sanitize::{
    DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, sanitize_name, sanitize_name_or_default,
};
pub use window_wire::{
    CursorShape, MAX_TITLE_CHARS, MAX_WINDOW_FRAME_BYTES, PICTURE_PART_BYTES, WindowAccess,
    WindowEnd, WindowInput, WindowMessage, WindowUser, decode_window_frame, decode_window_payload,
    encode_window,
};

/// Largest payload a control or pairing frame may carry (spec 3.6). The
/// length header is checked against it before the body is read.
pub const MAX_CONTROL_FRAME_BYTES: usize = 64 * 1024;

/// Largest payload an input frame may carry, and the bound a motion
/// datagram is checked against (phase-3 plan §1.17). Input messages are
/// small fixed-size records; the tight bound keeps a misbehaving peer
/// from making us buffer large frames on the input stream.
pub const MAX_INPUT_FRAME_BYTES: usize = 1_024;

/// Largest text payload a `ClipboardOffer` may inline: text beyond
/// this is fetched over the clipboard channel on paste instead.
pub const CLIPBOARD_TEXT_INLINE_MAX: usize = 16 * 1024;

/// Most formats one `ClipboardOffer` may advertise.
pub const CLIPBOARD_OFFER_FORMATS_MAX: usize = 8;

/// The wire format id that stands for copied files in a `ClipboardOffer`
/// (phase 5). They have no payload: the list and the contents come over a
/// file-transfer channel, named by the offer's id. The size is that of all
/// files together, 0 while it is not known.
pub const CLIPBOARD_FILES: u8 = 7;

/// Largest payload the clipboard-fetch channel serves for one format:
/// the default sync cap (phase-4 plan P4-T2; the engine's setting may
/// tighten it, never loosen it past this).
pub const CLIPBOARD_FETCH_MAX: usize = 32 * 1024 * 1024;

/// Largest payload a clipboard-channel frame may carry: one
/// [`CLIPBOARD_FETCH_MAX`] blob plus postcard headroom.
pub const MAX_CLIPBOARD_FRAME_BYTES: usize = CLIPBOARD_FETCH_MAX + 1_024;

/// Longest device or room name, in characters: room for any real computer
/// name while still fitting on one line of the UI.
pub const MAX_NAME_CHARS: usize = 64;

/// Most socket addresses one roster member may advertise: one per network
/// interface and address family, with room to spare.
pub const MAX_MEMBER_ADDRS: usize = 16;

/// Most devices in one room, host included (owner decision, spec 1.8).
pub const MAX_ROOM_DEVICES: usize = 5;

/// Most succession candidates in a `RoomSuccession`: every device of a
/// full room except the host.
pub const MAX_SUCCESSION_CANDIDATES: usize = MAX_ROOM_DEVICES - 1;

/// Most remembered devices a `RoomSuccession` hands on to a successor.
pub const MAX_INHERITED_REMEMBERED: usize = 32;

/// Most monitors one device may report in a `DisplayReport`: beyond any
/// real display setup.
pub const MAX_MONITORS_PER_DEVICE: usize = 16;

/// Longest monitor id, in characters: a DISPLAYCONFIG monitor path is at
/// most 128 UTF-16 units, so this leaves room for future id forms.
pub const MAX_MONITOR_ID_CHARS: usize = 256;

/// Most edge links in one layout: every edge of every monitor of five
/// devices could be linked several times over.
pub const MAX_LINKS: usize = 64;

/// Lowest accepted monitor DPI scale percent (100 = 96 DPI).
pub const MIN_SCALE_PERCENT: u16 = 25;

/// Highest accepted monitor DPI scale percent.
pub const MAX_SCALE_PERCENT: u16 = 800;

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-proto";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
