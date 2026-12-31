//! The ways to connect this PC and the modal dialogs (spec 3.7, 4.6): PCs found on the
//! network, connecting by address, the pairing-code prompt, letting another PC in, and the
//! identity reset prompt.

use std::net::SocketAddr;

use yoink_core::{
    DEFAULT_PORT, DiscoveredRoom, Notice, PairingCode, RoomState, RoomTarget, Snapshot,
};
use yoink_net::discovery::{AddressParseError, parse_join_address};
use yoink_proto::{DEFAULT_DEVICE_NAME, DeviceId, ProtocolVersion};

use crate::display_name;
use crate::roster_vm::render_notice_text;
use crate::windows_vm::WindowChoice;

/// Shown wherever the user connects this PC. Spec 4.6: that lets the others control it,
/// and the page must say so in plain words.
pub const JOIN_CONSENT_WARNING: &str = "Connected PCs can use the mouse, the keyboard and the clipboard of this one. You decide that for each of them.";

/// The error for a pairing code that is not 6 digits.
const PAIRING_CODE_HINT: &str = "Type the 6 digits that the other PC shows.";

/// The error for an empty join address.
const EMPTY_ADDRESS_HINT: &str = "Type the address of the other PC, for example 192.168.1.20.";

/// The error for a join address that is not a usable IP address. Never
/// echoes the input.
const INVALID_ADDRESS_HINT: &str = "That isn't an IP address Yoink can connect to. Type it like 192.168.1.20 or 192.168.1.20:47800.";

/// The error shown in the pairing prompt after a wrong or expired code.
const WRONG_CODE_TEXT: &str =
    "That code didn't work. Look at the code on the other PC and try again.";

/// Explains the identity reset prompt.
const IDENTITY_RESET_EXPLANATION: &str = "Yoink's identity on this PC is damaged, so it can't connect. Make a new one to go on. PCs that were connected before then need a code again.";

/// Digits in a pairing code, shown as two groups of
/// [`PAIRING_CODE_GROUP`].
const PAIRING_CODE_DIGITS: usize = 6;

/// Digits per group when a pairing code is shown.
const PAIRING_CODE_GROUP: usize = 3;

/// A PC on the network that this one can connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearPc {
    /// Its name; with the beginning of its certificate where another one has the same.
    pub name: String,
    /// What to expect.
    pub note: String,
    /// They were connected before, so it probably needs no code. A hint only: beginnings
    /// of certificates are not unique, and the engine checks all of it.
    pub known: bool,
    /// Both speak the same language.
    pub can_connect: bool,
    /// What to put in [`yoink_core::Command::JoinRoom`].
    pub target: RoomTarget,
}

/// The ways to connect this PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectViewModel {
    /// Always [`JOIN_CONSENT_WARNING`]; show it wherever somebody connects.
    pub consent_warning: &'static str,
    /// The PCs on the network: those that were connected before come first.
    pub near: Vec<NearPc>,
}

impl ConnectViewModel {
    /// Builds it from a snapshot.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let known: Vec<String> = s
            .trusted_peers
            .iter()
            .map(|peer| peer.cert_fp.prefix_hex())
            .collect();
        let name = |room: &DiscoveredRoom| display_name(&room.host_name, DEFAULT_DEVICE_NAME);
        let shared = |room: &DiscoveredRoom| {
            let same =
                |other: &&DiscoveredRoom| name(other).to_lowercase() == name(room).to_lowercase();
            s.discovered.iter().filter(same).count() > 1
        };
        let near = s.discovered.iter().map(|room| {
            let known = known
                .iter()
                .any(|prefix| prefix.eq_ignore_ascii_case(&room.host_fp_prefix));
            near_pc(room, name(room), shared(room), known)
        });
        let mut near: Vec<NearPc> = near.collect();
        near.sort_by_key(|pc| (!pc.can_connect, !pc.known));
        Self {
            consent_warning: JOIN_CONSENT_WARNING,
            near,
        }
    }

    /// Checks a typed address: an IPv4 or IPv6 address, optionally with a port (the
    /// default port otherwise). The error is a plain-English sentence for the user and
    /// never repeats the input.
    pub fn validate_join_address(raw: &str) -> Result<SocketAddr, String> {
        parse_join_address(raw, DEFAULT_PORT).map_err(|err| match err {
            AddressParseError::Empty => EMPTY_ADDRESS_HINT.to_owned(),
            AddressParseError::Invalid(_) => INVALID_ADDRESS_HINT.to_owned(),
        })
    }
}

/// One of them. `shared`: another one has the same name.
fn near_pc(room: &DiscoveredRoom, name: String, shared: bool, known: bool) -> NearPc {
    let can_connect = room.protocol_major == ProtocolVersion::V1.major;
    let note = match (can_connect, known) {
        (false, _) => "Has another version of Yoink. Bring both to the same one.",
        (true, true) => "Connected before, no code needed",
        (true, false) => "New here, it shows a code to type in",
    };
    let others = usize::from(room.member_count).saturating_sub(1);
    let note = match others {
        _ if !can_connect => note.to_owned(),
        0 => note.to_owned(),
        1 => format!("{note}. Another PC is connected to it."),
        n => format!("{note}. {n} other PCs are connected to it."),
    };
    NearPc {
        name: if shared {
            format!("{name} (#{})", room.host_fp_prefix)
        } else {
            name
        },
        note,
        known,
        can_connect,
        target: RoomTarget::Discovered {
            room_id: room.room_id,
            host_fp_prefix: room.host_fp_prefix.clone(),
        },
    }
}

/// Checks a typed pairing code. Spaces and dashes are ignored. The error
/// is a plain-English sentence for the user and never repeats the input.
pub fn validate_pairing_code(raw: &str) -> Result<PairingCode, String> {
    PairingCode::parse(raw.trim()).map_err(|_| PAIRING_CODE_HINT.to_owned())
}

/// Shows a 6-digit pairing code as two groups, `"123456"` ->
/// `"123 456"`, so it is easy to read across a room. Any other input is
/// returned unchanged.
pub fn format_pairing_code(code_digits: &str) -> String {
    let is_code =
        code_digits.len() == PAIRING_CODE_DIGITS && code_digits.bytes().all(|b| b.is_ascii_digit());
    match code_digits.split_at_checked(PAIRING_CODE_GROUP) {
        Some((first, second)) if is_code => format!("{first} {second}"),
        _ => code_digits.to_owned(),
    }
}

/// Whether a notice means the user must type the host's pairing code to
/// join: the host does not know this device, the last code was wrong, or
/// pairing is locked for a while. The UI then remembers the room it tried
/// and passes it to [`active_modal_from_snapshot`].
pub fn prompts_for_pairing_code(notice: &Notice) -> bool {
    matches!(
        notice,
        Notice::AuthenticationRequired | Notice::PairingFailed | Notice::PairingLockedOut { .. }
    )
}

/// A dialog shown over the current screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveModal {
    /// Ask for the host's pairing code.
    EnterPairingCode {
        /// The room being joined, as the user saw it.
        target_label: String,
        /// Where to send [`yoink_core::Command::JoinRoom`] with the code.
        target: RoomTarget,
        /// Seconds the host blocks pairing for, as of the newest lockout
        /// notice. Disable the code field while it counts down.
        lockout_secs: Option<u32>,
        /// Why the last attempt failed, in plain words.
        error: Option<String>,
    },
    /// The host is asked to let a device in. Answer with
    /// [`yoink_core::Command::AnswerJoinRequest`].
    ApproveJoinRequest {
        /// The device asking.
        device_id: DeviceId,
        /// Its display name.
        device_name: String,
        /// Its certificate fingerprint prefix, to compare with its screen.
        fp_prefix: String,
        /// What letting it in means, in plain words.
        consent_text: String,
    },
    /// The identity is damaged; confirm with
    /// [`yoink_core::Command::ConfirmResetIdentity`].
    ConfirmCorruptIdentityReset {
        /// What happened and what a reset does.
        explanation: String,
    },
    /// Files are being copied, and the user asked to quit. Shown by the UI
    /// itself, over everything else.
    ConfirmQuit,
    /// The user wants to show a window of this PC on another one. Shown by the
    /// UI itself, below everything else.
    PickWindow {
        /// The name of the other PC.
        name: String,
        /// What happens with the window here.
        note: &'static str,
        /// The windows to choose from.
        choices: Vec<WindowChoice>,
    },
}

/// The dialog to show, if any. In order of precedence:
///
/// 1. the identity reset prompt while the identity is damaged;
/// 2. the oldest waiting join request (host);
/// 3. the pairing-code prompt, when the UI asked for a code for
///    `pending_code_target` (room and its label) after a notice for which
///    [`prompts_for_pairing_code`] is true. Shown only while idle or
///    joining. Its error and lockout come from the newest pairing notice
///    in the snapshot; dismiss those notices once a join succeeds.
pub fn active_modal_from_snapshot(
    s: &Snapshot,
    pending_code_target: Option<(&RoomTarget, &str)>,
) -> Option<ActiveModal> {
    if s.identity_corrupted {
        return Some(ActiveModal::ConfirmCorruptIdentityReset {
            explanation: IDENTITY_RESET_EXPLANATION.to_owned(),
        });
    }
    if let Some(join) = s.pending_joins.first() {
        let device_name = display_name(&join.name, DEFAULT_DEVICE_NAME);
        return Some(ActiveModal::ApproveJoinRequest {
            device_id: join.device_id,
            consent_text: format!(
                "{device_name} wants to connect. It can then use this PC's mouse, keyboard and clipboard, unless you switch that off."
            ),
            device_name,
            fp_prefix: join.cert_fp.prefix_hex(),
        });
    }
    let (target, label) = pending_code_target?;
    if !matches!(s.room, RoomState::Idle | RoomState::Joining) {
        return None;
    }
    let newest_pairing_notice = s
        .notices
        .iter()
        .rev()
        .find(|notice| prompts_for_pairing_code(notice));
    let (lockout_secs, error) = match newest_pairing_notice {
        Some(Notice::PairingFailed) => (None, Some(WRONG_CODE_TEXT.to_owned())),
        Some(notice @ Notice::PairingLockedOut { seconds }) => {
            (Some(*seconds), Some(render_notice_text(notice)))
        }
        _ => (None, None),
    };
    Some(ActiveModal::EnterPairingCode {
        target_label: label.to_owned(),
        target: target.clone(),
        lockout_secs,
        error,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::net::{IpAddr, Ipv4Addr};

    use yoink_core::{PendingJoin, TrustedPeer};
    use yoink_proto::RoomId;

    use super::*;
    use crate::test_support::{cert, device, snapshot};

    /// A compatible room on the network.
    fn discovered(id: u8, name: &str, host: &str, fp: &str, members: u8) -> DiscoveredRoom {
        DiscoveredRoom {
            room_id: RoomId([id; 16]),
            room_name: name.to_owned(),
            host_name: host.to_owned(),
            host_fp_prefix: fp.to_owned(),
            protocol_major: ProtocolVersion::V1.major,
            member_count: members,
            addrs: vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, id)),
                DEFAULT_PORT,
            )],
            last_seen_ms: 0,
        }
    }

    /// Those that were connected before are the ones the user most likely wants.
    #[test]
    fn a_pc_says_what_to_expect() {
        let mut s = snapshot();
        s.trusted_peers = vec![TrustedPeer {
            device_id: device(0xaa),
            cert_fp: cert(0xaa),
            name: "Alice".to_owned(),
            paired_unix_secs: 0,
            remember_for_rooms: true,
        }];
        let mut other = discovered(4, "Future", "Dana", "dddddddd", 3);
        other.protocol_major = ProtocolVersion::V1.major + 1;
        let known = cert(0xaa).prefix_hex().to_uppercase();
        s.discovered = vec![
            other,
            discovered(1, "Lab", "Laptop", "bbbbbbbb", 1),
            discovered(2, "Office", "laptop", "cccccccc", 4),
            discovered(3, "Desk", "Alice", &known, 2),
        ];
        let vm = ConnectViewModel::from_snapshot(&s);
        assert_eq!(vm.consent_warning, JOIN_CONSENT_WARNING);
        let near: Vec<_> = vm
            .near
            .iter()
            .map(|pc| (pc.name.as_str(), pc.note.as_str(), pc.can_connect))
            .collect();
        let new = "New here, it shows a code to type in";
        let crowd = format!("{new}. 3 other PCs are connected to it.");
        let known = "Connected before, no code needed. Another PC is connected to it.";
        let old = "Has another version of Yoink. Bring both to the same one.";
        assert_eq!(
            near,
            [
                ("Alice", known, true),
                ("Laptop (#bbbbbbbb)", new, true),
                ("laptop (#cccccccc)", crowd.as_str(), true),
                ("Dana", old, false),
            ]
        );
        assert!(vm.near[0].known && !vm.near[1].known);
        assert_eq!(
            vm.near[1].target,
            RoomTarget::Discovered {
                room_id: RoomId([1; 16]),
                host_fp_prefix: "bbbbbbbb".to_owned(),
            }
        );
    }

    #[test]
    fn an_address_is_checked_before_it_is_used() {
        assert_eq!(
            ConnectViewModel::validate_join_address(" 192.168.1.20 "),
            Ok(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
                DEFAULT_PORT
            ))
        );
        assert_eq!(
            ConnectViewModel::validate_join_address("10.0.0.5:5000"),
            Ok(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
                5000
            ))
        );
        assert!(ConnectViewModel::validate_join_address("[::1]:5000").is_ok());

        let empty = ConnectViewModel::validate_join_address("   ").unwrap_err();
        assert!(empty.contains("192.168.1.20"), "{empty}");
        for bad in ["my-laptop.local", "0.0.0.0", "10.0.0.5:0", "999.1.1.1"] {
            let err = ConnectViewModel::validate_join_address(bad).unwrap_err();
            assert!(err.contains("IP address"), "{err}");
            assert!(!err.contains(bad), "error echoes the input: {err}");
        }
    }

    #[test]
    fn formats_join_approval_identity_reset_and_lockout_modals() {
        let target = RoomTarget::Saved(RoomId([7; 16]));
        let asked = Some((&target, "Office"));

        // Nothing asked for, nothing shown.
        assert_eq!(active_modal_from_snapshot(&snapshot(), None), None);

        // The code prompt, first without an error.
        let mut s = snapshot();
        s.notices = vec![Notice::AuthenticationRequired];
        assert_eq!(
            active_modal_from_snapshot(&s, asked),
            Some(ActiveModal::EnterPairingCode {
                target_label: "Office".to_owned(),
                target: target.clone(),
                lockout_secs: None,
                error: None,
            })
        );

        // A wrong code, then a lockout: the newest pairing notice wins.
        s.notices.push(Notice::PairingFailed);
        let Some(ActiveModal::EnterPairingCode {
            lockout_secs,
            error,
            ..
        }) = active_modal_from_snapshot(&s, asked)
        else {
            panic!("expected the code prompt");
        };
        assert_eq!(lockout_secs, None);
        assert!(error.unwrap().contains("didn't work"));

        s.notices.push(Notice::PairingLockedOut { seconds: 90 });
        s.notices.push(Notice::RoomFull);
        let Some(ActiveModal::EnterPairingCode {
            lockout_secs,
            error,
            ..
        }) = active_modal_from_snapshot(&s, asked)
        else {
            panic!("expected the code prompt");
        };
        assert_eq!(lockout_secs, Some(90));
        assert!(error.unwrap().contains("90 seconds"));

        // No code prompt once in a room.
        let mut joined = s.clone();
        joined.room = RoomState::Joined;
        assert_eq!(active_modal_from_snapshot(&joined, asked), None);

        // A join request beats the code prompt.
        s.room = RoomState::Hosting;
        s.pending_joins = vec![
            PendingJoin {
                device_id: device(4),
                cert_fp: cert(0x44),
                name: "Laptop".to_owned(),
                requested_at_ms: 1,
            },
            PendingJoin {
                device_id: device(5),
                cert_fp: cert(0x55),
                name: "Tablet".to_owned(),
                requested_at_ms: 2,
            },
        ];
        let Some(ActiveModal::ApproveJoinRequest {
            device_id,
            device_name,
            fp_prefix,
            consent_text,
        }) = active_modal_from_snapshot(&s, asked)
        else {
            panic!("expected the join approval");
        };
        assert_eq!(device_id, device(4));
        assert_eq!(device_name, "Laptop");
        assert_eq!(fp_prefix, "44444444");
        assert!(
            consent_text.starts_with("Laptop wants to connect."),
            "{consent_text}"
        );
        assert!(consent_text.contains("mouse"), "{consent_text}");

        // The identity reset beats everything.
        s.identity_corrupted = true;
        let Some(ActiveModal::ConfirmCorruptIdentityReset { explanation }) =
            active_modal_from_snapshot(&s, asked)
        else {
            panic!("expected the identity reset");
        };
        assert!(explanation.contains("damaged"), "{explanation}");
        assert!(explanation.contains("a code again"), "{explanation}");
    }

    #[test]
    fn pairing_code_validation_and_formatting() {
        assert_eq!(
            validate_pairing_code("042917").unwrap().expose_display(),
            "042917"
        );
        assert_eq!(
            validate_pairing_code(" 123 456 ").unwrap().expose_display(),
            "123456"
        );
        assert_eq!(
            validate_pairing_code("123-456").unwrap().expose_display(),
            "123456"
        );
        for bad in ["", "12345", "1234567", "abcdef", "12345x"] {
            assert_eq!(
                validate_pairing_code(bad).unwrap_err(),
                "Type the 6 digits that the other PC shows."
            );
        }

        assert_eq!(format_pairing_code("123456"), "123 456");
        assert_eq!(format_pairing_code("042917"), "042 917");
        assert_eq!(format_pairing_code("12"), "12");

        for notice in [
            Notice::AuthenticationRequired,
            Notice::PairingFailed,
            Notice::PairingLockedOut { seconds: 5 },
        ] {
            assert!(prompts_for_pairing_code(&notice), "{notice:?}");
        }
        assert!(!prompts_for_pairing_code(&Notice::RoomFull));
        assert!(!prompts_for_pairing_code(&Notice::JoinDenied));
    }
}
