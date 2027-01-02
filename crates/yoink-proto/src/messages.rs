//! Message types for the two QUIC protocols (spec 3.6): [`PairMessage`] on
//! ALPN `yoink-pair/1` and [`ControlMessage`] on `yoink/1`.
//!
//! Every type uses serde's externally tagged enum form, which postcard
//! encodes as a varint variant index. Nothing here needs
//! `deserialize_any`, which postcard does not support.

use std::fmt;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::{
    CLIPBOARD_FETCH_MAX, CLIPBOARD_FILES, CLIPBOARD_OFFER_FORMATS_MAX, CLIPBOARD_TEXT_INLINE_MAX,
    Capabilities, CertFingerprint, CodecError, DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, DeviceId,
    MAX_INHERITED_REMEMBERED, MAX_MEMBER_ADDRS, MAX_NAME_CHARS, MAX_ROOM_DEVICES,
    MAX_SUCCESSION_CANDIDATES, ProtocolVersion, RoomId, WireLayout, WireMonitor, check_layout,
    check_monitors, sanitize_name_or_default,
};

/// A device as described on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireDeviceInfo {
    /// The device's id.
    pub id: DeviceId,
    /// The fingerprint of the certificate the device connects with.
    pub cert_fp: CertFingerprint,
    /// Display name, at most [`MAX_NAME_CHARS`] characters. Sanitised on
    /// decode.
    pub name: String,
}

/// The first message on every connection, in both directions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The sender's protocol version.
    pub version: ProtocolVersion,
    /// The optional features the sender supports.
    pub capabilities: Capabilities,
    /// The sender.
    pub device: WireDeviceInfo,
}

impl Hello {
    /// Checks a peer's `Hello` against the local version. A different
    /// major version is refused; any minor version is accepted and the
    /// capabilities both sides support are returned.
    pub fn check_compatible(
        &self,
        local_version: ProtocolVersion,
        local_caps: Capabilities,
    ) -> Result<Capabilities, WireErrorCode> {
        if self.version.major != local_version.major {
            return Err(WireErrorCode::IncompatibleVersion {
                peer_major: self.version.major,
                supported_major: local_version.major,
            });
        }
        Ok(self.capabilities.intersection(local_caps))
    }
}

/// One device in a room roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMember {
    /// The member device.
    pub device: WireDeviceInfo,
    /// Addresses the member can be reached at, at most
    /// [`MAX_MEMBER_ADDRS`]. Known limitation: the encoding drops the IPv6
    /// flow info and scope id, which decode as zero.
    pub addrs: Vec<SocketAddr>,
    /// Whether this member hosts the room.
    pub is_host: bool,
    /// Whether the host currently has a connection to this member.
    pub online: bool,
}

/// A device the original host lets into the room without a prompt, as
/// handed on to a successor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRememberedDevice {
    /// The device.
    pub id: DeviceId,
    /// The certificate it must connect with.
    pub cert_fp: CertFingerprint,
}

/// Who takes over the room if the host goes away. Sent by the host right
/// after every `Approved` and `RosterSync`, to `MIGRATION` members only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSuccession {
    /// The roster revision this record belongs to.
    pub revision: u64,
    /// The device that created the room. Its name is sanitised on decode.
    pub original_host: WireDeviceInfo,
    /// Where the original host was last reached, at most
    /// [`MAX_MEMBER_ADDRS`].
    pub original_host_addrs: Vec<SocketAddr>,
    /// Members that may take over, best first, the current host left out;
    /// at most [`MAX_SUCCESSION_CANDIDATES`], no duplicates.
    pub candidates: Vec<DeviceId>,
    /// The original host's remembered devices, at most
    /// [`MAX_INHERITED_REMEMBERED`], no duplicate ids.
    pub remembered: Vec<WireRememberedDevice>,
}

/// A reason code sent to a peer. Carries no free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireErrorCode {
    /// The peer's major protocol version differs from ours.
    IncompatibleVersion {
        /// The major version the peer sent.
        peer_major: u16,
        /// The major version we support.
        supported_major: u16,
    },
    /// The room already has [`MAX_ROOM_DEVICES`] devices.
    RoomFull,
    /// The host declined the join request.
    JoinDenied,
    /// The host did not answer the join request in time.
    JoinTimedOut,
    /// The device is already in a room.
    AlreadyInRoom,
    /// Another connection for the same device is already open.
    DuplicateDevice,
    /// The host removed this device from the room.
    RemovedByHost,
    /// The host closed the room.
    RoomClosedByHost,
    /// The peer's certificate is not trusted.
    Unauthenticated,
    /// Pairing failed.
    PairingFailed,
    /// The pairing code expired.
    PairingExpired,
    /// Too many wrong pairing codes; try again later.
    PairingLockedOut {
        /// Seconds until pairing may be tried again.
        retry_after_secs: u32,
    },
    /// The peer sent a message that is not valid at this point.
    ProtocolViolation,
}

/// The result of a pairing attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairOutcome {
    /// Both sides confirmed the key; the devices now trust each other.
    Paired,
    /// The code did not match.
    InvalidCode,
    /// The code expired.
    Expired,
    /// Too many wrong codes.
    LockedOut {
        /// Seconds until pairing may be tried again.
        retry_after_secs: u32,
    },
}

/// The host's answer to a join request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinDecision {
    /// The device is now a member.
    Approved {
        /// The room joined.
        room_id: RoomId,
        /// The room's display name. Sanitised on decode.
        room_name: String,
        /// Roster revision of `members`.
        revision: u64,
        /// Current members, at most [`MAX_ROOM_DEVICES`].
        members: Vec<WireMember>,
        /// Whether the host remembers this device for later rejoins.
        remembered: bool,
    },
    /// The request was refused.
    Denied {
        /// Why.
        code: WireErrorCode,
    },
}

/// Messages on the pairing protocol, ALPN `yoink-pair/1` only. `Debug`
/// redacts the key exchange values (invariant I6).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairMessage {
    /// The sender's `Hello`.
    Hello(Hello),
    /// The sender refuses the peer's `Hello`.
    HelloReject {
        /// Why.
        code: WireErrorCode,
        /// The sender's version, so the peer can explain the mismatch.
        local_version: ProtocolVersion,
    },
    /// A SPAKE2 message: one compressed Ed25519 point plus its side byte.
    SpakeMsg {
        /// The raw SPAKE2 message, encoded as 33 bytes with no prefix.
        #[serde(with = "bytes33")]
        payload: [u8; 33],
    },
    /// HMAC-SHA256 key confirmation.
    KeyConfirm {
        /// The MAC.
        mac: [u8; 32],
    },
    /// The final result.
    Outcome(PairOutcome),
}

impl fmt::Debug for PairMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = format_args!("<redacted>");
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
            Self::SpakeMsg { .. } => f
                .debug_struct("SpakeMsg")
                .field("payload", &redacted)
                .finish(),
            Self::KeyConfirm { .. } => f
                .debug_struct("KeyConfirm")
                .field("mac", &redacted)
                .finish(),
            Self::Outcome(outcome) => f.debug_tuple("Outcome").field(outcome).finish(),
        }
    }
}

/// Set in a `ClipboardOffer`'s `session`: the receiver's user, whose
/// cursor is or was on the sender's PC, made this copy there (ADR 0017).
/// Without it the copy is the sender's user's own. Builds up to 22 ignore
/// the field.
pub const CLIPBOARD_OFFER_YOURS: u32 = 1 << 31;

/// Text inlined in a `ClipboardOffer`. `Debug` is redacted (I6):
/// clipboard contents are never logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardText(
    /// The payload; at most [`CLIPBOARD_TEXT_INLINE_MAX`] bytes.
    pub String,
);

impl fmt::Debug for ClipboardText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Messages on the control protocol, ALPN `yoink/1` only. Not `Eq`:
/// `LayoutSync` carries `f32` diagram positions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    /// The sender's `Hello`.
    Hello(Hello),
    /// The sender refuses the peer's `Hello`.
    HelloReject {
        /// Why.
        code: WireErrorCode,
        /// The sender's version, so the peer can explain the mismatch.
        local_version: ProtocolVersion,
    },
    /// A device asks the host to join a room.
    JoinRequest {
        /// The room to join.
        room_id: RoomId,
        /// The device asking.
        device: WireDeviceInfo,
    },
    /// The host's answer to a `JoinRequest`.
    JoinDecision(JoinDecision),
    /// The host's full roster, sent whenever it changes.
    RosterSync {
        /// Increases with every change; older revisions are ignored.
        revision: u64,
        /// The room.
        room_id: RoomId,
        /// The room's display name. Sanitised on decode.
        room_name: String,
        /// Current members, at most [`MAX_ROOM_DEVICES`].
        members: Vec<WireMember>,
    },
    /// The sender leaves the room.
    LeaveRoom,
    /// The host removed a member.
    MemberRemoved {
        /// The member removed.
        device: DeviceId,
        /// Why.
        reason: WireErrorCode,
    },
    /// The host closed the room.
    RoomClosed,
    /// Keep-alive request.
    Ping {
        /// Echoed in the `Pong`.
        seq: u64,
    },
    /// Keep-alive answer.
    Pong {
        /// The `seq` of the `Ping` answered.
        seq: u64,
    },
    /// The sender reports an error and will close the connection.
    Error {
        /// Why.
        code: WireErrorCode,
    },
    /// A member reports its monitors to the host; the host relays reports
    /// (its own and other members') to every member so all sides build the
    /// same display map.
    DisplayReport {
        /// Whose monitors these are. On a member's report this is the
        /// sender; on host relays it names the owning member.
        device: DeviceId,
        /// Increases per reporting device; a stale report is ignored.
        generation: u64,
        /// At most [`MAX_MONITORS_PER_DEVICE`](crate::MAX_MONITORS_PER_DEVICE).
        monitors: Vec<WireMonitor>,
    },
    /// The host's full layout, a complete replacement (host to members
    /// only).
    LayoutSync {
        /// Increases with every accepted change; older revisions are
        /// ignored.
        revision: u64,
        /// The whole layout.
        layout: WireLayout,
    },
    /// The host's succession record (host to `MIGRATION` members only).
    RoomSuccession(WireSuccession),
    /// The host leaves and names who takes over (host to `MIGRATION`
    /// members only).
    HostHandover {
        /// The device taking over.
        successor: DeviceId,
        /// The roster revision the choice was made from.
        revision: u64,
    },
    /// Reply to a `JoinRequest` from a room member: "I don't host this
    /// room; `host` does." Sent instead of `Denied`, then the link is
    /// closed (`MIGRATION` peers only).
    HostIs {
        /// The room asked for.
        room_id: RoomId,
        /// Who hosts it.
        host: DeviceId,
    },
    /// A member's receipt for the `LayoutSync` it just adopted, so the
    /// host's Sync button can say who has the layout (member to host).
    LayoutAck {
        /// The adopted layout revision.
        revision: u64,
    },
    /// A clipboard change on the sender, offered to the session peer
    /// (phase 4, spec 3.6 "offers" on control): `formats` lists wire
    /// format ids with their byte sizes, `text` the payload when it is
    /// small enough to inline. `offer_id` is unguessable (I7): a
    /// `ClipboardFetch` is only served for an id the offerer has live.
    ClipboardOffer {
        /// The offer's unguessable id.
        offer_id: u64,
        /// The control session the offer belongs to, with
        /// [`CLIPBOARD_OFFER_YOURS`] set when the receiver's own user
        /// made the copy here.
        session: u32,
        /// `(wire format id, byte size)` pairs, at most
        /// [`CLIPBOARD_OFFER_FORMATS_MAX`], each size at most
        /// [`CLIPBOARD_FETCH_MAX`], but for [`CLIPBOARD_FILES`].
        formats: Vec<(u8, u64)>,
        /// The text payload inlined (≤ [`CLIPBOARD_TEXT_INLINE_MAX`]).
        text: Option<ClipboardText>,
    },
    /// A newer local copy supersedes `offer_id`; fetches for it get
    /// `ClipboardGone`.
    ClipboardRevoke {
        /// The offer revoked.
        offer_id: u64,
    },
    /// The session peer asks for `format` of `offer_id`; the offerer
    /// answers by opening a clipboard-fetch channel carrying it.
    ClipboardFetch {
        /// The offer asked for.
        offer_id: u64,
        /// The wire format id wanted.
        format: u8,
    },
    /// The fetch cannot be served: the offer is stale or its data gone.
    ClipboardGone {
        /// The offer that failed.
        offer_id: u64,
    },
    /// The sender's user wants the receiver to have some files. It may ask for them as
    /// `id` on a file-transfer channel, and puts them into its Downloads folder
    /// (`SEND` peers only).
    TakeFiles {
        /// The unguessable id they are on offer by, to this peer alone (I7).
        id: u64,
    },
    /// The user of the receiver takes no files from the sender.
    FilesRefused {
        /// The id in `TakeFiles`.
        id: u64,
    },
    /// The sender's user has moved a PC on the desk, so the room is to have this layout
    /// (member to an `ARRANGE` host only). The host answers with `LayoutSync`: with a new
    /// revision if it takes it, and with the one it has if not.
    LayoutWish {
        /// The revision that this changes.
        base_revision: u64,
        /// The whole new layout.
        layout: WireLayout,
    },
    /// Whether a member's sharing is paused (minor 13): a member tells the
    /// host its own state once after joining and on every change; the host
    /// relays it to the room and says the states a joiner has missed. Only
    /// ever sent to peers advertising [`crate::Capabilities::STATUS`], and
    /// nowhere else does the state ride. Like every newer message it stands at
    /// the end: on the wire a message is its place in this list.
    MemberStatus {
        /// Whose state this is. A member only ever names itself; the host
        /// may name every member.
        device: DeviceId,
        /// Whether its sharing is paused.
        sharing_paused: bool,
    },
    /// The code that a new PC types in now, so that it can be read at every PC of the
    /// room (minor 14). The host tells it to approved members advertising
    /// [`crate::Capabilities::CODE`] only, and again whenever there is another one.
    /// Whoever types it in still has to be let in at the host.
    RoomCode {
        /// `None` while nobody can pair.
        code: Option<WireCode>,
    },
}

/// A pairing code on its way to a member. It is never to be seen in a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCode(pub [u8; 6]);

impl fmt::Debug for WireCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireCode(<redacted>)")
    }
}

impl ControlMessage {
    /// Checks the protocol limits (invariant I8): names at most
    /// [`MAX_NAME_CHARS`] characters, at most [`MAX_ROOM_DEVICES`]
    /// members and [`MAX_MEMBER_ADDRS`] addresses per member, the
    /// monitor, link and position bounds of the layout messages, and the
    /// candidate and remembered-device bounds of `RoomSuccession`.
    pub fn check_limits(&self) -> Result<(), CodecError> {
        match self {
            Self::Hello(hello) => check_name(&hello.device.name),
            Self::JoinRequest { device, .. } => check_name(&device.name),
            Self::JoinDecision(JoinDecision::Approved {
                room_name, members, ..
            })
            | Self::RosterSync {
                room_name, members, ..
            } => check_name(room_name).and_then(|()| check_members(members)),
            Self::DisplayReport { monitors, .. } => check_monitors(monitors),
            Self::LayoutSync { layout, .. } | Self::LayoutWish { layout, .. } => {
                check_layout(layout)
            }
            Self::RoomSuccession(record) => check_succession(record),
            Self::ClipboardOffer { formats, text, .. } => {
                check_clipboard_offer(formats, text.as_ref())
            }
            Self::RoomCode { code: Some(code) } if !code.0.iter().all(u8::is_ascii_digit) => {
                Err(CodecError::Invalid("no such code"))
            }
            Self::RoomCode { .. }
            | Self::MemberStatus { .. }
            | Self::HelloReject { .. }
            | Self::JoinDecision(JoinDecision::Denied { .. })
            | Self::LeaveRoom
            | Self::MemberRemoved { .. }
            | Self::RoomClosed
            | Self::Ping { .. }
            | Self::Pong { .. }
            | Self::Error { .. }
            | Self::HostHandover { .. }
            | Self::HostIs { .. }
            | Self::LayoutAck { .. }
            | Self::ClipboardRevoke { .. }
            | Self::ClipboardFetch { .. }
            | Self::ClipboardGone { .. }
            | Self::TakeFiles { .. }
            | Self::FilesRefused { .. } => Ok(()),
        }
    }

    /// [`check_limits`](Self::check_limits), then sanitises every name in
    /// place, replacing names left empty with the defaults.
    pub fn validate(&mut self) -> Result<(), CodecError> {
        self.check_limits()?;
        match self {
            Self::Hello(hello) => sanitize_device(&mut hello.device),
            Self::JoinRequest { device, .. } => sanitize_device(device),
            Self::JoinDecision(JoinDecision::Approved {
                room_name, members, ..
            })
            | Self::RosterSync {
                room_name, members, ..
            } => {
                *room_name = sanitize_name_or_default(room_name, DEFAULT_ROOM_NAME);
                for member in members {
                    sanitize_device(&mut member.device);
                }
            }
            Self::RoomSuccession(record) => sanitize_device(&mut record.original_host),
            _ => {}
        }
        Ok(())
    }
}

impl PairMessage {
    /// Checks the protocol limits (invariant I8): the device name is at
    /// most [`MAX_NAME_CHARS`] characters.
    pub fn check_limits(&self) -> Result<(), CodecError> {
        match self {
            Self::Hello(hello) => check_name(&hello.device.name),
            Self::HelloReject { .. }
            | Self::SpakeMsg { .. }
            | Self::KeyConfirm { .. }
            | Self::Outcome(_) => Ok(()),
        }
    }

    /// [`check_limits`](Self::check_limits), then sanitises the device
    /// name in place.
    pub fn validate(&mut self) -> Result<(), CodecError> {
        self.check_limits()?;
        if let Self::Hello(hello) = self {
            sanitize_device(&mut hello.device);
        }
        Ok(())
    }
}

/// Rejects names longer than [`MAX_NAME_CHARS`] characters.
pub(crate) fn check_name(name: &str) -> Result<(), CodecError> {
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(CodecError::Invalid("name too long"));
    }
    Ok(())
}

/// Checks the member count, then each member's name and address count.
fn check_members(members: &[WireMember]) -> Result<(), CodecError> {
    if members.len() > MAX_ROOM_DEVICES {
        return Err(CodecError::Invalid("too many members"));
    }
    for member in members {
        check_name(&member.device.name)?;
        if member.addrs.len() > MAX_MEMBER_ADDRS {
            return Err(CodecError::Invalid("too many addresses"));
        }
    }
    Ok(())
}

/// Checks a clipboard offer's bounds: the format list, each advertised
/// size, and the inlined text (I8 — bounded before the engine sees it).
/// Unknown format ids pass: a newer peer's formats are simply not
/// fetched.
fn check_clipboard_offer(
    formats: &[(u8, u64)],
    text: Option<&ClipboardText>,
) -> Result<(), CodecError> {
    if formats.len() > CLIPBOARD_OFFER_FORMATS_MAX {
        return Err(CodecError::Invalid("too many clipboard formats"));
    }
    if formats
        .iter()
        .any(|(id, size)| *id != CLIPBOARD_FILES && *size > CLIPBOARD_FETCH_MAX as u64)
    {
        return Err(CodecError::Invalid("clipboard format too large"));
    }
    if text.is_some_and(|t| t.0.len() > CLIPBOARD_TEXT_INLINE_MAX) {
        return Err(CodecError::Invalid("clipboard text too large"));
    }
    Ok(())
}

/// Checks a succession record's counts, then that no candidate and no
/// remembered id appears twice. The lists are bounded before they are
/// compared, so the pairwise checks stay small.
fn check_succession(record: &WireSuccession) -> Result<(), CodecError> {
    check_name(&record.original_host.name)?;
    if record.original_host_addrs.len() > MAX_MEMBER_ADDRS {
        return Err(CodecError::Invalid("too many addresses"));
    }
    if record.candidates.len() > MAX_SUCCESSION_CANDIDATES {
        return Err(CodecError::Invalid("too many candidates"));
    }
    if has_duplicate(&record.candidates, |id| *id) {
        return Err(CodecError::Invalid("duplicate candidate"));
    }
    if record.remembered.len() > MAX_INHERITED_REMEMBERED {
        return Err(CodecError::Invalid("too many remembered devices"));
    }
    if has_duplicate(&record.remembered, |r| r.id) {
        return Err(CodecError::Invalid("duplicate remembered device"));
    }
    Ok(())
}

/// Whether two items share a key. Quadratic; only for bounded lists.
fn has_duplicate<T, K: PartialEq>(items: &[T], key: impl Fn(&T) -> K) -> bool {
    items.iter().enumerate().any(|(i, a)| {
        let a = key(a);
        items.iter().skip(i + 1).any(|b| key(b) == a)
    })
}

/// Sanitises a device name, falling back to [`DEFAULT_DEVICE_NAME`].
pub(crate) fn sanitize_device(device: &mut WireDeviceInfo) {
    device.name = sanitize_name_or_default(&device.name, DEFAULT_DEVICE_NAME);
}

/// Serde for `[u8; 33]`, which serde does not implement (it stops at 32).
/// Encoded as a fixed-size tuple, so postcard writes exactly 33 raw bytes
/// with no length prefix, the same as serde's own arrays.
mod bytes33 {
    use std::fmt;

    use serde::de::{self, SeqAccess, Visitor};
    use serde::ser::SerializeTuple;
    use serde::{Deserializer, Serializer};

    /// The array length.
    const LEN: usize = 33;

    pub(super) fn serialize<S: Serializer>(bytes: &[u8; LEN], s: S) -> Result<S::Ok, S::Error> {
        let mut tuple = s.serialize_tuple(LEN)?;
        for byte in bytes {
            tuple.serialize_element(byte)?;
        }
        tuple.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; LEN], D::Error> {
        d.deserialize_tuple(LEN, BytesVisitor)
    }

    /// Reads exactly `LEN` bytes from a tuple.
    struct BytesVisitor;

    impl<'de> Visitor<'de> for BytesVisitor {
        type Value = [u8; LEN];

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{LEN} bytes")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = [0u8; LEN];
            for (i, byte) in out.iter_mut().enumerate() {
                *byte = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(i, &self))?;
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn hello(major: u16, minor: u16, caps: u64) -> Hello {
        Hello {
            version: ProtocolVersion { major, minor },
            capabilities: Capabilities(caps),
            device: WireDeviceInfo {
                id: DeviceId([1; 32]),
                cert_fp: CertFingerprint([2; 32]),
                name: "OJAS_PREDATOR".to_string(),
            },
        }
    }

    #[test]
    fn major_version_mismatch_returns_incompatible_version_error() {
        let newer = hello(2, 0, 0b11);
        assert_eq!(
            newer.check_compatible(ProtocolVersion::V1, Capabilities(0b11)),
            Err(WireErrorCode::IncompatibleVersion {
                peer_major: 2,
                supported_major: 1
            })
        );
        let older = hello(0, 9, 0b11);
        assert_eq!(
            older.check_compatible(ProtocolVersion::V1, Capabilities(0b11)),
            Err(WireErrorCode::IncompatibleVersion {
                peer_major: 0,
                supported_major: 1
            })
        );
        let local = ProtocolVersion { major: 3, minor: 1 };
        assert_eq!(
            hello(1, 1, 0).check_compatible(local, Capabilities(0)),
            Err(WireErrorCode::IncompatibleVersion {
                peer_major: 1,
                supported_major: 3
            })
        );
    }

    #[test]
    fn minor_version_difference_succeeds_and_intersects_capabilities() {
        let peer = hello(1, 7, 0b0110);
        assert_eq!(
            peer.check_compatible(ProtocolVersion::V1, Capabilities(0b0011)),
            Ok(Capabilities(0b0010))
        );
        let local = ProtocolVersion { major: 1, minor: 3 };
        assert_eq!(
            hello(1, 0, u64::MAX).check_compatible(local, Capabilities(0b1000)),
            Ok(Capabilities(0b1000))
        );
        assert_eq!(
            hello(1, 0, 0b1).check_compatible(ProtocolVersion::V1, Capabilities(0)),
            Ok(Capabilities(0))
        );
    }

    #[test]
    fn protocol_minor_2_advertises_migration_and_1_1_compatible() {
        // Host migration made V1 minor 2; input sharing made it minor 3,
        // floor control minor 4, clipboard sharing minor 5, files minor 6
        // (see ids::tests).
        assert_eq!(ProtocolVersion::V1.minor, 14);
        // A distinct flag from layout sync.
        assert_eq!(Capabilities::MIGRATION, Capabilities(0b10));
        assert_eq!(
            Capabilities::MIGRATION.intersection(Capabilities::LAYOUT),
            Capabilities::default()
        );
        let both = Capabilities(Capabilities::LAYOUT.0 | Capabilities::MIGRATION.0);
        // A 1.1 peer (layout only) is still accepted, and the shared set
        // leaves migration out: it must never be sent the new variants.
        let shared =
            hello(1, 1, Capabilities::LAYOUT.0).check_compatible(ProtocolVersion::V1, both);
        assert_eq!(shared, Ok(Capabilities::LAYOUT));
        assert!(!shared.unwrap().contains(Capabilities::MIGRATION));
        // A peer still on minor 0 is accepted too.
        assert_eq!(
            hello(1, 0, 0b1).check_compatible(ProtocolVersion::V1, both),
            Ok(Capabilities::LAYOUT)
        );
        // Two 1.2 peers share both flags.
        assert_eq!(
            hello(1, 2, both.0).check_compatible(ProtocolVersion::V1, both),
            Ok(both)
        );
        // A 1.2 peer checked by a 1.1 device: migration is dropped.
        let old_local = ProtocolVersion { major: 1, minor: 1 };
        assert_eq!(
            hello(1, 2, both.0).check_compatible(old_local, Capabilities::LAYOUT),
            Ok(Capabilities::LAYOUT)
        );
        // A peer advertising nothing gets the empty set back.
        assert_eq!(
            hello(1, 9, 0).check_compatible(ProtocolVersion::V1, both),
            Ok(Capabilities::default())
        );
    }

    fn wire_id(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    /// A record at every limit: 4 candidates, 32 remembered devices, 16
    /// addresses and a 64-character name.
    fn full_succession() -> WireSuccession {
        WireSuccession {
            revision: u64::MAX,
            original_host: WireDeviceInfo {
                id: wire_id(1),
                cert_fp: CertFingerprint([0xf1; 32]),
                name: "\u{e9}".repeat(MAX_NAME_CHARS),
            },
            original_host_addrs: (0..MAX_MEMBER_ADDRS)
                .map(|i| {
                    let ip = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, i as u16);
                    SocketAddr::from((ip, u16::MAX))
                })
                .collect(),
            candidates: (2..2 + MAX_SUCCESSION_CANDIDATES as u8)
                .map(wire_id)
                .collect(),
            remembered: (0..MAX_INHERITED_REMEMBERED as u8)
                .map(|n| WireRememberedDevice {
                    id: DeviceId([0x80 | n; 32]),
                    cert_fp: CertFingerprint([0xff - n; 32]),
                })
                .collect(),
        }
    }

    fn assert_roundtrips(msg: &ControlMessage) {
        let framed = crate::encode_control(msg).unwrap();
        let (decoded, rest) = crate::decode_control_frame(&framed).unwrap();
        assert!(rest.is_empty());
        assert_eq!(&decoded, msg);
    }

    /// Asserts `msg` is rejected by `check_limits`, the encoder and, when
    /// a misbehaving peer serialises it raw, by both decoders.
    fn assert_rejected_everywhere(msg: &ControlMessage, err: CodecError) {
        assert_eq!(msg.check_limits(), Err(err.clone()));
        assert_eq!(crate::encode_control(msg), Err(err.clone()));
        let raw = postcard::to_allocvec(msg).unwrap();
        assert_eq!(crate::decode_control_payload(&raw), Err(err.clone()));
        let mut framed = u32::try_from(raw.len()).unwrap().to_be_bytes().to_vec();
        framed.extend_from_slice(&raw);
        assert_eq!(
            crate::decode_control_frame(&framed).map(|(m, _)| m),
            Err(err)
        );
    }

    #[test]
    fn room_succession_roundtrip_and_limits() {
        assert_eq!(MAX_SUCCESSION_CANDIDATES, 4);
        assert_eq!(MAX_INHERITED_REMEMBERED, 32);
        let full = ControlMessage::RoomSuccession(full_succession());
        assert_roundtrips(&full);
        // The worst case fits a frame with lots of room to spare.
        let framed = crate::encode_control(&full).unwrap();
        assert!(framed.len() < 4 * 1024, "{} bytes", framed.len());
        // An empty record is valid too.
        let empty = ControlMessage::RoomSuccession(WireSuccession {
            revision: 0,
            original_host: WireDeviceInfo {
                id: wire_id(1),
                cert_fp: CertFingerprint([1; 32]),
                name: "Host".into(),
            },
            original_host_addrs: vec![],
            candidates: vec![],
            remembered: vec![],
        });
        assert_roundtrips(&empty);

        // The original host's name is sanitised on decode, falling back
        // to the default when nothing is left.
        let named = |name: &str| {
            let mut record = full_succession();
            record.original_host.name = name.into();
            ControlMessage::RoomSuccession(record)
        };
        let framed = crate::encode_control(&named("\u{202E}Desk\n")).unwrap();
        assert_eq!(
            crate::decode_control_frame(&framed).unwrap().0,
            named("Desk")
        );
        let framed = crate::encode_control(&named("\u{7} ")).unwrap();
        assert_eq!(
            crate::decode_control_frame(&framed).unwrap().0,
            named(DEFAULT_DEVICE_NAME)
        );
        let mut msg = named(" Desk\u{200F} ");
        msg.validate().unwrap();
        assert_eq!(msg, named("Desk"));
    }

    #[test]
    fn room_succession_over_limits_rejected() {
        let with = |change: &dyn Fn(&mut WireSuccession)| {
            let mut record = full_succession();
            change(&mut record);
            ControlMessage::RoomSuccession(record)
        };
        // 5 candidates.
        assert_rejected_everywhere(
            &with(&|r| r.candidates.push(wire_id(9))),
            CodecError::Invalid("too many candidates"),
        );
        // A duplicate candidate, in an otherwise short list.
        assert_rejected_everywhere(
            &with(&|r| r.candidates = vec![wire_id(2), wire_id(3), wire_id(2)]),
            CodecError::Invalid("duplicate candidate"),
        );
        // 33 remembered devices.
        assert_rejected_everywhere(
            &with(&|r| {
                r.remembered.push(WireRememberedDevice {
                    id: wire_id(9),
                    cert_fp: CertFingerprint([9; 32]),
                });
            }),
            CodecError::Invalid("too many remembered devices"),
        );
        // A duplicate remembered device, even with another certificate.
        assert_rejected_everywhere(
            &with(&|r| {
                let mut twin = r.remembered[0].clone();
                twin.cert_fp = CertFingerprint([0; 32]);
                r.remembered[5] = twin;
            }),
            CodecError::Invalid("duplicate remembered device"),
        );
        // 17 addresses.
        assert_rejected_everywhere(
            &with(&|r| {
                r.original_host_addrs
                    .push(SocketAddr::from(([10, 0, 0, 1], 1)));
            }),
            CodecError::Invalid("too many addresses"),
        );
        // A name one character too long.
        assert_rejected_everywhere(
            &with(&|r| r.original_host.name = "n".repeat(MAX_NAME_CHARS + 1)),
            CodecError::Invalid("name too long"),
        );
    }

    #[test]
    fn host_handover_and_host_is_roundtrip() {
        let handover = ControlMessage::HostHandover {
            successor: wire_id(3),
            revision: 42,
        };
        let host_is = ControlMessage::HostIs {
            room_id: RoomId([7; 16]),
            host: wire_id(4),
        };
        let succession = ControlMessage::RoomSuccession(full_succession());
        for msg in [&handover, &host_is, &succession] {
            assert_eq!(msg.check_limits(), Ok(()));
            assert_roundtrips(msg);
        }
        // The new variants are appended after `LayoutSync` (index 12), so
        // every older variant keeps its index.
        for (msg, index) in [(&succession, 13u8), (&handover, 14), (&host_is, 15)] {
            assert_eq!(postcard::to_allocvec(msg).unwrap()[0], index);
        }
        assert_eq!(
            postcard::to_allocvec(&ControlMessage::RoomClosed).unwrap(),
            [7]
        );
        // And so for the newest of all: alpha.4 ends with the message before it.
        let status = ControlMessage::MemberStatus {
            device: DeviceId([5; 32]),
            sharing_paused: true,
        };
        assert_roundtrips(&status);
        assert_eq!(postcard::to_allocvec(&status).unwrap()[0], 24);
        let code = |digits| ControlMessage::RoomCode {
            code: Some(WireCode(digits)),
        };
        assert_roundtrips(&code(*b"135791"));
        assert_roundtrips(&ControlMessage::RoomCode { code: None });
        assert_eq!(postcard::to_allocvec(&code(*b"135791")).unwrap()[0], 25);
        assert!(!format!("{:?}", code(*b"135791")).contains("49"));
        assert_rejected_everywhere(&code(*b"13579x"), CodecError::Invalid("no such code"));
        // Truncated bodies are decode errors, never panics.
        let raw = postcard::to_allocvec(&host_is).unwrap();
        assert_eq!(
            crate::decode_control_payload(&raw[..raw.len() - 1]),
            Err(CodecError::Decode)
        );
    }

    #[test]
    fn pair_message_debug_redacts_spake_payload_and_mac() {
        let spake = PairMessage::SpakeMsg {
            payload: [0xab; 33],
        };
        assert_eq!(format!("{spake:?}"), "SpakeMsg { payload: <redacted> }");
        let confirm = PairMessage::KeyConfirm { mac: [0xcd; 32] };
        assert_eq!(format!("{confirm:?}"), "KeyConfirm { mac: <redacted> }");
        for msg in [&spake, &confirm] {
            let pretty = format!("{msg:#?}");
            assert!(pretty.contains("<redacted>"));
            // Neither the decimal nor the hex form of the bytes leaks.
            for leak in ["171", "205", "ab", "cd"] {
                assert!(!pretty.contains(leak), "{leak} leaked in {pretty}");
            }
        }

        // Other variants print normally.
        let outcome = PairMessage::Outcome(PairOutcome::LockedOut {
            retry_after_secs: 30,
        });
        assert_eq!(
            format!("{outcome:?}"),
            "Outcome(LockedOut { retry_after_secs: 30 })"
        );
        let reject = PairMessage::HelloReject {
            code: WireErrorCode::PairingExpired,
            local_version: ProtocolVersion::V1,
        };
        assert_eq!(
            format!("{reject:?}"),
            "HelloReject { code: PairingExpired, local_version: ProtocolVersion { major: 1, minor: 14 } }"
        );
        let hello = format!("{:?}", PairMessage::Hello(hello(1, 0, 0)));
        assert!(hello.starts_with("Hello(Hello {"), "{hello}");
        assert!(hello.contains("OJAS_PREDATOR"), "{hello}");
    }
    #[test]
    fn clipboard_offer_roundtrips_and_debug_redacts_text() {
        assert_roundtrips(&ControlMessage::TakeFiles { id: u64::MAX });
        assert_roundtrips(&ControlMessage::FilesRefused { id: 7 });
        let offer = ControlMessage::ClipboardOffer {
            offer_id: 0x9E37_5B1C_D4F2_A8E0,
            session: 3,
            formats: vec![(1, 12), (4, 1_048_576)],
            text: Some(ClipboardText("hunter2".to_owned())),
        };
        assert_roundtrips(&offer);
        // No text is inlined for a deferred-only offer.
        assert_roundtrips(&ControlMessage::ClipboardOffer {
            offer_id: 1,
            session: 0,
            formats: vec![(4, 9_999)],
            text: None,
        });
        assert_roundtrips(&ControlMessage::ClipboardRevoke { offer_id: 7 });
        assert_roundtrips(&ControlMessage::ClipboardFetch {
            offer_id: 7,
            format: 4,
        });
        assert_roundtrips(&ControlMessage::ClipboardGone { offer_id: 7 });
        // I6: the inlined payload never reaches Debug output.
        let dump = format!("{offer:?}");
        assert!(!dump.contains("hunter2"), "{dump}");
    }

    #[test]
    fn clipboard_offer_over_limits_rejected() {
        let offer =
            |formats: Vec<(u8, u64)>, text: Option<String>| ControlMessage::ClipboardOffer {
                offer_id: 1,
                session: 0,
                formats,
                text: text.map(ClipboardText),
            };
        // Nine formats.
        assert_rejected_everywhere(
            &offer(vec![(1, 0); CLIPBOARD_OFFER_FORMATS_MAX + 1], None),
            CodecError::Invalid("too many clipboard formats"),
        );
        // An advertised size over the fetch cap.
        assert_rejected_everywhere(
            &offer(vec![(4, CLIPBOARD_FETCH_MAX as u64 + 1)], None),
            CodecError::Invalid("clipboard format too large"),
        );
        // Inlined text over the inline cap.
        assert_rejected_everywhere(
            &offer(
                vec![(1, 8)],
                Some("x".repeat(CLIPBOARD_TEXT_INLINE_MAX + 1)),
            ),
            CodecError::Invalid("clipboard text too large"),
        );
        // An unknown format id passes (forward-compat: not fetched).
        assert_roundtrips(&offer(vec![(200, 16)], None));
    }
}
