//! Wire types for the clipboard-fetch channel (phase-4 plan P4-T2,
//! spec 3.6 channel table). Offers ride the control stream as
//! `ControlMessage` variants; when a session peer wants a format it
//! sends `ClipboardFetch`, and the offerer answers by opening this
//! short-lived channel back: a `Head` names the offer and format the
//! stream serves, then one `Data` frame carries the payload, or `Gone`
//! when the offer went stale in between.
//!
//! The `Hello` exchange is the same one every channel runs. Invariant
//! I6 applies: `Debug` never prints payload bytes — clipboard contents
//! are never logged.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::frame::{decode_within, encode_within, split_frame_within};
use crate::messages::{check_name, sanitize_device};
use crate::{
    CLIPBOARD_FETCH_MAX, CodecError, Hello, MAX_CLIPBOARD_FRAME_BYTES, ProtocolVersion,
    WireErrorCode,
};

/// Messages on the clipboard-fetch channel's stream, `yoink/1` only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardMessage {
    /// The sender's `Hello`, the first message in each direction — the
    /// same exchange the control, pairing and input channels run.
    Hello(Hello),
    /// The sender refuses the peer's `Hello`.
    HelloReject {
        /// Why.
        code: WireErrorCode,
        /// The sender's version, so the peer can explain the mismatch.
        local_version: ProtocolVersion,
    },
    /// The first data message the offerer (stream dialer) sends: the
    /// typed hello naming the offer and wire format this stream
    /// answers. The fetcher checks it matches the `ClipboardFetch` it
    /// sent; a mismatched head is a protocol error.
    Head {
        /// The offer being served.
        offer_id: u64,
        /// The wire format id (`ClipboardFormat::wire_id`) served.
        format: u8,
    },
    /// The offered payload, at most [`CLIPBOARD_FETCH_MAX`] bytes. The
    /// offerer finishes the stream after this frame.
    Data {
        /// The format's bytes. Packed as one block: one by one, 32 MB
        /// kept a network thread, and with it the cursor, busy for
        /// 30 ms. On the wire both look the same.
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// The offerer cannot serve: the offer went stale or the format
    /// vanished between the fetch and the stream open.
    Gone,
}

impl ClipboardMessage {
    /// Checks the protocol limits (invariant I8): the `Hello` device
    /// name is at most [`MAX_NAME_CHARS`](crate::MAX_NAME_CHARS)
    /// characters and a `Data` payload fits the fetch cap.
    pub fn check_limits(&self) -> Result<(), CodecError> {
        match self {
            Self::Hello(hello) => check_name(&hello.device.name),
            Self::Data { bytes } => {
                if bytes.len() > CLIPBOARD_FETCH_MAX {
                    Err(CodecError::Invalid("clipboard payload too large"))
                } else {
                    Ok(())
                }
            }
            Self::HelloReject { .. } | Self::Head { .. } | Self::Gone => Ok(()),
        }
    }

    /// [`check_limits`](Self::check_limits), then sanitises the `Hello`
    /// device name in place.
    pub fn validate(&mut self) -> Result<(), CodecError> {
        self.check_limits()?;
        if let Self::Hello(hello) = self {
            sanitize_device(&mut hello.device);
        }
        Ok(())
    }
}

impl fmt::Debug for ClipboardMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hello(hello) => f.debug_tuple("Hello").field(hello).finish(),
            Self::HelloReject {
                code,
                local_version,
            } => f
                .debug_struct("HelloReject")
                .field("code", code)
                .field("local_version", local_version)
                .finish(),
            Self::Head { offer_id, format } => f
                .debug_struct("Head")
                .field("offer_id", offer_id)
                .field("format", format)
                .finish(),
            // Payload bytes are clipboard contents: never logged (I6).
            Self::Data { bytes } => f
                .debug_struct("Data")
                .field("bytes", &format_args!("<{} bytes>", bytes.len()))
                .finish(),
            Self::Gone => f.write_str("Gone"),
        }
    }
}

/// Encodes `msg` as one frame, header included, after checking its limits.
pub fn encode_clipboard(msg: &ClipboardMessage) -> Result<Vec<u8>, CodecError> {
    msg.check_limits()?;
    encode_within(msg, MAX_CLIPBOARD_FRAME_BYTES)
}

/// Decodes one clipboard payload (without its header) and validates it.
pub fn decode_clipboard_payload(payload: &[u8]) -> Result<ClipboardMessage, CodecError> {
    let mut msg: ClipboardMessage = decode_within(payload, MAX_CLIPBOARD_FRAME_BYTES)?;
    msg.validate()?;
    Ok(msg)
}

/// Decodes the first clipboard frame in `framed` and returns it with
/// the bytes that follow it.
pub fn decode_clipboard_frame(framed: &[u8]) -> Result<(ClipboardMessage, &[u8]), CodecError> {
    let (payload, rest) = split_frame_within(framed, MAX_CLIPBOARD_FRAME_BYTES)?;
    Ok((decode_clipboard_payload(payload)?, rest))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::ids::DeviceId;
    use crate::messages::WireDeviceInfo;
    use crate::{Capabilities, CertFingerprint};

    fn hello() -> Hello {
        Hello {
            version: ProtocolVersion::V1,
            capabilities: Capabilities::CLIPBOARD,
            device: WireDeviceInfo {
                id: DeviceId([7; 32]),
                cert_fp: CertFingerprint([9; 32]),
                name: "PC".to_owned(),
            },
        }
    }

    #[test]
    fn clipboard_roundtrips() {
        for msg in [
            ClipboardMessage::Hello(hello()),
            ClipboardMessage::Head {
                offer_id: 0xDEAD_BEEF,
                format: 4,
            },
            ClipboardMessage::Data {
                bytes: vec![1, 2, 3, 4],
            },
            ClipboardMessage::Gone,
        ] {
            let framed = encode_clipboard(&msg).unwrap();
            let (decoded, rest) = decode_clipboard_frame(&framed).unwrap();
            assert_eq!(decoded, msg);
            assert!(rest.is_empty());
        }
    }

    #[test]
    fn oversized_data_is_refused() {
        let msg = ClipboardMessage::Data {
            bytes: vec![0; CLIPBOARD_FETCH_MAX + 1],
        };
        assert!(encode_clipboard(&msg).is_err());
    }

    #[test]
    fn data_debug_redacts_bytes() {
        let msg = ClipboardMessage::Data {
            bytes: b"secret clipboard contents".to_vec(),
        };
        let dump = format!("{msg:?}");
        assert!(!dump.contains("secret"));
        assert!(dump.contains("25 bytes"));
    }

    /// Packing the payload as one block changed nothing for the peer:
    /// builds up to 23 packed it byte by byte.
    #[test]
    fn data_frames_look_as_they_always_did() {
        for len in [0usize, 1, 127, 128, 70_000] {
            let bytes: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let framed = encode_clipboard(&ClipboardMessage::Data {
                bytes: bytes.clone(),
            })
            .unwrap();
            // The variant, then the bytes as a plain sequence.
            let mut old = vec![3];
            old.extend(postcard::to_allocvec(&bytes).unwrap());
            assert_eq!(framed[4..], old);
        }
    }
}
