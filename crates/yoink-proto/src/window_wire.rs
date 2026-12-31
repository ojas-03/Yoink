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
use crate::{BUTTON_X2, Carried, CodecError, DeviceId, Hello, ProtocolVersion, WireErrorCode};

/// The most of a picture in one message.
pub const PICTURE_PART_BYTES: usize = 256 * 1024;
/// The largest frame of this channel.
pub const MAX_WINDOW_FRAME_BYTES: usize = PICTURE_PART_BYTES + 4 * 1024;
/// The longest name of a window. Longer ones are cut.
pub const MAX_TITLE_CHARS: usize = 200;
/// The scalings there may be. Windows has 96 to 480.
const DPI: std::ops::RangeInclusive<u16> = 48..=1_920;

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

/// What is done with the mouse and the keyboard inside a window, on the PC that
/// shows it. Places are in pixels of its picture.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowInput {
    /// The cursor is here.
    Move {
        /// From the left.
        x: u16,
        /// From the top.
        y: u16,
    },
    /// A mouse button.
    Button {
        /// Which, a `BUTTON_*` code.
        button: u8,
        /// `true` for down, `false` for up.
        down: bool,
        /// From the left.
        x: u16,
        /// From the top.
        y: u16,
    },
    /// The wheel, where the cursor is, in raw units: 120 for each notch.
    Wheel {
        /// Horizontal units.
        dx: i16,
        /// Vertical units.
        dy: i16,
    },
    /// A key, like [`InputMessage::Key`](crate::InputMessage::Key).
    Key {
        /// The scan code.
        scan_code: u16,
        /// The virtual-key code.
        vk: u16,
        /// The extended-key flag.
        extended: bool,
        /// `true` for down, `false` for up.
        down: bool,
    },
    /// Nothing is held any more: the window has lost the focus.
    Release,
    /// What was held still is. Comes regularly, so that nothing stays down
    /// when this PC hangs.
    Still,
    /// It is minimised, and the user wants to have it back.
    Restore,
    /// The cursor is beside the picture, with a button held that went down in it
    /// (minor 9). What is dragged with it goes on over there.
    Beside {
        /// The nearest place in the picture, from the left.
        x: u16,
        /// From the top.
        y: u16,
    },
    /// There is room for a window of this size (minor 11). Its program may refuse.
    Size {
        /// Pixels in a row.
        width: u16,
        /// Rows.
        height: u16,
        /// That is the whole screen: it is to be maximised.
        whole: bool,
    },
}

impl fmt::Debug for WindowInput {
    /// Never which key (invariant I6).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Move { .. } => "Move",
            Self::Button { .. } => "Button",
            Self::Wheel { .. } => "Wheel",
            Self::Key { .. } => "Key",
            Self::Release => "Release",
            Self::Still => "Still",
            Self::Restore => "Restore",
            Self::Beside { .. } => "Beside",
            Self::Size { .. } => "Size",
        })
    }
}

/// Who uses a window on the PC that shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowUser {
    /// The user of the PC that has the window. His cursor is over there.
    Yours,
    /// The user of the PC that shows it.
    Mine,
    /// Somebody from a third PC.
    Other,
}

/// How the cursor looks over the original.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(missing_docs, reason = "the names of Windows' own cursors")]
pub enum CursorShape {
    #[default]
    Arrow,
    Text,
    Hand,
    Wait,
    ArrowWait,
    Cross,
    SizeWe,
    SizeNs,
    SizeNwse,
    SizeNesw,
    SizeAll,
    No,
    Help,
}

/// Whether the window can be used from the PC that shows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowAccess {
    /// It can.
    #[default]
    Free,
    /// Somebody else is using its PC just now.
    InUse,
    /// Its user does not allow that.
    WatchOnly,
    /// Something else lies on that part of it and does not go away.
    Covered,
    /// The screen of its PC is locked.
    Locked,
    /// A dialog of it is open that is not in the picture.
    Dialog,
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
    Taken {
        /// It can show films too.
        films: bool,
    },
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
    /// Something was done in the window over there.
    Input {
        /// By whom.
        by: WindowUser,
        /// The window has the focus over there.
        focused: bool,
        /// What.
        input: WindowInput,
    },
    /// The user of the PC that shows the window works in it like a visitor, so
    /// his clipboard comes along. The number is for what he copies meanwhile;
    /// `None` when he does no longer.
    Visit {
        /// Which visit.
        number: Option<u32>,
    },
    /// The cursor looks like this now.
    Cursor {
        /// How.
        shape: CursorShape,
    },
    /// Whether what is done over there has any effect.
    Access {
        /// Whether.
        access: WindowAccess,
    },
    /// The last message, from either side.
    End {
        /// Why.
        why: WindowEnd,
    },
    /// Whoever uses it over there has taken it by its own title bar (minor 9):
    /// the window that shows it is to move with the mouse, and not the original,
    /// which nobody sees.
    Pulled,
    /// About files that are dragged with the mouse (minor 9). The PC with the
    /// window says that these were dragged out of it, and that the drag is over
    /// there. The PC that shows it says that the cursor brings them into it, or with
    /// `Nothing` that it has taken them away again.
    Carry {
        /// What. Never a window.
        what: Carried,
    },
    /// Whoever uses the window has pressed its own button for minimising it (minor 9). It
    /// goes on out of sight, and its picture is to be minimised instead.
    Minimize,
    /// The PC that shows the window has no part in it any more, as a cursor has pulled
    /// it on (minor 9). It is to be shown on another one from now on, or comes home.
    GoOn {
        /// Where.
        to: DeviceId,
        /// Its name between that PC and the one the window is from. New, and nobody
        /// else can guess it.
        id: u64,
    },
    /// About its screen (minor 11). Comes right behind `Show`, and again when that
    /// changes.
    About {
        /// How large things are there: so many dots per inch, 96 for 100 %.
        dpi: u16,
        /// It takes the size that it is given with [`WindowInput::Size`].
        sizable: bool,
        /// It is maximised, and so is the window that shows it.
        whole: bool,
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
            Self::Input {
                input: WindowInput::Button { button, .. },
                ..
            } if *button > BUTTON_X2 => Err(CodecError::Invalid("no such button")),
            Self::Input {
                input:
                    WindowInput::Key {
                        scan_code: 0,
                        vk: 0,
                        ..
                    },
                ..
            } => Err(CodecError::Invalid("key without scan code or vk")),
            Self::Input {
                input: WindowInput::Size { width, height, .. },
                ..
            } if *width == 0 || *height == 0 => Err(CodecError::Invalid("no such size")),
            Self::About { dpi, .. } if !DPI.contains(dpi) => {
                Err(CodecError::Invalid("no such scaling"))
            }
            Self::Carry {
                what: Carried::Window { .. } | Carried::Home { .. } | Carried::Handed { .. },
            } => Err(CodecError::Invalid("a window in a window")),
            Self::HelloReject { .. }
            | Self::Show { .. }
            | Self::Taken { .. }
            | Self::Title { .. }
            | Self::Minimized { .. }
            | Self::Part { .. }
            | Self::Arrived { .. }
            | Self::Input { .. }
            | Self::Visit { .. }
            | Self::Cursor { .. }
            | Self::Access { .. }
            | Self::End { .. }
            | Self::Pulled
            | Self::Minimize
            | Self::GoOn { .. }
            | Self::About { .. }
            | Self::Carry { .. } => Ok(()),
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
    /// Neither names, pictures nor keys (invariant I6), nor the id.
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
            Self::Taken { films } => f.debug_struct("Taken").field("films", films).finish(),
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
            Self::Input { .. } => f.write_str("Input"),
            Self::Visit { number } => f.debug_struct("Visit").field("number", number).finish(),
            Self::Cursor { shape } => f.debug_struct("Cursor").field("shape", shape).finish(),
            Self::Access { access } => f.debug_struct("Access").field("access", access).finish(),
            Self::End { why } => f.debug_struct("End").field("why", why).finish(),
            Self::Pulled => f.write_str("Pulled"),
            Self::Minimize => f.write_str("Minimize"),
            Self::Carry { what } => f.debug_struct("Carry").field("what", what).finish(),
            Self::GoOn { to, .. } => f.debug_struct("GoOn").field("to", to).finish(),
            Self::About {
                dpi,
                sizable,
                whole,
            } => f
                .debug_struct("About")
                .field("dpi", dpi)
                .field("sizable", sizable)
                .field("whole", whole)
                .finish(),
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
            WindowMessage::Taken { films: true },
            WindowMessage::Title {
                title: String::new(),
            },
            WindowMessage::Minimized { now: true },
            WindowMessage::Part {
                last: false,
                bytes: vec![7; PICTURE_PART_BYTES],
            },
            WindowMessage::Arrived { start_over: true },
            WindowMessage::Visit { number: Some(7) },
            WindowMessage::Input {
                by: WindowUser::Yours,
                focused: true,
                input: WindowInput::Button {
                    button: BUTTON_X2,
                    down: true,
                    x: 1,
                    y: u16::MAX,
                },
            },
            WindowMessage::Cursor {
                shape: CursorShape::Help,
            },
            WindowMessage::Access {
                access: WindowAccess::WatchOnly,
            },
            WindowMessage::End {
                why: WindowEnd::SentBack,
            },
            WindowMessage::Pulled,
            WindowMessage::Minimize,
            WindowMessage::About {
                dpi: 144,
                sizable: true,
                whole: true,
            },
            WindowMessage::Input {
                by: WindowUser::Yours,
                focused: false,
                input: WindowInput::Size {
                    width: 1,
                    height: u16::MAX,
                    whole: true,
                },
            },
            WindowMessage::GoOn {
                to: DeviceId([3; 32]),
                id: u64::MAX,
            },
            WindowMessage::Input {
                by: WindowUser::Mine,
                focused: false,
                input: WindowInput::Beside { x: 3, y: 0 },
            },
            WindowMessage::Carry {
                what: Carried::Files {
                    copy: u64::MAX,
                    files: 3,
                    bytes: 1 << 40,
                },
            },
        ];
        for msg in all {
            assert_eq!(there(&msg), msg);
        }
    }

    /// A size without an area or an impossible scaling would be divided by later on.
    #[test]
    fn sizes_and_scalings_are_possible_ones() {
        for (width, height, fine) in [(0, 5, false), (5, 0, false), (1, 1, true)] {
            let msg = WindowMessage::Input {
                by: WindowUser::Mine,
                focused: true,
                input: WindowInput::Size {
                    width,
                    height,
                    whole: false,
                },
            };
            assert_eq!(encode_window(&msg).is_ok(), fine, "{width}x{height}");
        }
        for (dpi, fine) in [
            (0, false),
            (47, false),
            (96, true),
            (480, true),
            (u16::MAX, false),
        ] {
            let msg = WindowMessage::About {
                dpi,
                sizable: true,
                whole: false,
            };
            assert_eq!(encode_window(&msg).is_ok(), fine, "{dpi}");
        }
    }

    /// Windows go with the cursor, not through other windows.
    #[test]
    fn no_window_is_carried_into_a_window() {
        for (what, fine) in [
            (Carried::Nothing, true),
            (Carried::Refused, true),
            (Carried::Home { id: 1, grip: 5 }, false),
            (
                Carried::Window {
                    id: 1,
                    width: 5,
                    height: 5,
                    grip: 5,
                },
                false,
            ),
        ] {
            let msg = WindowMessage::Carry { what };
            assert_eq!(encode_window(&msg).is_ok(), fine, "{what:?}");
            let framed = encode_within(&msg, usize::MAX).unwrap();
            assert_eq!(decode_window_frame(&framed).is_ok(), fine, "{what:?}");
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

    #[test]
    fn no_button_or_key_that_does_not_exist() {
        let button = |button| WindowInput::Button {
            button,
            down: true,
            x: 0,
            y: 0,
        };
        let key = |scan_code, vk| WindowInput::Key {
            scan_code,
            vk,
            extended: false,
            down: true,
        };
        for (input, fine) in [
            (button(BUTTON_X2), true),
            (button(BUTTON_X2 + 1), false),
            (key(30, 0), true),
            (key(0, 65), true),
            (key(0, 0), false),
        ] {
            let msg = WindowMessage::Input {
                by: WindowUser::Mine,
                focused: true,
                input,
            };
            assert_eq!(encode_window(&msg).is_ok(), fine, "{input:?}");
            let framed = encode_within(&msg, usize::MAX).unwrap();
            assert_eq!(decode_window_frame(&framed).is_ok(), fine, "{input:?}");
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
        let key = WindowMessage::Input {
            by: WindowUser::Mine,
            focused: true,
            input: WindowInput::Key {
                scan_code: 30,
                vk: 65,
                extended: false,
                down: true,
            },
        };
        let logged = format!("{show:?} {part:?} {key:?}");
        assert_eq!(logged, "Show Part { last: true, bytes: <6 bytes> } Input");
        let WindowMessage::Input { input, .. } = key else {
            return;
        };
        assert_eq!(format!("{input:?}"), "Key");
    }
}
