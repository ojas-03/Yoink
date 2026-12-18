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
    Capabilities, CertFingerprint, CodecError, DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, DeviceId,
    MAX_MEMBER_ADDRS, MAX_NAME_CHARS, MAX_ROOM_DEVICES, ProtocolVersion, RoomId, WireLayout,
    WireMonitor, check_layout, check_monitors, sanitize_name_or_default,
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
}

impl ControlMessage {
    /// Checks the protocol limits (invariant I8): names at most
    /// [`MAX_NAME_CHARS`] characters, at most [`MAX_ROOM_DEVICES`]
    /// members and [`MAX_MEMBER_ADDRS`] addresses per member, and the
    /// monitor, link and position bounds of the layout messages.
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
            Self::LayoutSync { layout, .. } => check_layout(layout),
            Self::HelloReject { .. }
            | Self::JoinDecision(JoinDecision::Denied { .. })
            | Self::LeaveRoom
            | Self::MemberRemoved { .. }
            | Self::RoomClosed
            | Self::Ping { .. }
            | Self::Pong { .. }
            | Self::Error { .. } => Ok(()),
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
fn check_name(name: &str) -> Result<(), CodecError> {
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

/// Sanitises a device name, falling back to [`DEFAULT_DEVICE_NAME`].
fn sanitize_device(device: &mut WireDeviceInfo) {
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
    fn protocol_minor_bumped_and_old_peers_still_compatible() {
        // Phase 2 added layout sync: V1 is now minor 1.
        assert_eq!(ProtocolVersion::V1, ProtocolVersion { major: 1, minor: 1 });
        // A peer still on minor 0 is accepted: the majors match and any
        // minor is compatible. The flags both sides share come back.
        assert_eq!(
            hello(1, 0, 0b1).check_compatible(ProtocolVersion::V1, Capabilities::LAYOUT),
            Ok(Capabilities::LAYOUT)
        );
        // A peer advertising nothing gets the empty set back.
        assert_eq!(
            hello(1, 9, 0).check_compatible(ProtocolVersion::V1, Capabilities::LAYOUT),
            Ok(Capabilities::default())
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
            "HelloReject { code: PairingExpired, local_version: ProtocolVersion { major: 1, minor: 1 } }"
        );
        let hello = format!("{:?}", PairMessage::Hello(hello(1, 0, 0)));
        assert!(hello.starts_with("Hello(Hello {"), "{hello}");
        assert!(hello.contains("OJAS_PREDATOR"), "{hello}");
    }
}
