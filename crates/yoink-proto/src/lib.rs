//! Wire types, framing, versioning and protocol limits for Yoink.
//! Pure serialisation logic: this crate performs no I/O and depends on no
//! other Yoink crate. It must never allocate before checking a length
//! against the protocol limits (invariant I8).
//!
//! A frame is a 4-byte big-endian payload length followed by a postcard
//! payload. [`PairMessage`] is only valid on ALPN `yoink-pair/1` and
//! [`ControlMessage`] only on `yoink/1`. Decoded messages are checked
//! against the limits below and their names sanitised before use.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod frame;
pub mod ids;
pub mod messages;
pub mod sanitize;

pub use error::CodecError;
pub use frame::{
    check_frame_len, decode_control_frame, decode_control_payload, decode_pair_frame,
    decode_pair_payload, encode_control, encode_pair,
};
pub use ids::{Capabilities, CertFingerprint, DeviceId, ProtocolVersion, RoomId};
pub use messages::{
    ControlMessage, Hello, JoinDecision, PairMessage, PairOutcome, WireDeviceInfo, WireErrorCode,
    WireMember,
};
pub use sanitize::{
    DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, sanitize_name, sanitize_name_or_default,
};

/// Largest payload a control or pairing frame may carry (spec 3.6). The
/// length header is checked against it before the body is read.
pub const MAX_CONTROL_FRAME_BYTES: usize = 64 * 1024;

/// Longest device or room name, in characters: room for any real computer
/// name while still fitting on one line of the UI.
pub const MAX_NAME_CHARS: usize = 64;

/// Most socket addresses one roster member may advertise: one per network
/// interface and address family, with room to spare.
pub const MAX_MEMBER_ADDRS: usize = 16;

/// Most devices in one room, host included (owner decision, spec 1.8).
pub const MAX_ROOM_DEVICES: usize = 5;

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-proto";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
