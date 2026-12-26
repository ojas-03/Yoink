//! Messages about a window that is shown on another PC (minor 8, phase 6).
//!
//! The PC with the window opens the channel and says what it is. Once the
//! other one has taken it, pictures follow, each in as many parts as it needs.
//! The next picture is only sent when the last one has arrived, so a slow
//! network means fewer pictures, never older ones.
//!
//! What a picture shows and what a window is called is never logged (I6).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::frame::{decode_within, encode_within, split_frame_within};
use crate::messages::{check_name, sanitize_device};
use crate::sanitize::sanitize_name;
use crate::{CodecError, Hello, ProtocolVersion, WireErrorCode};

/// The most of a picture in one message.
pub const PICTURE_PART_BYTES: usize = 256 * 1024;
/// The largest frame of this channel.
pub const MAX_WINDOW_FRAME_BYTES: usize = PICTURE_PART_BYTES + 4 * 1024;
/// The longest name of a window. Longer ones are cut.
pub const MAX_TITLE_CHARS: usize = 200;

/// Why a window is not shown any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowEnd {
    /// It was closed on its own PC.
    Closed,
    /// The user of its own PC does not want to show it any more.
    Stopped,
    /// The user of the other PC does not want to see it any more.
    SentBack,
    /// The other PC may not see windows of this one, or does not want to.
    Refused,
    /// The other PC shows as many windows as it can already.
    TooMany,
    /// There are no pictures of it.
    NoPictures,
}

/// Messages on the channel of one window, `yoink/1` only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowMessage {
    /// The first message in each direction, as on every channel.
    Hello(Hello),
    /// The sender refuses the peer's `Hello`.
    HelloReject {
        /// Why.
        code: WireErrorCode,
        /// The sender's version, so the peer can explain the mismatch.
        local_version: ProtocolVersion,
    },
    /// Which window it is. The first message of the PC that has it.
    Show {
        /// Unguessable, and the same as before when a connection that broke
        /// has come back.
        id: u64,
        /// What the window calls itself.
        title: String,
    },
    /// The other PC shows it.
    Taken,
    /// It calls itself something else now.
    Title {
        /// What.
        title: String,
    },
    /// It is minimised, so there are no pictures until it is not.
    Minimized {
        /// Whether that is so now.
        now: bool,
    },
    /// The next part of a picture.
    Part {
        /// Nothing more follows of this one.
        last: bool,
        /// At most [`PICTURE_PART_BYTES`], never none.
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// The whole picture is there, and the next one may come.
    Arrived {
        /// It was of no use: the next one has to be complete.
        start_over: bool,
    },
    /// The last message, from either side.
    End {
        /// Why.
        why: WindowEnd,
    },
}

impl WindowMessage {
    /// Checks the protocol limits (invariant I8).
    pub fn check_limits(&self) -> Result<(), CodecError> {
        match self {
            Self::Hello(hello) => check_name(&hello.device.name),
            Self::Part { bytes, .. } if bytes.is_empty() || bytes.len() > PICTURE_PART_BYTES => {
                Err(CodecError::Invalid("impossible part of a picture"))
            }
            Self::HelloReject { .. }
            | Self::Show { .. }
            | Self::Taken
            | Self::Title { .. }
            | Self::Minimized { .. }
            | Self::Part { .. }
            | Self::Arrived { .. }
            | Self::End { .. } => Ok(()),
        }
    }

    /// [`check_limits`](Self::check_limits), then cleans names in place: any
    /// program can call its window anything.
    pub fn validate(&mut self) -> Result<(), CodecError> {
        self.check_limits()?;
        match self {
            Self::Hello(hello) => sanitize_device(&mut hello.device),
            Self::Show { title, .. } | Self::Title { title } => {
                *title = sanitize_name(title, MAX_TITLE_CHARS);
            }
            _ => {}
        }
        Ok(())
    }
}

impl fmt::Debug for WindowMessage {
    /// Neither names nor pictures (invariant I6), nor the id.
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
            Self::Show { .. } => f.write_str("Show"),
            Self::Taken => f.write_str("Taken"),
            Self::Title { .. } => f.write_str("Title"),
            Self::Minimized { now } => f.debug_struct("Minimized").field("now", now).finish(),
            Self::Part { last, bytes } => f
                .debug_struct("Part")
                .field("last", last)
                .field("bytes", &format_args!("<{} bytes>", bytes.len()))
                .finish(),
            Self::Arrived { start_over } => f
                .debug_struct("Arrived")
                .field("start_over", start_over)
                .finish(),
            Self::End { why } => f.debug_struct("End").field("why", why).finish(),
        }
    }
}

/// Encodes `msg` as one frame, header included, after checking its limits.
pub fn encode_window(msg: &WindowMessage) -> Result<Vec<u8>, CodecError> {
    msg.check_limits()?;
    encode_within(msg, MAX_WINDOW_FRAME_BYTES)
}

/// Decodes one payload (without its header) and validates it.
pub fn decode_window_payload(payload: &[u8]) -> Result<WindowMessage, CodecError> {
    let mut msg: WindowMessage = decode_within(payload, MAX_WINDOW_FRAME_BYTES)?;
    msg.validate()?;
    Ok(msg)
}

/// Decodes the first frame in `framed` and returns it with the bytes that
/// follow it.
pub fn decode_window_frame(framed: &[u8]) -> Result<(WindowMessage, &[u8]), CodecError> {
    let (payload, rest) = split_frame_within(framed, MAX_WINDOW_FRAME_BYTES)?;
    Ok((decode_window_payload(payload)?, rest))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn there(msg: &WindowMessage) -> WindowMessage {
        let framed = encode_window(msg).unwrap();
        let (back, rest) = decode_window_frame(&framed).unwrap();
        assert!(rest.is_empty());
        back
    }

    #[test]
    fn every_message_survives_the_trip() {
        let all = [
            WindowMessage::HelloReject {
                code: WireErrorCode::RoomFull,
                local_version: ProtocolVersion::V1,
            },
            WindowMessage::Show {
                id: u64::MAX,
                title: "Letter – Editor".into(),
            },
            WindowMessage::Taken,
            WindowMessage::Title {
                title: String::new(),
            },
            WindowMessage::Minimized { now: true },
            WindowMessage::Part {
                last: false,
                bytes: vec![7; PICTURE_PART_BYTES],
            },
            WindowMessage::Arrived { start_over: true },
            WindowMessage::End {
                why: WindowEnd::SentBack,
            },
        ];
        for msg in all {
            assert_eq!(there(&msg), msg);
        }
    }

    /// A title comes from any program of another PC.
    #[test]
    fn titles_are_cut_and_cleaned() {
        let title = format!("  bad\u{202E}\n{}", "x".repeat(MAX_TITLE_CHARS * 2));
        for msg in [
            WindowMessage::Title {
                title: title.clone(),
            },
            WindowMessage::Show { id: 1, title },
        ] {
            let (WindowMessage::Title { title } | WindowMessage::Show { title, .. }) = there(&msg)
            else {
                panic!("another message came back");
            };
            assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
            assert!(title.starts_with("bad xx"), "{title}");
        }
    }

    #[test]
    fn a_part_is_never_empty_or_too_large() {
        for len in [0, PICTURE_PART_BYTES + 1] {
            let bytes = vec![0; len];
            let part = WindowMessage::Part { last: true, bytes };
            assert!(encode_window(&part).is_err());
            let framed = encode_within(&part, usize::MAX).unwrap();
            assert!(decode_window_frame(&framed).is_err());
        }
    }

    /// Invariant I6: neither what a window is called nor what it shows.
    #[test]
    fn logs_do_not_tell_what_is_shown() {
        let show = WindowMessage::Show {
            id: 0xABCD_EF01,
            title: "secret".into(),
        };
        let part = WindowMessage::Part {
            last: true,
            bytes: b"secret".to_vec(),
        };
        let logged = format!("{show:?} {part:?}");
        assert_eq!(logged, "Show Part { last: true, bytes: <6 bytes> }");
    }
}
