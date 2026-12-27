//! Wire types for the input channel (spec 3.6 channel table, phase-3
//! plan §1.1): [`InputMessage`] travels on a dedicated bidirectional
//! stream so input cannot head-of-line-block room control, while
//! absolute cursor positions ride the connection's QUIC datagram lane
//! as [`MotionDatagram`] payloads.
//!
//! Every message carries the `session` the controller allocated —
//! including `Ping`/`Pong`, so a late `Pong` cannot refresh a successor
//! session (I8). The channel's `Hello` exchange is the same one the
//! control and pairing channels run. Invariant I6 applies: `Debug`
//! never prints scan codes, virtual-key codes or held-modifier sets —
//! a key identity is keystroke content.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::frame::{decode_within, encode_within, split_frame_within};
use crate::messages::{check_name, sanitize_device};
use crate::{CodecError, DeviceId, Hello, MAX_INPUT_FRAME_BYTES, ProtocolVersion, WireErrorCode};

/// `Button.button` for the left (primary) button. The codes 0 to
/// [`BUTTON_X2`] match `yoink_platform::MouseButton`'s order.
pub const BUTTON_LEFT: u8 = 0;

/// `Button.button` for the right (secondary) button.
pub const BUTTON_RIGHT: u8 = 1;

/// `Button.button` for the middle (wheel) button.
pub const BUTTON_MIDDLE: u8 = 2;

/// `Button.button` for the first extra button (XBUTTON1, "back").
pub const BUTTON_X1: u8 = 3;

/// `Button.button` for the second extra button (XBUTTON2, "forward");
/// also the highest valid button code.
pub const BUTTON_X2: u8 = 4;

/// `Enter.held_mods` bit for the left Shift key (spec 3.8 order).
pub const MOD_LSHIFT: u8 = 1 << 0;

/// `Enter.held_mods` bit for the right Shift key.
pub const MOD_RSHIFT: u8 = 1 << 1;

/// `Enter.held_mods` bit for the left Ctrl key.
pub const MOD_LCTRL: u8 = 1 << 2;

/// `Enter.held_mods` bit for the right Ctrl key.
pub const MOD_RCTRL: u8 = 1 << 3;

/// `Enter.held_mods` bit for the left Alt key.
pub const MOD_LALT: u8 = 1 << 4;

/// `Enter.held_mods` bit for the right Alt key.
pub const MOD_RALT: u8 = 1 << 5;

/// `Enter.held_mods` bit for the left Windows key.
pub const MOD_LWIN: u8 = 1 << 6;

/// `Enter.held_mods` bit for the right Windows key.
pub const MOD_RWIN: u8 = 1 << 7;

/// Tag byte starting every motion datagram payload. Reserved tags let a
/// later phase share the datagram lane (phase-6 video gets its own).
pub const DATAGRAM_TAG_MOTION: u8 = 1;

/// Largest motion datagram the codec accepts: the transport's datagram
/// cap (`MAX_DATAGRAM_BYTES` in yoink-net). Same value as
/// [`MAX_INPUT_FRAME_BYTES`] today — keep them in step.
pub const MAX_MOTION_DATAGRAM_BYTES: usize = MAX_INPUT_FRAME_BYTES;

/// The target's answer to an `Enter` (spec 3.8, phase-3 §1.8 consent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnterAnswer {
    /// The device accepted control.
    Granted,
    /// The device already controls another, or is controlled.
    Busy,
    /// The device declined; `Refusal` says why.
    Refused(Refusal),
}

/// Why a target refused an `Enter`. Carries no free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// The sender is not permitted: not an online roster member, or an
    /// allow-control setting declined it.
    NotPermitted,
    /// No non-broken link admits the sender's direction into the target.
    NoLink,
    /// Sharing is paused on the target.
    Paused,
    /// The target runs in a remote (RDP) session.
    RemoteSession,
}

/// A session-ending failure reported by the target (phase-3 §1.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FaultKind {
    /// Injection was refused by the OS: a secure desktop or UIPI is in
    /// the way, so forwarded input has no effect.
    InjectionBlocked,
}

/// What a cursor takes along from the PC it leaves, or brings to the one it
/// has entered (minor 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Carried {
    /// Nothing. To a controller: the button is held for something else, so
    /// the cursor had better stay.
    Nothing,
    /// Something that is not a list of files.
    Other,
    /// Files that are not shared with the receiver.
    Refused,
    /// Files.
    Files {
        /// Under this id they can be had over a file-transfer channel.
        copy: u64,
        /// How many there are.
        files: u32,
        /// Their size together.
        bytes: u64,
    },
    /// A window of the PC that says so (minor 9). It is shown where the cursor
    /// goes, and lies in its hand there.
    Window {
        /// Its name between the two PCs, as in `WindowMessage::Show`.
        id: u64,
        /// How large it is, in pixels.
        width: u16,
        /// The same for its height.
        height: u16,
        /// Where along its upper edge it is held, in thousandths of its width.
        grip: u16,
    },
    /// A window of the PC that hears this, which was shown elsewhere. It comes
    /// home in the hand of the cursor (minor 9).
    Home {
        /// Its name between the two PCs.
        id: u64,
        /// Where along its upper edge it is held.
        grip: u16,
    },
    /// A window of a third PC, which shows it from now on where the cursor goes
    /// (minor 9). Whoever says this has no part in it any more.
    Handed {
        /// The PC it is from.
        owner: DeviceId,
        /// Its name between that PC and the one that shows it.
        id: u64,
        /// How large it is, in pixels.
        width: u16,
        /// The same for its height.
        height: u16,
        /// Where along its upper edge it is held.
        grip: u16,
    },
}

/// The largest `grip`: at the right end.
pub const MAX_GRIP: u16 = 1_000;

impl Carried {
    fn check_limits(self) -> Result<(), CodecError> {
        match self {
            Self::Window { grip, .. } | Self::Home { grip, .. } | Self::Handed { grip, .. }
                if grip > MAX_GRIP =>
            {
                Err(CodecError::Invalid("a window held beside itself"))
            }
            Self::Window { width: 0, .. }
            | Self::Window { height: 0, .. }
            | Self::Handed { width: 0, .. }
            | Self::Handed { height: 0, .. } => Err(CodecError::Invalid("a window without a size")),
            _ => Ok(()),
        }
    }
}

/// Messages on the input channel's ordered stream, `yoink/1` only.
/// `Debug` redacts keycodes and the held-modifier set (I6 — a key
/// identity is keystroke content).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputMessage {
    /// The sender's `Hello`, the first message in each direction — the
    /// same exchange the control and pairing channels run.
    Hello(Hello),
    /// The sender refuses the peer's `Hello`.
    HelloReject {
        /// Why.
        code: WireErrorCode,
        /// The sender's version, so the peer can explain the mismatch.
        local_version: ProtocolVersion,
    },
    /// The controller asks to enter this device at `(x, y)` in
    /// target-space physical pixels; `held_mods` is the modifier set
    /// currently held (the `MOD_*` bits, spec 3.8).
    Enter {
        /// The session this request opens.
        session: u32,
        /// Entry point x in target physical pixels.
        x: i32,
        /// Entry point y in target physical pixels.
        y: i32,
        /// Held modifiers, the `MOD_*` bits.
        held_mods: u8,
    },
    /// The target's answer to `Enter`.
    EnterAnswer {
        /// The session answered for.
        session: u32,
        /// Granted, busy or refused.
        answer: EnterAnswer,
    },
    /// The controller ends the session.
    Leave {
        /// The session ending.
        session: u32,
    },
    /// A key transition. `scan_code == 0` is legal only when `vk != 0`:
    /// scancode injection is primary and `vk` the fallback for keys
    /// scancodes cannot express (Pause, media).
    Key {
        /// The session the key belongs to.
        session: u32,
        /// The scan code (0 for vk-only keys).
        scan_code: u16,
        /// The virtual-key code (0 when the scancode suffices).
        vk: u16,
        /// The extended-key flag.
        extended: bool,
        /// `true` for down, `false` for up.
        down: bool,
    },
    /// A mouse button transition at a cursor position, so a click lands
    /// correctly even if a motion datagram was lost (spec 3.6).
    Button {
        /// The session the click belongs to.
        session: u32,
        /// Which button, a `BUTTON_*` code; unknown codes are a
        /// decode-time drop, not a crash.
        button: u8,
        /// `true` for down, `false` for up.
        down: bool,
        /// Cursor x at the transition, target-space physical pixels.
        x: i32,
        /// Cursor y at the transition.
        y: i32,
    },
    /// Wheel rotation in raw units: 120 per notch, fractional notches
    /// possible on high-resolution wheels.
    Wheel {
        /// The session the wheel belongs to.
        session: u32,
        /// Horizontal wheel units.
        dx: i32,
        /// Vertical wheel units.
        dy: i32,
    },
    /// Session liveness request; the peer answers `Pong`. `session`
    /// tags it so a late `Pong` cannot refresh a successor session.
    Ping {
        /// The session probed.
        session: u32,
        /// Echoed in the `Pong`.
        seq: u32,
        /// The sender's clock at send time, for RTT measurement.
        sent_ms: u64,
    },
    /// Session liveness answer; echoes the `Ping`'s fields.
    Pong {
        /// The session answered for.
        session: u32,
        /// The `seq` of the `Ping` answered.
        seq: u32,
        /// The `sent_ms` of the `Ping` answered.
        sent_ms: u64,
    },
    /// The target reports a session-ending failure (phase-3 §1.7).
    Fault {
        /// The session that failed.
        session: u32,
        /// What failed.
        kind: FaultKind,
    },
    /// Floor-control update from the target (minor 4, ADR 0011): sent to
    /// every session on each holder change so a controller can show
    /// "Guest — <holder> is active". `holder` names the floor-holding
    /// controller's device; `None` means the target's own local user
    /// holds the floor.
    Floor {
        /// The session this update is about.
        session: u32,
        /// `true` when this recipient's session holds the floor.
        active: bool,
        /// The floor-holding controller; `None` = the target's local user.
        holder: Option<DeviceId>,
    },
    /// The controller's cursor is about to leave over an edge with a button
    /// held (minor 7): whatever is dragged with it ends there, and `Carry`
    /// says what it was.
    Grab {
        /// The session the cursor belongs to.
        session: u32,
        /// Cursor x at the edge, target-space physical pixels.
        x: i32,
        /// Cursor y there.
        y: i32,
    },
    /// What the cursor carries (minor 7): from the PC it leaves, in answer to
    /// `Grab`, and to the one it has entered. Later on `Nothing` says that it
    /// does no longer.
    Carry {
        /// The session the cursor belongs to.
        session: u32,
        /// What there is.
        what: Carried,
    },
    /// The controller wants the window that is in front on the target shown on
    /// its own PC, or sent back if it is from there (minor 8).
    SendWindow {
        /// The session the cursor belongs to.
        session: u32,
    },
    /// The same as `Grab`, and where the cursor goes from there (minor 9).
    GrabFor {
        /// The session the cursor belongs to.
        session: u32,
        /// Cursor x at the edge, target-space physical pixels.
        x: i32,
        /// Cursor y there.
        y: i32,
        /// The PC it goes to.
        to: DeviceId,
    },
}

impl InputMessage {
    /// Checks the protocol limits (invariant I8): the `Hello` device
    /// name is at most [`MAX_NAME_CHARS`](crate::MAX_NAME_CHARS)
    /// characters, `Key` must carry a scan code or a vk (`scan_code ==
    /// 0 && vk == 0` is a violation), and `Button.button` must be a
    /// known button code.
    pub fn check_limits(&self) -> Result<(), CodecError> {
        match self {
            Self::Hello(hello) => check_name(&hello.device.name),
            Self::Key { scan_code, vk, .. } => {
                if *scan_code == 0 && *vk == 0 {
                    Err(CodecError::Invalid("key without scan code or vk"))
                } else {
                    Ok(())
                }
            }
            Self::Button { button, .. } => {
                if *button > BUTTON_X2 {
                    Err(CodecError::Invalid("unknown button"))
                } else {
                    Ok(())
                }
            }
            Self::Carry { what, .. } => what.check_limits(),
            Self::HelloReject { .. }
            | Self::Enter { .. }
            | Self::EnterAnswer { .. }
            | Self::Leave { .. }
            | Self::Wheel { .. }
            | Self::Ping { .. }
            | Self::Pong { .. }
            | Self::Fault { .. }
            | Self::Floor { .. }
            | Self::Grab { .. }
            | Self::GrabFor { .. }
            | Self::SendWindow { .. } => Ok(()),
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

/// Stands in for a keycode in `Debug` output (I6).
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Debug for InputMessage {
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
            // held_mods is live modifier state: keystroke content.
            Self::Enter { session, x, y, .. } => f
                .debug_struct("Enter")
                .field("session", session)
                .field("x", x)
                .field("y", y)
                .field("held_mods", &Redacted)
                .finish(),
            Self::EnterAnswer { session, answer } => f
                .debug_struct("EnterAnswer")
                .field("session", session)
                .field("answer", answer)
                .finish(),
            Self::Leave { session } => f.debug_struct("Leave").field("session", session).finish(),
            Self::Key {
                session,
                extended,
                down,
                ..
            } => f
                .debug_struct("Key")
                .field("session", session)
                .field("scan_code", &Redacted)
                .field("vk", &Redacted)
                .field("extended", extended)
                .field("down", down)
                .finish(),
            Self::Button {
                session,
                button,
                down,
                x,
                y,
            } => f
                .debug_struct("Button")
                .field("session", session)
                .field("button", button)
                .field("down", down)
                .field("x", x)
                .field("y", y)
                .finish(),
            Self::Wheel { session, dx, dy } => f
                .debug_struct("Wheel")
                .field("session", session)
                .field("dx", dx)
                .field("dy", dy)
                .finish(),
            Self::Ping {
                session,
                seq,
                sent_ms,
            } => f
                .debug_struct("Ping")
                .field("session", session)
                .field("seq", seq)
                .field("sent_ms", sent_ms)
                .finish(),
            Self::Pong {
                session,
                seq,
                sent_ms,
            } => f
                .debug_struct("Pong")
                .field("session", session)
                .field("seq", seq)
                .field("sent_ms", sent_ms)
                .finish(),
            Self::Fault { session, kind } => f
                .debug_struct("Fault")
                .field("session", session)
                .field("kind", kind)
                .finish(),
            Self::Floor {
                session,
                active,
                holder,
            } => f
                .debug_struct("Floor")
                .field("session", session)
                .field("active", active)
                .field("holder", holder)
                .finish(),
            Self::Grab { session, x, y } => f
                .debug_struct("Grab")
                .field("session", session)
                .field("x", x)
                .field("y", y)
                .finish(),
            Self::GrabFor { session, x, y, to } => f
                .debug_struct("GrabFor")
                .field("session", session)
                .field("x", x)
                .field("y", y)
                .field("to", to)
                .finish(),
            Self::Carry { session, what } => f
                .debug_struct("Carry")
                .field("session", session)
                .field("what", what)
                .finish(),
            Self::SendWindow { session } => f
                .debug_struct("SendWindow")
                .field("session", session)
                .finish(),
        }
    }
}

/// One absolute cursor position on the datagram lane: tag byte,
/// session, sequence number and the packed target-space position.
/// Postcards to ~21 bytes — far under
/// [`MAX_INPUT_FRAME_BYTES`](crate::MAX_INPUT_FRAME_BYTES).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotionDatagram {
    /// Always [`DATAGRAM_TAG_MOTION`]; other tags are reserved for
    /// later phases' datagrams.
    pub tag: u8,
    /// The session the position belongs to. Staleness is checked by
    /// the input-session task that consumes the datagrams; this codec
    /// only carries the field.
    pub session: u32,
    /// Sequence number; freshness (dropping late datagrams) is likewise
    /// the input-session task's job.
    pub seq: u32,
    /// Absolute x in target-space physical pixels (may be negative).
    pub x: i32,
    /// Absolute y in target-space physical pixels.
    pub y: i32,
}

impl MotionDatagram {
    /// A motion datagram tagged [`DATAGRAM_TAG_MOTION`].
    pub fn new(session: u32, seq: u32, x: i32, y: i32) -> Self {
        Self {
            tag: DATAGRAM_TAG_MOTION,
            session,
            seq,
            x,
            y,
        }
    }

    /// The tag must be [`DATAGRAM_TAG_MOTION`] (I8); other tags belong
    /// to a later phase's datagrams.
    pub fn check_limits(&self) -> Result<(), CodecError> {
        if self.tag != DATAGRAM_TAG_MOTION {
            return Err(CodecError::Invalid("unknown datagram tag"));
        }
        Ok(())
    }
}

/// Encodes `msg` as one input frame, header included, after checking
/// its limits.
pub fn encode_input(msg: &InputMessage) -> Result<Vec<u8>, CodecError> {
    msg.check_limits()?;
    encode_within(msg, MAX_INPUT_FRAME_BYTES)
}

/// Decodes one input payload (without its header) and validates it.
pub fn decode_input_payload(payload: &[u8]) -> Result<InputMessage, CodecError> {
    let mut msg: InputMessage = decode_within(payload, MAX_INPUT_FRAME_BYTES)?;
    msg.validate()?;
    Ok(msg)
}

/// Decodes the first input frame in `framed` and returns it with the
/// bytes that follow it.
pub fn decode_input_frame(framed: &[u8]) -> Result<(InputMessage, &[u8]), CodecError> {
    let (payload, rest) = split_frame_within(framed, MAX_INPUT_FRAME_BYTES)?;
    Ok((decode_input_payload(payload)?, rest))
}

/// Encodes a motion datagram's payload. Datagrams are self-delimiting,
/// so there is no frame header.
pub fn encode_motion(motion: &MotionDatagram) -> Result<Vec<u8>, CodecError> {
    motion.check_limits()?;
    postcard::to_allocvec(motion).map_err(|_| CodecError::Encode)
}

/// Decodes one motion datagram payload and validates its tag. The
/// bound is the transport's datagram cap; both are currently
/// [`MAX_INPUT_FRAME_BYTES`] — keep them in step.
pub fn decode_motion(payload: &[u8]) -> Result<MotionDatagram, CodecError> {
    let motion: MotionDatagram = decode_within(payload, MAX_MOTION_DATAGRAM_BYTES)?;
    motion.check_limits()?;
    Ok(motion)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use proptest::prelude::*;

    use super::*;
    use crate::{
        Capabilities, CertFingerprint, DEFAULT_DEVICE_NAME, DeviceId, WireDeviceInfo,
        sanitize_name_or_default,
    };

    fn device(name: &str) -> WireDeviceInfo {
        WireDeviceInfo {
            id: DeviceId([7; 32]),
            cert_fp: CertFingerprint([9; 32]),
            name: name.to_string(),
        }
    }

    fn hello(name: &str) -> Hello {
        Hello {
            version: ProtocolVersion::V1,
            capabilities: Capabilities::INPUT,
            device: device(name),
        }
    }

    /// Prepends a big-endian length header, bypassing the encoder's checks.
    fn with_header(payload: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    fn assert_roundtrips(msg: &InputMessage) {
        let framed = encode_input(msg).unwrap();
        let (decoded, rest) = decode_input_frame(&framed).unwrap();
        assert_eq!(&decoded, msg);
        assert!(rest.is_empty());
        assert_eq!(&decode_input_payload(&framed[4..]).unwrap(), msg);
    }

    /// Asserts that `msg` is rejected with `err` by `check_limits`, the
    /// encoder and, when serialised raw by a misbehaving peer, by both
    /// decoders.
    fn assert_rejected_everywhere(msg: &InputMessage, err: CodecError) {
        assert_eq!(msg.check_limits(), Err(err.clone()));
        assert_eq!(encode_input(msg), Err(err.clone()));
        let raw = postcard::to_allocvec(msg).unwrap();
        assert_eq!(decode_input_payload(&raw), Err(err.clone()));
        assert_eq!(
            decode_input_frame(&with_header(&raw)).map(|(m, _)| m),
            Err(err)
        );
    }

    /// One of every variant, with field values at their extremes.
    fn all_variants() -> Vec<InputMessage> {
        vec![
            InputMessage::Hello(hello("desk")),
            InputMessage::HelloReject {
                code: WireErrorCode::IncompatibleVersion {
                    peer_major: 2,
                    supported_major: 1,
                },
                local_version: ProtocolVersion::V1,
            },
            InputMessage::Enter {
                session: 1,
                x: -2000,
                y: 3839,
                held_mods: MOD_LSHIFT | MOD_RCTRL | MOD_LWIN,
            },
            InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Granted,
            },
            InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Busy,
            },
            InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Refused(Refusal::NotPermitted),
            },
            InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Refused(Refusal::NoLink),
            },
            InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Refused(Refusal::Paused),
            },
            InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Refused(Refusal::RemoteSession),
            },
            InputMessage::Leave { session: u32::MAX },
            InputMessage::Key {
                session: 2,
                scan_code: 30,
                vk: 0x41,
                extended: false,
                down: true,
            },
            InputMessage::Key {
                session: 2,
                scan_code: 0xE01D,
                vk: 0,
                extended: true,
                down: false,
            },
            // The vk-only form: scan_code 0 is legal with a vk.
            InputMessage::Key {
                session: 2,
                scan_code: 0,
                vk: 0xB3,
                extended: false,
                down: true,
            },
            InputMessage::Button {
                session: 2,
                button: BUTTON_LEFT,
                down: true,
                x: -5,
                y: 1079,
            },
            InputMessage::Button {
                session: 2,
                button: BUTTON_X2,
                down: false,
                x: 0,
                y: i32::MIN,
            },
            InputMessage::Wheel {
                session: 2,
                dx: -120,
                dy: 40,
            },
            InputMessage::Ping {
                session: 2,
                seq: 7,
                sent_ms: u64::MAX,
            },
            InputMessage::Floor {
                session: 2,
                active: true,
                holder: Some(DeviceId([9; 32])),
            },
            InputMessage::Floor {
                session: 3,
                active: false,
                holder: None,
            },
            InputMessage::Grab {
                session: 3,
                x: 1920,
                y: -7,
            },
            InputMessage::Carry {
                session: 3,
                what: Carried::Files {
                    copy: u64::MAX,
                    files: 3,
                    bytes: 12 << 20,
                },
            },
            InputMessage::Carry {
                session: 3,
                what: Carried::Nothing,
            },
            InputMessage::Carry {
                session: 3,
                what: Carried::Window {
                    id: u64::MAX,
                    width: u16::MAX,
                    height: 1,
                    grip: MAX_GRIP,
                },
            },
            InputMessage::Carry {
                session: 3,
                what: Carried::Home { id: 7, grip: 0 },
            },
            InputMessage::Carry {
                session: 3,
                what: Carried::Handed {
                    owner: DeviceId([7; 32]),
                    id: 7,
                    width: 1,
                    height: 2,
                    grip: 3,
                },
            },
            InputMessage::GrabFor {
                session: 3,
                x: 1920,
                y: -7,
                to: DeviceId([8; 32]),
            },
            InputMessage::Pong {
                session: 2,
                seq: 7,
                sent_ms: 42,
            },
            InputMessage::Fault {
                session: 2,
                kind: FaultKind::InjectionBlocked,
            },
        ]
    }

    #[test]
    fn input_messages_roundtrip_and_limits() {
        for msg in all_variants() {
            assert_eq!(msg.check_limits(), Ok(()), "{msg:?}");
            assert_roundtrips(&msg);
            // Every variant fits an input frame with room to spare.
            assert!(
                encode_input(&msg).unwrap().len() <= MAX_INPUT_FRAME_BYTES + 4,
                "{msg:?} over the bound"
            );
        }

        // The tighter input bound is applied at the header, before the
        // body is read or allocated.
        let header = u32::try_from(MAX_INPUT_FRAME_BYTES + 1)
            .unwrap()
            .to_be_bytes();
        assert_eq!(
            decode_input_frame(&header).map(|(m, _)| m),
            Err(CodecError::FrameTooLarge(MAX_INPUT_FRAME_BYTES as u32 + 1))
        );
        // A control-sized frame (64 KiB, legal there) is refused here.
        let big = vec![0u8; MAX_INPUT_FRAME_BYTES + 1];
        assert_eq!(
            decode_input_payload(&big),
            Err(CodecError::FrameTooLarge(MAX_INPUT_FRAME_BYTES as u32 + 1))
        );
        // Truncated header and body return Incomplete, never a panic.
        let framed = encode_input(&InputMessage::Leave { session: 1 }).unwrap();
        for cut in 0..framed.len() {
            assert!(matches!(
                decode_input_frame(&framed[..cut]),
                Err(CodecError::Incomplete { .. }) | Err(CodecError::Decode)
            ));
        }
        // Trailing bytes inside the payload are rejected.
        let mut payload = postcard::to_allocvec(&InputMessage::Leave { session: 1 }).unwrap();
        payload.push(0);
        assert_eq!(decode_input_payload(&payload), Err(CodecError::Decode));
        // The `Hello` device name is sanitised on decode.
        let framed = encode_input(&InputMessage::Hello(hello("ev\u{202E}il\n"))).unwrap();
        assert_eq!(
            decode_input_frame(&framed).unwrap().0,
            InputMessage::Hello(hello("evil"))
        );
    }

    /// Whatever a peer says, a window is held somewhere on its upper edge.
    #[test]
    fn a_window_is_held_by_itself() {
        let window = |width, height, grip| Carried::Window {
            id: 1,
            width,
            height,
            grip,
        };
        let home = |grip| Carried::Home { id: 1, grip };
        let handed = |width, height, grip| Carried::Handed {
            owner: DeviceId([1; 32]),
            id: 1,
            width,
            height,
            grip,
        };
        for (what, fine) in [
            (handed(1, 1, MAX_GRIP), true),
            (handed(0, 1, 0), false),
            (handed(1, 0, 0), false),
            (handed(1, 1, MAX_GRIP + 1), false),
            (window(1, 1, 0), true),
            (window(0, 1, 0), false),
            (window(1, 0, 0), false),
            (window(1, 1, MAX_GRIP + 1), false),
            (home(MAX_GRIP), true),
            (home(MAX_GRIP + 1), false),
        ] {
            let msg = InputMessage::Carry { session: 1, what };
            assert_eq!(encode_input(&msg).is_ok(), fine, "{what:?}");
            let payload = postcard::to_allocvec(&msg).unwrap();
            assert_eq!(decode_input_payload(&payload).is_ok(), fine, "{what:?}");
        }
    }

    #[test]
    fn unknown_variant_rejected() {
        // Variant index 200 as a varint.
        assert_eq!(decode_input_payload(&[0xc8, 0x01]), Err(CodecError::Decode));
        assert_eq!(
            decode_input_frame(&with_header(&[0xc8, 0x01])).map(|(m, _)| m),
            Err(CodecError::Decode)
        );
        // One past the last variant (Fault is index 10).
        assert_eq!(decode_input_payload(&[11]), Err(CodecError::Decode));
        // Unknown nested variants: EnterAnswer index 3, a Refusal index
        // 4 inside Refused, and FaultKind index 1.
        assert_eq!(decode_input_payload(&[3, 1, 3]), Err(CodecError::Decode));
        assert_eq!(decode_input_payload(&[3, 1, 2, 4]), Err(CodecError::Decode));
        assert_eq!(
            decode_input_payload(&[3, 1, 2, 3]),
            Ok(InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Refused(Refusal::RemoteSession)
            })
        );
        assert_eq!(decode_input_payload(&[10, 1, 1]), Err(CodecError::Decode));
        // An overlong varint is rejected too.
        assert_eq!(
            decode_input_payload(&[0xff, 0xff, 0xff, 0xff, 0xff, 0x01]),
            Err(CodecError::Decode)
        );
        // An unknown button code is a limit violation, not a panic.
        let bad_button = InputMessage::Button {
            session: 1,
            button: BUTTON_X2 + 1,
            down: true,
            x: 0,
            y: 0,
        };
        assert_rejected_everywhere(&bad_button, CodecError::Invalid("unknown button"));
    }

    #[test]
    fn motion_datagram_bounds() {
        for motion in [
            MotionDatagram::new(0, 0, 0, 0),
            MotionDatagram::new(u32::MAX, u32::MAX, i32::MAX, i32::MIN),
            MotionDatagram::new(7, 12, -2000, 3839),
        ] {
            let payload = encode_motion(&motion).unwrap();
            // Tag, then ~20 bytes of varints: far under both limits.
            assert!(payload.len() <= 21, "{} bytes", payload.len());
            assert!(payload.len() <= MAX_INPUT_FRAME_BYTES);
            assert_eq!(payload[0], DATAGRAM_TAG_MOTION);
            assert_eq!(decode_motion(&payload).unwrap(), motion);
        }

        // Over the bound: refused before parsing.
        let big = vec![0u8; MAX_INPUT_FRAME_BYTES + 1];
        assert_eq!(
            decode_motion(&big),
            Err(CodecError::FrameTooLarge(MAX_INPUT_FRAME_BYTES as u32 + 1))
        );
        // Truncated and trailing-byte payloads are decode errors.
        let payload = encode_motion(&MotionDatagram::new(1, 2, 3, 4)).unwrap();
        for cut in 0..payload.len() {
            assert_eq!(
                decode_motion(&payload[..cut]),
                Err(CodecError::Decode),
                "cut at {cut}"
            );
        }
        let mut trailing = payload.clone();
        trailing.push(0);
        assert_eq!(decode_motion(&trailing), Err(CodecError::Decode));
        assert_eq!(decode_motion(&[]), Err(CodecError::Decode));
    }

    #[test]
    fn motion_datagram_tag_byte_checked() {
        let mut payload = encode_motion(&MotionDatagram::new(9, 1, 10, 20)).unwrap();
        assert_eq!(payload[0], DATAGRAM_TAG_MOTION);
        // Any other tag is refused; a peer-sent payload is untrusted.
        for tag in [0u8, 2, 0xff] {
            payload[0] = tag;
            assert_eq!(
                decode_motion(&payload),
                Err(CodecError::Invalid("unknown datagram tag"))
            );
        }
        // The encoder refuses a mistagged struct too.
        let mut mistagged = MotionDatagram::new(9, 1, 10, 20);
        mistagged.tag = 2;
        assert_eq!(
            mistagged.check_limits(),
            Err(CodecError::Invalid("unknown datagram tag"))
        );
        assert_eq!(
            encode_motion(&mistagged),
            Err(CodecError::Invalid("unknown datagram tag"))
        );
    }

    #[test]
    fn vk_only_key_requires_nonzero_vk() {
        // scan_code 0 with a vk is the vk-only media-key form: legal.
        let vk_only = InputMessage::Key {
            session: 1,
            scan_code: 0,
            vk: 0xB3,
            extended: false,
            down: true,
        };
        assert_eq!(vk_only.check_limits(), Ok(()));
        assert_roundtrips(&vk_only);
        // A scancode with vk 0 is the common form.
        let scan = InputMessage::Key {
            session: 1,
            scan_code: 30,
            vk: 0,
            extended: true,
            down: false,
        };
        assert_eq!(scan.check_limits(), Ok(()));
        assert_roundtrips(&scan);
        // Both zero is a limit violation everywhere.
        let bad = InputMessage::Key {
            session: 1,
            scan_code: 0,
            vk: 0,
            extended: false,
            down: true,
        };
        assert_rejected_everywhere(&bad, CodecError::Invalid("key without scan code or vk"));
    }

    #[test]
    fn ping_pong_carry_session_field() {
        let ping = InputMessage::Ping {
            session: 3,
            seq: 9,
            sent_ms: 12_345,
        };
        let pong = InputMessage::Pong {
            session: 3,
            seq: 9,
            sent_ms: 12_345,
        };
        assert_roundtrips(&ping);
        assert_roundtrips(&pong);
        // The session is on the wire: a Pong for session 3 differs from
        // one for session 4, so a late pong cannot refresh a successor.
        let successor = InputMessage::Pong {
            session: 4,
            seq: 9,
            sent_ms: 12_345,
        };
        assert_ne!(
            encode_input(&pong).unwrap(),
            encode_input(&successor).unwrap()
        );
        match decode_input_payload(&postcard::to_allocvec(&pong).unwrap()).unwrap() {
            InputMessage::Pong {
                session,
                seq,
                sent_ms,
            } => assert_eq!((session, seq, sent_ms), (3, 9, 12_345)),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn debug_redacts_scancodes() {
        let key = InputMessage::Key {
            session: 7,
            scan_code: 30,
            vk: 0x41,
            extended: true,
            down: true,
        };
        let text = format!("{key:?}");
        assert!(text.starts_with("Key {"), "{text}");
        // Neither the scan code (30) nor the vk (0x41 = 65) appears.
        for leak in ["30", "65", "0x41"] {
            assert!(!text.contains(leak), "{leak} leaked in {text}");
        }
        for expected in ["session: 7", "extended: true", "down: true", "<redacted>"] {
            assert!(text.contains(expected), "{expected} missing in {text}");
        }
        // Pretty-printing does not leak either.
        let pretty = format!("{key:#?}");
        for leak in ["30", "65"] {
            assert!(!pretty.contains(leak), "{leak} leaked in {pretty}");
        }

        // held_mods is live modifier state — also keystroke content.
        let enter = InputMessage::Enter {
            session: 7,
            x: 10,
            y: 20,
            held_mods: 0b1010_0101,
        };
        let text = format!("{enter:?}");
        assert!(text.contains("held_mods: <redacted>"), "{text}");
        for leak in ["165", "0b10100101"] {
            assert!(!text.contains(leak), "{leak} leaked in {text}");
        }

        // Other variants print normally.
        let leave = InputMessage::Leave { session: 7 };
        assert_eq!(format!("{leave:?}"), "Leave { session: 7 }");
        let fault = format!(
            "{:?}",
            InputMessage::Fault {
                session: 7,
                kind: FaultKind::InjectionBlocked
            }
        );
        assert_eq!(fault, "Fault { session: 7, kind: InjectionBlocked }");
    }

    // ---- Strategies. Names are sanitised up front so a roundtrip is
    // exact (decode sanitises them).

    fn name() -> impl Strategy<Value = String> {
        prop_oneof![
            "[A-Za-z0-9_ -]{0,70}",
            proptest::collection::vec(any::<char>(), 0..80)
                .prop_map(|cs| cs.into_iter().collect::<String>()),
        ]
        .prop_map(|raw| sanitize_name_or_default(&raw, DEFAULT_DEVICE_NAME))
    }

    fn version() -> impl Strategy<Value = ProtocolVersion> {
        (any::<u16>(), any::<u16>()).prop_map(|(major, minor)| ProtocolVersion { major, minor })
    }

    fn hello_strategy() -> impl Strategy<Value = Hello> {
        (
            version(),
            any::<u64>(),
            any::<[u8; 32]>(),
            any::<[u8; 32]>(),
            name(),
        )
            .prop_map(|(version, caps, id, fp, name)| Hello {
                version,
                capabilities: Capabilities(caps),
                device: WireDeviceInfo {
                    id: DeviceId(id),
                    cert_fp: CertFingerprint(fp),
                    name,
                },
            })
    }

    fn refusal() -> impl Strategy<Value = Refusal> {
        prop_oneof![
            Just(Refusal::NotPermitted),
            Just(Refusal::NoLink),
            Just(Refusal::Paused),
            Just(Refusal::RemoteSession),
        ]
    }

    fn input_message() -> impl Strategy<Value = InputMessage> {
        use crate::EnterAnswer as Answer;
        use InputMessage::*;
        let answer = prop_oneof![
            Just(Answer::Granted),
            Just(Answer::Busy),
            refusal().prop_map(Answer::Refused),
        ];
        // (scan_code, vk) pairs that pass limits: never both zero.
        let key_codes = (any::<u16>(), any::<u16>())
            .prop_filter("key without scan code or vk", |(scan, vk)| {
                *scan != 0 || *vk != 0
            });
        prop_oneof![
            hello_strategy().prop_map(Hello),
            (any::<u16>(), version()).prop_map(|(code_index, local_version)| HelloReject {
                // Only valid codes: pick one by index.
                code: [
                    WireErrorCode::ProtocolViolation,
                    WireErrorCode::Unauthenticated,
                    WireErrorCode::RoomClosedByHost,
                ][usize::from(code_index % 3)],
                local_version,
            }),
            (any::<u32>(), any::<i32>(), any::<i32>(), any::<u8>()).prop_map(
                |(session, x, y, held_mods)| Enter {
                    session,
                    x,
                    y,
                    held_mods
                }
            ),
            (any::<u32>(), answer).prop_map(|(session, answer)| EnterAnswer { session, answer }),
            any::<u32>().prop_map(|session| Leave { session }),
            (any::<u32>(), key_codes, any::<bool>(), any::<bool>()).prop_map(
                |(session, (scan_code, vk), extended, down)| Key {
                    session,
                    scan_code,
                    vk,
                    extended,
                    down
                }
            ),
            (
                any::<u32>(),
                (0..=BUTTON_X2),
                any::<bool>(),
                any::<i32>(),
                any::<i32>()
            )
                .prop_map(|(session, button, down, x, y)| Button {
                    session,
                    button,
                    down,
                    x,
                    y
                }),
            (any::<u32>(), any::<i32>(), any::<i32>()).prop_map(|(session, dx, dy)| Wheel {
                session,
                dx,
                dy
            }),
            (any::<u32>(), any::<u32>(), any::<u64>()).prop_map(|(session, seq, sent_ms)| Ping {
                session,
                seq,
                sent_ms
            }),
            (any::<u32>(), any::<u32>(), any::<u64>()).prop_map(|(session, seq, sent_ms)| Pong {
                session,
                seq,
                sent_ms
            }),
            any::<u32>().prop_map(|session| Fault {
                session,
                kind: FaultKind::InjectionBlocked
            }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn roundtrip_input_messages_proptest(msg in input_message()) {
            let framed = encode_input(&msg).unwrap();
            let header: [u8; 4] = framed[..4].try_into().unwrap();
            prop_assert_eq!(
                crate::check_frame_len_within(header, MAX_INPUT_FRAME_BYTES),
                Ok(framed.len() - 4)
            );
            let (decoded, rest) = decode_input_frame(&framed).unwrap();
            prop_assert!(rest.is_empty());
            prop_assert_eq!(&decoded, &msg);
            prop_assert_eq!(decode_input_payload(&framed[4..]).unwrap(), msg);
        }

        #[test]
        fn roundtrip_motion_datagrams_proptest(
            session in any::<u32>(),
            seq in any::<u32>(),
            x in any::<i32>(),
            y in any::<i32>(),
        ) {
            let motion = MotionDatagram::new(session, seq, x, y);
            let payload = encode_motion(&motion).unwrap();
            prop_assert!(payload.len() <= MAX_INPUT_FRAME_BYTES);
            prop_assert_eq!(decode_motion(&payload).unwrap(), motion);
        }
    }
}
