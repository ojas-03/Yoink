//! Framing: a 4-byte big-endian payload length followed by a postcard
//! payload of at most [`MAX_CONTROL_FRAME_BYTES`].
//!
//! Allocation bound (invariant I8): the length header is checked before
//! the body is read, and a payload over the limit is refused before it is
//! parsed. Postcard then pre-allocates a `Vec` or `String` for at most the
//! smaller of its declared length and the bytes left in the payload, and
//! fails a string longer than the buffer before allocating, so decoding
//! never allocates more than a small multiple of the 64 KiB frame. A
//! decoded message is checked against the protocol limits and its names
//! sanitised before it is returned.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{CodecError, ControlMessage, MAX_CONTROL_FRAME_BYTES, PairMessage};

/// Length of the frame header.
pub(crate) const HEADER_LEN: usize = 4;

/// Reads a frame header and checks the declared payload length against
/// [`MAX_CONTROL_FRAME_BYTES`]. Call this before reading or allocating the
/// body.
pub fn check_frame_len(header: [u8; HEADER_LEN]) -> Result<usize, CodecError> {
    check_frame_len_within(header, MAX_CONTROL_FRAME_BYTES)
}

/// [`check_frame_len`] against an explicit payload bound, for channels
/// with a tighter limit than [`MAX_CONTROL_FRAME_BYTES`] (the input
/// channel's [`MAX_INPUT_FRAME_BYTES`](crate::MAX_INPUT_FRAME_BYTES)).
pub fn check_frame_len_within(header: [u8; HEADER_LEN], max: usize) -> Result<usize, CodecError> {
    let len = u32::from_be_bytes(header);
    match usize::try_from(len) {
        Ok(len) if len <= max => Ok(len),
        _ => Err(CodecError::FrameTooLarge(len)),
    }
}

/// Encodes `msg` as one frame, header included, after checking its limits.
pub fn encode_control(msg: &ControlMessage) -> Result<Vec<u8>, CodecError> {
    msg.check_limits()?;
    encode_within(msg, MAX_CONTROL_FRAME_BYTES)
}

/// Decodes one control payload (without its header) and validates it.
pub fn decode_control_payload(payload: &[u8]) -> Result<ControlMessage, CodecError> {
    let mut msg: ControlMessage = decode_within(payload, MAX_CONTROL_FRAME_BYTES)?;
    msg.validate()?;
    Ok(msg)
}

/// Decodes the first control frame in `framed` and returns it with the
/// bytes that follow it.
pub fn decode_control_frame(framed: &[u8]) -> Result<(ControlMessage, &[u8]), CodecError> {
    let (payload, rest) = split_frame_within(framed, MAX_CONTROL_FRAME_BYTES)?;
    Ok((decode_control_payload(payload)?, rest))
}

/// Encodes `msg` as one frame, header included, after checking its limits.
pub fn encode_pair(msg: &PairMessage) -> Result<Vec<u8>, CodecError> {
    msg.check_limits()?;
    encode_within(msg, MAX_CONTROL_FRAME_BYTES)
}

/// Decodes one pairing payload (without its header) and validates it.
pub fn decode_pair_payload(payload: &[u8]) -> Result<PairMessage, CodecError> {
    let mut msg: PairMessage = decode_within(payload, MAX_CONTROL_FRAME_BYTES)?;
    msg.validate()?;
    Ok(msg)
}

/// Decodes the first pairing frame in `framed` and returns it with the
/// bytes that follow it.
pub fn decode_pair_frame(framed: &[u8]) -> Result<(PairMessage, &[u8]), CodecError> {
    let (payload, rest) = split_frame_within(framed, MAX_CONTROL_FRAME_BYTES)?;
    Ok((decode_pair_payload(payload)?, rest))
}

/// `len` as a `FrameTooLarge` error, saturating at `u32::MAX`.
pub(crate) fn too_large(len: usize) -> CodecError {
    CodecError::FrameTooLarge(u32::try_from(len).unwrap_or(u32::MAX))
}

/// Serialises `msg` after a header placeholder, then fills in the length.
/// The payload may be at most `max` bytes.
pub(crate) fn encode_within<T: Serialize>(msg: &T, max: usize) -> Result<Vec<u8>, CodecError> {
    let mut out =
        postcard::to_extend(msg, vec![0u8; HEADER_LEN]).map_err(|_| CodecError::Encode)?;
    let len = out.len() - HEADER_LEN;
    if len > max {
        return Err(too_large(len));
    }
    let header = u32::try_from(len).map_err(|_| too_large(len))?;
    out[..HEADER_LEN].copy_from_slice(&header.to_be_bytes());
    Ok(out)
}

/// Deserialises exactly one message filling all of `payload`. Plain
/// `postcard::from_bytes` ignores trailing bytes, so the remainder is
/// checked here. A payload over `max` is refused before it is parsed.
pub(crate) fn decode_within<T: DeserializeOwned>(
    payload: &[u8],
    max: usize,
) -> Result<T, CodecError> {
    if payload.len() > max {
        return Err(too_large(payload.len()));
    }
    match postcard::take_from_bytes(payload) {
        Ok((msg, [])) => Ok(msg),
        _ => Err(CodecError::Decode),
    }
}

/// Splits the first frame in `framed` into its payload and the bytes after
/// it. The header is checked against `max` before the body is looked at.
pub(crate) fn split_frame_within(framed: &[u8], max: usize) -> Result<(&[u8], &[u8]), CodecError> {
    let Some((header, body)) = framed.split_first_chunk::<HEADER_LEN>() else {
        return Err(CodecError::Incomplete {
            needed: HEADER_LEN - framed.len(),
        });
    };
    let len = check_frame_len_within(*header, max)?;
    if body.len() < len {
        return Err(CodecError::Incomplete {
            needed: len - body.len(),
        });
    }
    Ok(body.split_at(len))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};

    use proptest::collection::{btree_map, btree_set, vec};
    use proptest::prelude::*;

    use super::*;
    use crate::layout_wire::tests::{wire_layout, wire_monitor};
    use crate::{
        Capabilities, CertFingerprint, DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, DeviceId, Hello,
        JoinDecision, MAX_INHERITED_REMEMBERED, MAX_MEMBER_ADDRS, MAX_MONITORS_PER_DEVICE,
        MAX_NAME_CHARS, MAX_ROOM_DEVICES, MAX_SUCCESSION_CANDIDATES, PairOutcome, ProtocolVersion,
        RoomId, WireDeviceInfo, WireErrorCode, WireMember, WireRememberedDevice, WireSuccession,
        decode_input_frame, decode_input_payload, decode_motion, encode_input, encode_motion,
        sanitize_name_or_default,
    };

    /// `MAX_CONTROL_FRAME_BYTES` as a header value.
    const MAX_U32: u32 = MAX_CONTROL_FRAME_BYTES as u32;

    fn device(name: &str) -> WireDeviceInfo {
        WireDeviceInfo {
            id: DeviceId([7; 32]),
            cert_fp: CertFingerprint([9; 32]),
            name: name.to_string(),
        }
    }

    fn member(name: &str, addr_count: usize) -> WireMember {
        let addrs = (0..addr_count)
            .map(|i| SocketAddr::from(([192, 168, 1, i as u8], 4433)))
            .collect();
        WireMember {
            device: device(name),
            addrs,
            is_host: false,
            online: true,
        }
    }

    fn roster(members: Vec<WireMember>) -> ControlMessage {
        ControlMessage::RosterSync {
            revision: 3,
            room_id: RoomId([4; 16]),
            room_name: "Lounge".to_string(),
            members,
        }
    }

    fn approved(members: Vec<WireMember>) -> ControlMessage {
        ControlMessage::JoinDecision(JoinDecision::Approved {
            room_id: RoomId([4; 16]),
            room_name: "Lounge".to_string(),
            revision: 1,
            members,
            remembered: true,
        })
    }

    fn hello_msg(name: &str) -> Hello {
        Hello {
            version: ProtocolVersion::V1,
            capabilities: Capabilities(0b101),
            device: device(name),
        }
    }

    /// Prepends a big-endian length header, bypassing the encoder's checks.
    fn with_header(payload: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    /// Asserts that `msg` is rejected with `err` by the encoder and, when
    /// serialised raw by a misbehaving peer, by both decoders.
    fn assert_rejected_everywhere(msg: &ControlMessage, err: CodecError) {
        assert_eq!(encode_control(msg), Err(err.clone()));
        let raw = postcard::to_allocvec(msg).unwrap();
        assert_eq!(decode_control_payload(&raw), Err(err.clone()));
        assert_eq!(
            decode_control_frame(&with_header(&raw)).map(|(m, _)| m),
            Err(err)
        );
    }

    fn assert_roundtrips(msg: &ControlMessage) {
        let framed = encode_control(msg).unwrap();
        let (decoded, rest) = decode_control_frame(&framed).unwrap();
        assert_eq!(&decoded, msg);
        assert!(rest.is_empty());
    }

    // ---- Strategies. Names are sanitised up front so a roundtrip is exact.

    fn name(fallback: &'static str) -> impl Strategy<Value = String> {
        prop_oneof![
            "[A-Za-z0-9_ -]{0,70}",
            vec(any::<char>(), 0..80).prop_map(|cs| cs.into_iter().collect::<String>()),
        ]
        .prop_map(move |raw| sanitize_name_or_default(&raw, fallback))
    }

    fn device_info() -> impl Strategy<Value = WireDeviceInfo> {
        (
            any::<[u8; 32]>(),
            any::<[u8; 32]>(),
            name(DEFAULT_DEVICE_NAME),
        )
            .prop_map(|(id, fp, name)| WireDeviceInfo {
                id: DeviceId(id),
                cert_fp: CertFingerprint(fp),
                name,
            })
    }

    fn version() -> impl Strategy<Value = ProtocolVersion> {
        (any::<u16>(), any::<u16>()).prop_map(|(major, minor)| ProtocolVersion { major, minor })
    }

    fn hello() -> impl Strategy<Value = Hello> {
        (version(), any::<u64>(), device_info()).prop_map(|(version, caps, device)| Hello {
            version,
            capabilities: Capabilities(caps),
            device,
        })
    }

    fn room_id() -> impl Strategy<Value = RoomId> {
        any::<[u8; 16]>().prop_map(RoomId)
    }

    /// Postcard drops `flowinfo` and `scope_id`, so V6 addresses are
    /// generated with both set to zero (see `WireMember::addrs`).
    fn addr() -> impl Strategy<Value = SocketAddr> {
        prop_oneof![
            (any::<[u8; 4]>(), any::<u16>()).prop_map(SocketAddr::from),
            (any::<[u8; 16]>(), any::<u16>(), any::<u32>(), any::<u32>()).prop_map(
                |(ip, port, flowinfo, scope_id)| {
                    let raw = SocketAddrV6::new(Ipv6Addr::from(ip), port, flowinfo, scope_id);
                    SocketAddr::V6(SocketAddrV6::new(*raw.ip(), raw.port(), 0, 0))
                }
            ),
        ]
    }

    fn members() -> impl Strategy<Value = Vec<WireMember>> {
        let member = (
            device_info(),
            vec(addr(), 0..=MAX_MEMBER_ADDRS),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(|(device, addrs, is_host, online)| WireMember {
                device,
                addrs,
                is_host,
                online,
            });
        vec(member, 0..=MAX_ROOM_DEVICES)
    }

    fn error_code() -> impl Strategy<Value = WireErrorCode> {
        use WireErrorCode::*;
        prop_oneof![
            (any::<u16>(), any::<u16>()).prop_map(|(peer_major, supported_major)| {
                IncompatibleVersion {
                    peer_major,
                    supported_major,
                }
            }),
            Just(RoomFull),
            Just(JoinDenied),
            Just(JoinTimedOut),
            Just(AlreadyInRoom),
            Just(DuplicateDevice),
            Just(RemovedByHost),
            Just(RoomClosedByHost),
            Just(Unauthenticated),
            Just(PairingFailed),
            Just(PairingExpired),
            any::<u32>().prop_map(|retry_after_secs| PairingLockedOut { retry_after_secs }),
            Just(ProtocolViolation),
        ]
    }

    fn join_decision() -> impl Strategy<Value = JoinDecision> {
        prop_oneof![
            (
                room_id(),
                name(DEFAULT_ROOM_NAME),
                any::<u64>(),
                members(),
                any::<bool>()
            )
                .prop_map(|(room_id, room_name, revision, members, remembered)| {
                    JoinDecision::Approved {
                        room_id,
                        room_name,
                        revision,
                        members,
                        remembered,
                    }
                }),
            error_code().prop_map(|code| JoinDecision::Denied { code }),
        ]
    }

    /// A succession record within the limits: distinct candidates and
    /// distinct remembered ids.
    fn succession() -> impl Strategy<Value = WireSuccession> {
        (
            any::<u64>(),
            device_info(),
            vec(addr(), 0..=MAX_MEMBER_ADDRS),
            btree_set(any::<[u8; 32]>(), 0..=MAX_SUCCESSION_CANDIDATES),
            btree_map(
                any::<[u8; 32]>(),
                any::<[u8; 32]>(),
                0..=MAX_INHERITED_REMEMBERED,
            ),
        )
            .prop_map(
                |(revision, original_host, original_host_addrs, candidates, remembered)| {
                    WireSuccession {
                        revision,
                        original_host,
                        original_host_addrs,
                        candidates: candidates.into_iter().map(DeviceId).collect(),
                        remembered: remembered
                            .into_iter()
                            .map(|(id, fp)| WireRememberedDevice {
                                id: DeviceId(id),
                                cert_fp: CertFingerprint(fp),
                            })
                            .collect(),
                    }
                },
            )
    }

    fn control_message() -> impl Strategy<Value = ControlMessage> {
        use ControlMessage::*;
        prop_oneof![
            hello().prop_map(Hello),
            (error_code(), version()).prop_map(|(code, local_version)| HelloReject {
                code,
                local_version
            }),
            (room_id(), device_info())
                .prop_map(|(room_id, device)| JoinRequest { room_id, device }),
            join_decision().prop_map(JoinDecision),
            (any::<u64>(), room_id(), name(DEFAULT_ROOM_NAME), members()).prop_map(
                |(revision, room_id, room_name, members)| RosterSync {
                    revision,
                    room_id,
                    room_name,
                    members,
                }
            ),
            Just(LeaveRoom),
            (any::<[u8; 32]>(), error_code()).prop_map(|(id, reason)| MemberRemoved {
                device: DeviceId(id),
                reason,
            }),
            Just(RoomClosed),
            any::<u64>().prop_map(|seq| Ping { seq }),
            any::<u64>().prop_map(|seq| Pong { seq }),
            error_code().prop_map(|code| Error { code }),
            (
                any::<[u8; 32]>(),
                any::<u64>(),
                vec(wire_monitor(), 0..=MAX_MONITORS_PER_DEVICE)
            )
                .prop_map(|(device, generation, monitors)| DisplayReport {
                    device: DeviceId(device),
                    generation,
                    monitors,
                }),
            (any::<u64>(), wire_layout())
                .prop_map(|(revision, layout)| LayoutSync { revision, layout }),
            succession().prop_map(RoomSuccession),
            (any::<[u8; 32]>(), any::<u64>()).prop_map(|(successor, revision)| HostHandover {
                successor: DeviceId(successor),
                revision,
            }),
            (room_id(), any::<[u8; 32]>()).prop_map(|(room_id, host)| HostIs {
                room_id,
                host: DeviceId(host),
            }),
        ]
    }

    fn pair_message() -> impl Strategy<Value = PairMessage> {
        let outcome = prop_oneof![
            Just(PairOutcome::Paired),
            Just(PairOutcome::InvalidCode),
            Just(PairOutcome::Expired),
            any::<u32>().prop_map(|retry_after_secs| PairOutcome::LockedOut { retry_after_secs }),
        ];
        prop_oneof![
            hello().prop_map(PairMessage::Hello),
            (error_code(), version()).prop_map(|(code, local_version)| PairMessage::HelloReject {
                code,
                local_version
            }),
            vec(any::<u8>(), 33).prop_map(|v| PairMessage::SpakeMsg {
                payload: v.try_into().unwrap()
            }),
            any::<[u8; 32]>().prop_map(|mac| PairMessage::KeyConfirm { mac }),
            outcome.prop_map(PairMessage::Outcome),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn roundtrip_control_messages_proptest(msg in control_message()) {
            let framed = encode_control(&msg).unwrap();
            let header: [u8; 4] = framed[..4].try_into().unwrap();
            prop_assert_eq!(check_frame_len(header), Ok(framed.len() - 4));
            let (decoded, rest) = decode_control_frame(&framed).unwrap();
            prop_assert!(rest.is_empty());
            prop_assert_eq!(&decoded, &msg);
            prop_assert_eq!(decode_control_payload(&framed[4..]).unwrap(), msg);
        }

        #[test]
        fn roundtrip_pair_messages_proptest(msg in pair_message()) {
            let framed = encode_pair(&msg).unwrap();
            let header: [u8; 4] = framed[..4].try_into().unwrap();
            prop_assert_eq!(check_frame_len(header), Ok(framed.len() - 4));
            let (decoded, rest) = decode_pair_frame(&framed).unwrap();
            prop_assert!(rest.is_empty());
            prop_assert_eq!(&decoded, &msg);
            prop_assert_eq!(decode_pair_payload(&framed[4..]).unwrap(), msg);
        }
    }

    #[test]
    fn oversized_length_header_rejected_before_allocation() {
        for len in [u32::MAX, MAX_U32 + 1] {
            let header = len.to_be_bytes();
            assert_eq!(check_frame_len(header), Err(CodecError::FrameTooLarge(len)));
            // Only the header is supplied: the body is never read or allocated.
            assert_eq!(
                decode_control_frame(&header).map(|(m, _)| m),
                Err(CodecError::FrameTooLarge(len))
            );
            assert_eq!(
                decode_pair_frame(&header).map(|(m, _)| m),
                Err(CodecError::FrameTooLarge(len))
            );
        }
        assert_eq!(
            check_frame_len(MAX_U32.to_be_bytes()),
            Ok(MAX_CONTROL_FRAME_BYTES)
        );
        assert_eq!(check_frame_len([0; 4]), Ok(0));
        // Big-endian: the last byte is the least significant.
        assert_eq!(check_frame_len([0, 0, 1, 2]), Ok(258));
        // A maximal header with no body asks for more bytes.
        assert_eq!(
            decode_control_frame(&MAX_U32.to_be_bytes()).map(|(m, _)| m),
            Err(CodecError::Incomplete {
                needed: MAX_CONTROL_FRAME_BYTES
            })
        );
        // The payload decoders refuse oversized input before parsing it.
        let big = vec![0u8; MAX_CONTROL_FRAME_BYTES + 1];
        assert_eq!(
            decode_control_payload(&big),
            Err(CodecError::FrameTooLarge(MAX_U32 + 1))
        );
        assert_eq!(
            decode_pair_payload(&big),
            Err(CodecError::FrameTooLarge(MAX_U32 + 1))
        );
    }

    #[test]
    fn truncated_header_and_truncated_body_return_incomplete() {
        let control = encode_control(&ControlMessage::Hello(hello_msg("desk"))).unwrap();
        let pair = encode_pair(&PairMessage::SpakeMsg { payload: [5; 33] }).unwrap();
        for cut in 0..4 {
            let need = CodecError::Incomplete { needed: 4 - cut };
            assert_eq!(
                decode_control_frame(&control[..cut]).map(|(m, _)| m),
                Err(need.clone())
            );
            assert_eq!(decode_pair_frame(&pair[..cut]).map(|(m, _)| m), Err(need));
        }
        for cut in 4..control.len() {
            let need = CodecError::Incomplete {
                needed: control.len() - cut,
            };
            assert_eq!(
                decode_control_frame(&control[..cut]).map(|(m, _)| m),
                Err(need)
            );
        }
        for cut in 4..pair.len() {
            let need = CodecError::Incomplete {
                needed: pair.len() - cut,
            };
            assert_eq!(decode_pair_frame(&pair[..cut]).map(|(m, _)| m), Err(need));
        }
        // A complete frame whose payload is itself cut short fails to decode.
        let payload = &control[4..];
        let short = &payload[..payload.len() - 1];
        assert_eq!(decode_control_payload(short), Err(CodecError::Decode));
        assert_eq!(
            decode_control_frame(&with_header(short)).map(|(m, _)| m),
            Err(CodecError::Decode)
        );
        assert_eq!(decode_control_payload(&[]), Err(CodecError::Decode));
        assert_eq!(decode_pair_payload(&[]), Err(CodecError::Decode));
    }

    #[test]
    fn trailing_bytes_in_payload_rejected() {
        let mut payload = postcard::to_allocvec(&ControlMessage::Ping { seq: 1 }).unwrap();
        assert_eq!(
            decode_control_payload(&payload),
            Ok(ControlMessage::Ping { seq: 1 })
        );
        payload.push(0);
        // Plain `postcard::from_bytes` would accept this; the codec must not.
        assert!(postcard::from_bytes::<ControlMessage>(&payload).is_ok());
        assert_eq!(decode_control_payload(&payload), Err(CodecError::Decode));
        assert_eq!(
            decode_control_frame(&with_header(&payload)).map(|(m, _)| m),
            Err(CodecError::Decode)
        );

        let mut payload =
            postcard::to_allocvec(&PairMessage::Outcome(PairOutcome::Paired)).unwrap();
        payload.extend_from_slice(&[1, 2, 3]);
        assert_eq!(decode_pair_payload(&payload), Err(CodecError::Decode));
        assert_eq!(
            decode_pair_frame(&with_header(&payload)).map(|(m, _)| m),
            Err(CodecError::Decode)
        );
    }

    #[test]
    fn unknown_enum_variant_rejected_as_decode_error() {
        // Variant index 200 as a varint.
        assert_eq!(
            decode_control_payload(&[0xc8, 0x01]),
            Err(CodecError::Decode)
        );
        assert_eq!(decode_pair_payload(&[0xc8, 0x01]), Err(CodecError::Decode));
        assert_eq!(
            decode_control_frame(&with_header(&[0xc8, 0x01])).map(|(m, _)| m),
            Err(CodecError::Decode)
        );
        assert_eq!(
            decode_pair_frame(&with_header(&[0xc8, 0x01])).map(|(m, _)| m),
            Err(CodecError::Decode)
        );
        // One past the last variant.
        assert_eq!(decode_control_payload(&[16]), Err(CodecError::Decode));
        assert_eq!(decode_pair_payload(&[5]), Err(CodecError::Decode));
        // Unknown nested variants: an error code and a pairing outcome.
        assert_eq!(
            decode_control_payload(&[10, 1]),
            Ok(ControlMessage::Error {
                code: WireErrorCode::RoomFull
            })
        );
        assert_eq!(decode_control_payload(&[10, 13]), Err(CodecError::Decode));
        assert_eq!(
            decode_pair_payload(&[4, 0]),
            Ok(PairMessage::Outcome(PairOutcome::Paired))
        );
        assert_eq!(decode_pair_payload(&[4, 4]), Err(CodecError::Decode));
        // An overlong varint is rejected too.
        assert_eq!(
            decode_control_payload(&[0xff, 0xff, 0xff, 0xff, 0xff, 0x01]),
            Err(CodecError::Decode)
        );
    }

    #[test]
    fn roster_exceeding_five_members_rejected_by_validation() {
        let five = || {
            (0..MAX_ROOM_DEVICES)
                .map(|_| member("m", 1))
                .collect::<Vec<_>>()
        };
        let six = || {
            (0..=MAX_ROOM_DEVICES)
                .map(|_| member("m", 1))
                .collect::<Vec<_>>()
        };
        assert_eq!(MAX_ROOM_DEVICES, 5);
        assert_roundtrips(&roster(five()));
        assert_roundtrips(&approved(five()));
        let err = CodecError::Invalid("too many members");
        assert_rejected_everywhere(&roster(six()), err.clone());
        assert_rejected_everywhere(&approved(six()), err);
    }

    #[test]
    fn member_exceeding_max_addrs_rejected_by_validation() {
        assert_eq!(MAX_MEMBER_ADDRS, 16);
        assert_roundtrips(&roster(vec![member("a", MAX_MEMBER_ADDRS)]));
        assert_roundtrips(&approved(vec![member("a", MAX_MEMBER_ADDRS)]));
        let err = CodecError::Invalid("too many addresses");
        let crowded = || vec![member("a", 0), member("b", MAX_MEMBER_ADDRS + 1)];
        assert_rejected_everywhere(&roster(crowded()), err.clone());
        assert_rejected_everywhere(&approved(crowded()), err);

        // Known limitation: V6 flow info and scope id are not carried.
        let mut m = member("v6", 0);
        let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        m.addrs = vec![SocketAddr::V6(SocketAddrV6::new(ip, 4433, 5, 7))];
        let framed = encode_control(&roster(vec![m])).unwrap();
        let ControlMessage::RosterSync { members, .. } = decode_control_frame(&framed).unwrap().0
        else {
            panic!("wrong variant");
        };
        assert_eq!(
            members[0].addrs,
            vec![SocketAddr::V6(SocketAddrV6::new(ip, 4433, 0, 0))]
        );
    }

    #[test]
    fn overlong_names_rejected_and_control_chars_sanitized() {
        let at_limit = "n".repeat(MAX_NAME_CHARS);
        let over = "n".repeat(MAX_NAME_CHARS + 1);
        let join = |name: &str| ControlMessage::JoinRequest {
            room_id: RoomId([1; 16]),
            device: device(name),
        };
        let err = CodecError::Invalid("name too long");

        assert_roundtrips(&join(&at_limit));
        assert_rejected_everywhere(&join(&over), err.clone());
        // Characters are counted, not bytes.
        assert_roundtrips(&join(&"é".repeat(MAX_NAME_CHARS)));
        assert_rejected_everywhere(&join(&"é".repeat(MAX_NAME_CHARS + 1)), err.clone());
        // Room names and member names are checked too.
        let long_room = ControlMessage::RosterSync {
            revision: 1,
            room_id: RoomId([2; 16]),
            room_name: over.clone(),
            members: vec![],
        };
        assert_rejected_everywhere(&long_room, err.clone());
        assert_rejected_everywhere(&roster(vec![member(&over, 1)]), err.clone());
        assert_rejected_everywhere(&ControlMessage::Hello(hello_msg(&over)), err.clone());
        let pair = PairMessage::Hello(hello_msg(&over));
        assert_eq!(encode_pair(&pair), Err(err.clone()));
        let raw = postcard::to_allocvec(&pair).unwrap();
        assert_eq!(decode_pair_payload(&raw), Err(err.clone()));
        assert_eq!(
            decode_pair_frame(&with_header(&raw)).map(|(m, _)| m),
            Err(err)
        );

        // Control and bidi characters are stripped on decode.
        let framed = encode_control(&join("\u{202E}evil\n")).unwrap();
        assert_eq!(decode_control_frame(&framed).unwrap().0, join("evil"));
        let framed = encode_pair(&PairMessage::Hello(hello_msg("\u{202E}evil\n"))).unwrap();
        assert_eq!(
            decode_pair_frame(&framed).unwrap().0,
            PairMessage::Hello(hello_msg("evil"))
        );
        // Names left empty fall back to the defaults.
        let blank = ControlMessage::RosterSync {
            revision: 1,
            room_id: RoomId([2; 16]),
            room_name: "\u{7}\u{feff} ".to_string(),
            members: vec![member("\t", 0)],
        };
        let framed = encode_control(&blank).unwrap();
        let ControlMessage::RosterSync {
            room_name, members, ..
        } = decode_control_frame(&framed).unwrap().0
        else {
            panic!("wrong variant");
        };
        assert_eq!(room_name, DEFAULT_ROOM_NAME);
        assert_eq!(members[0].device.name, DEFAULT_DEVICE_NAME);
        // `validate` sanitises in place.
        let mut msg = join(" OJAS_PREDATOR\u{200F} ");
        msg.validate().unwrap();
        assert_eq!(msg, join("OJAS_PREDATOR"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        /// The short fuzz pass CI runs (spec 4.3). Longer runs use the
        /// `decode_frame` cargo-fuzz target.
        #[test]
        fn fuzz_arbitrary_byte_slices_never_panic_or_overallocate(
            body in vec(any::<u8>(), 0..2048),
            header_kind in 0..7usize,
        ) {
            let header = match header_kind {
                0 => None,
                1 => Some(0),
                2 => Some(1),
                3 => Some(MAX_U32),
                4 => Some(MAX_U32 + 1),
                5 => Some(u32::MAX),
                _ => Some(u32::try_from(body.len()).unwrap()),
            };
            let mut data = header.map(|h| h.to_be_bytes().to_vec()).unwrap_or_default();
            data.extend_from_slice(&body);

            for input in [&data[..], &body[..]] {
                if let Ok((msg, rest)) = decode_control_frame(input) {
                    prop_assert!(msg.check_limits().is_ok());
                    prop_assert!(rest.len() + 4 <= input.len());
                    prop_assert!(encode_control(&msg).is_ok());
                }
                if let Ok(msg) = decode_control_payload(input) {
                    prop_assert!(msg.check_limits().is_ok());
                    prop_assert!(encode_control(&msg).is_ok());
                }
                if let Ok((msg, rest)) = decode_pair_frame(input) {
                    prop_assert!(msg.check_limits().is_ok());
                    prop_assert!(rest.len() + 4 <= input.len());
                    prop_assert!(encode_pair(&msg).is_ok());
                }
                if let Ok(msg) = decode_pair_payload(input) {
                    prop_assert!(msg.check_limits().is_ok());
                    prop_assert!(encode_pair(&msg).is_ok());
                }
                if let Ok((msg, rest)) = decode_input_frame(input) {
                    prop_assert!(msg.check_limits().is_ok());
                    prop_assert!(rest.len() + 4 <= input.len());
                    prop_assert!(encode_input(&msg).is_ok());
                }
                if let Ok(msg) = decode_input_payload(input) {
                    prop_assert!(msg.check_limits().is_ok());
                    prop_assert!(encode_input(&msg).is_ok());
                }
                if let Ok(motion) = decode_motion(input) {
                    prop_assert!(encode_motion(&motion).is_ok());
                }
            }
        }
    }

    #[test]
    fn spake_payload_encodes_as_exactly_33_raw_bytes() {
        let payload: [u8; 33] = std::array::from_fn(|i| i as u8 + 1);
        let msg = PairMessage::SpakeMsg { payload };
        let bytes = postcard::to_allocvec(&msg).unwrap();
        // Variant index 2, then the 33 bytes with no length prefix.
        assert_eq!(bytes.len(), 34);
        assert_eq!(bytes[0], 2);
        assert_eq!(&bytes[1..], &payload);
        let framed = encode_pair(&msg).unwrap();
        assert_eq!(framed[..4], [0, 0, 0, 34]);
        assert_eq!(&framed[4..], &bytes[..]);
        assert_eq!(decode_pair_frame(&framed).unwrap().0, msg);
        // High bytes stay one byte each.
        let high = PairMessage::SpakeMsg {
            payload: [0xff; 33],
        };
        let bytes = postcard::to_allocvec(&high).unwrap();
        assert_eq!(bytes.len(), 34);
        assert_eq!(decode_pair_payload(&bytes), Ok(high));
        // A short payload is a decode error, not a panic.
        assert_eq!(decode_pair_payload(&bytes[..33]), Err(CodecError::Decode));
        // The MAC is 32 raw bytes.
        let mac = PairMessage::KeyConfirm { mac: [0x80; 32] };
        assert_eq!(postcard::to_allocvec(&mac).unwrap().len(), 33);
    }

    #[test]
    fn frames_concatenated_in_one_buffer_decode_sequentially() {
        let msgs = vec![
            ControlMessage::Ping { seq: 1 },
            ControlMessage::Hello(hello_msg("desk")),
            ControlMessage::RoomClosed,
            roster(vec![member("a", 2), member("b", 1), member("c", 0)]),
            ControlMessage::Pong { seq: u64::MAX },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            buf.extend_from_slice(&encode_control(m).unwrap());
        }
        let mut rest = &buf[..];
        let mut out = Vec::new();
        while !rest.is_empty() {
            let (m, r) = decode_control_frame(rest).unwrap();
            out.push(m);
            rest = r;
        }
        assert_eq!(out, msgs);

        // A partial second frame: the first decodes, the rest is incomplete.
        let first = encode_control(&msgs[0]).unwrap().len();
        let (m, r) = decode_control_frame(&buf[..first + 2]).unwrap();
        assert_eq!(m, msgs[0]);
        assert_eq!(r, &buf[first..first + 2]);
        assert_eq!(
            decode_control_frame(r).map(|(m, _)| m),
            Err(CodecError::Incomplete { needed: 2 })
        );

        let pair = [
            PairMessage::SpakeMsg { payload: [3; 33] },
            PairMessage::KeyConfirm { mac: [4; 32] },
            PairMessage::Outcome(PairOutcome::Expired),
        ];
        let buf: Vec<u8> = pair.iter().flat_map(|m| encode_pair(m).unwrap()).collect();
        let (a, r) = decode_pair_frame(&buf).unwrap();
        let (b, r) = decode_pair_frame(r).unwrap();
        let (c, r) = decode_pair_frame(r).unwrap();
        assert_eq!([a, b, c], pair);
        assert!(r.is_empty());
    }
}
