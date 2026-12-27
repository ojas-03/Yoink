//! The home screen and the modal dialogs (spec 3.7, 4.6): rooms found on
//! the network, rooms joined before, join by address, the pairing-code
//! prompt, the host's join approval and the identity reset prompt.

use std::collections::HashMap;
use std::net::SocketAddr;

use yoink_core::{
    DEFAULT_PORT, DiscoveredRoom, Notice, PairingCode, RoomState, RoomTarget, SavedRoom, Snapshot,
};
use yoink_net::discovery::{AddressParseError, parse_join_address};
use yoink_proto::{
    DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, DeviceId, MAX_ROOM_DEVICES, ProtocolVersion, RoomId,
};

use crate::display_name;
use crate::roster_vm::{NoticeBanner, notice_banners, render_notice_text};
use crate::windows_vm::WindowChoice;

/// Shown wherever the user starts joining a room. Spec 4.6: joining
/// grants linked members control of this PC, and the join screen must say
/// so in plain words.
pub const JOIN_CONSENT_WARNING: &str =
    "Joining a room lets linked members control this PC while your sharing settings allow it.";

/// The error for a pairing code that is not 6 digits.
const PAIRING_CODE_HINT: &str = "Enter the 6-digit code shown on the host.";

/// The error for an empty join address.
const EMPTY_ADDRESS_HINT: &str =
    "Type the host's IP address, for example 192.168.1.20. Find it on the host's room screen.";

/// The error for a join address that is not a usable IP address. Never
/// echoes the input.
const INVALID_ADDRESS_HINT: &str = "That isn't an IP address Yoink can connect to. Type it like 192.168.1.20 or 192.168.1.20:47800.";

/// The error shown in the pairing prompt after a wrong or expired code.
const WRONG_CODE_TEXT: &str =
    "That code didn't work. Check the code on the host's screen and try again.";

/// Explains the identity reset prompt.
const IDENTITY_RESET_EXPLANATION: &str = "Yoink's identity file on this PC is damaged, so rooms can't be used. Reset it to create a new one. Devices that paired with this PC before will need to pair again.";

/// Digits in a pairing code, shown as two groups of
/// [`PAIRING_CODE_GROUP`].
const PAIRING_CODE_DIGITS: usize = 6;

/// Digits per group when a pairing code is shown.
const PAIRING_CODE_GROUP: usize = 3;

/// Which screen the main window shows. Every room state of spec 3.7 has
/// its own screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenKind {
    /// Not in a room: discovered and saved rooms, create, join by address.
    Home,
    /// Hosting a room: pairing code, members, join requests.
    Hosting,
    /// A join request is in flight.
    Joining,
    /// In a room as a member.
    Joined,
    /// The room connection dropped and is being restored.
    Reconnecting,
}

impl ScreenKind {
    /// The screen for a room state.
    pub fn from_room_state(state: RoomState) -> Self {
        match state {
            RoomState::Idle => Self::Home,
            RoomState::Hosting => Self::Hosting,
            RoomState::Joining => Self::Joining,
            RoomState::Joined => Self::Joined,
            RoomState::Reconnecting => Self::Reconnecting,
        }
    }
}

/// One room seen on the local network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRoomRow {
    /// The advertised room id.
    pub room_id: RoomId,
    /// The room name. When another visible room has the same name
    /// (ignoring case), followed by `" (<host name> · <fp prefix>)"`.
    pub title: String,
    /// `"Hosted by <host> · <n> of 5 PCs"`.
    pub subtitle: String,
    /// The host's certificate fingerprint prefix, for the user to compare
    /// with the host's screen.
    pub host_fp_prefix: String,
    /// A paired device's certificate starts with the host's advertised
    /// prefix, so joining probably needs no code. A hint only: prefixes
    /// are not unique, and the engine checks the full certificate.
    pub already_trusted: bool,
    /// The host speaks another protocol major and cannot be joined.
    pub incompatible: bool,
    /// What to put in [`yoink_core::Command::JoinRoom`].
    pub target: RoomTarget,
}

/// One room joined before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedRoomRow {
    /// The room id.
    pub room_id: RoomId,
    /// The room name.
    pub title: String,
    /// `"Hosted by <host>"`.
    pub subtitle: String,
    /// What to put in [`yoink_core::Command::JoinRoom`]:
    /// [`RoomTarget::Saved`].
    pub target: RoomTarget,
}

/// Everything the home screen shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeViewModel {
    /// Which screen the window should show; the home screen proper only
    /// for [`ScreenKind::Home`].
    pub screen: ScreenKind,
    /// This device's name and fingerprint prefix, e.g.
    /// `"Desk PC (#1a2b3c4d)"`; just the name while the identity is
    /// unavailable.
    pub device_label: String,
    /// Always [`JOIN_CONSENT_WARNING`]; show it next to every join action.
    pub consent_warning: &'static str,
    /// Rooms on the network, in snapshot order.
    pub discovered_rows: Vec<DiscoveredRoomRow>,
    /// Rooms joined before, in snapshot order.
    pub saved_rows: Vec<SavedRoomRow>,
    /// How others can reach this PC by address; `None` while the network
    /// is unavailable.
    pub listen_hint: Option<String>,
    /// The identity is damaged; room actions are refused until the user
    /// confirms a reset (see [`ActiveModal::ConfirmCorruptIdentityReset`]).
    pub identity_problem: bool,
    /// Notices to show as banners, oldest first.
    pub notice_banners: Vec<NoticeBanner>,
}

impl HomeViewModel {
    /// Builds the home screen from a snapshot.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let name = display_name(&s.this_device.name, DEFAULT_DEVICE_NAME);
        let device_label = if s.this_device.fp_prefix.is_empty() {
            name
        } else {
            format!("{name} (#{})", s.this_device.fp_prefix)
        };
        Self {
            screen: ScreenKind::from_room_state(s.room),
            device_label,
            consent_warning: JOIN_CONSENT_WARNING,
            discovered_rows: discovered_rows(s),
            // A rejoin row is only useful while the room is actually
            // live on the network — a room nobody is in anymore can
            // never be rejoined (alpha finding).
            saved_rows: s
                .saved_rooms
                .iter()
                .filter(|r| s.discovered.iter().any(|d| d.room_id == r.room_id))
                .map(saved_row)
                .collect(),
            listen_hint: s.listen_port.map(listen_hint),
            identity_problem: s.identity_corrupted,
            notice_banners: notice_banners(s),
        }
    }

    /// Checks a typed "join by address" input: an IPv4 or IPv6 address,
    /// optionally with a port (the default port otherwise). The error is
    /// a plain-English sentence for the user and never repeats the input.
    pub fn validate_join_address(raw: &str) -> Result<SocketAddr, String> {
        parse_join_address(raw, DEFAULT_PORT).map_err(|err| match err {
            AddressParseError::Empty => EMPTY_ADDRESS_HINT.to_owned(),
            AddressParseError::Invalid(_) => INVALID_ADDRESS_HINT.to_owned(),
        })
    }
}

/// How others reach this PC by address.
fn listen_hint(port: u16) -> String {
    if port == DEFAULT_PORT {
        format!("Others can join this PC by typing its IP address (port {port}).")
    } else {
        format!("Others can join this PC by typing its IP address followed by :{port}.")
    }
}

/// The rows for every discovered room. A room whose name (ignoring case)
/// is shared with another visible room gets the host's name and
/// fingerprint prefix in its title.
fn discovered_rows(s: &Snapshot) -> Vec<DiscoveredRoomRow> {
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for room in &s.discovered {
        *name_counts
            .entry(display_name(&room.room_name, DEFAULT_ROOM_NAME).to_lowercase())
            .or_default() += 1;
    }
    let trusted_prefixes: Vec<String> = s
        .trusted_peers
        .iter()
        .map(|peer| peer.cert_fp.prefix_hex())
        .collect();
    s.discovered
        .iter()
        .map(|room| {
            let shared = name_counts
                .get(&display_name(&room.room_name, DEFAULT_ROOM_NAME).to_lowercase())
                .is_some_and(|&count| count > 1);
            discovered_row(room, shared, &trusted_prefixes)
        })
        .collect()
}

/// One discovered room's row. `shared_name`: another visible room has the
/// same name.
fn discovered_row(
    room: &DiscoveredRoom,
    shared_name: bool,
    trusted_prefixes: &[String],
) -> DiscoveredRoomRow {
    let room_name = display_name(&room.room_name, DEFAULT_ROOM_NAME);
    let host = display_name(&room.host_name, DEFAULT_DEVICE_NAME);
    let title = if shared_name {
        format!("{room_name} ({host} · {})", room.host_fp_prefix)
    } else {
        room_name
    };
    DiscoveredRoomRow {
        room_id: room.room_id,
        title,
        subtitle: format!(
            "Hosted by {host} · {} of {MAX_ROOM_DEVICES} PCs",
            room.member_count
        ),
        host_fp_prefix: room.host_fp_prefix.clone(),
        already_trusted: trusted_prefixes
            .iter()
            .any(|prefix| prefix.eq_ignore_ascii_case(&room.host_fp_prefix)),
        incompatible: room.protocol_major != ProtocolVersion::V1.major,
        target: RoomTarget::Discovered {
            room_id: room.room_id,
            host_fp_prefix: room.host_fp_prefix.clone(),
        },
    }
}

/// One saved room's row.
fn saved_row(room: &SavedRoom) -> SavedRoomRow {
    SavedRoomRow {
        room_id: room.room_id,
        title: display_name(&room.room_name, DEFAULT_ROOM_NAME),
        subtitle: format!(
            "Hosted by {}",
            display_name(&room.host_name, DEFAULT_DEVICE_NAME)
        ),
        target: RoomTarget::Saved(room.room_id),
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
                "{device_name} wants to join. They will be able to control this PC through linked edges."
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

    use std::collections::HashSet;
    use std::net::{IpAddr, Ipv4Addr};

    use yoink_core::{PendingJoin, TrustedPeer};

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

    fn saved(id: u8, name: &str, host: &str) -> SavedRoom {
        SavedRoom {
            room_id: RoomId([id; 16]),
            room_name: name.to_owned(),
            host_device_id: device(id),
            host_cert_fp: cert(id),
            host_name: host.to_owned(),
            last_addrs: Vec::new(),
            auto_rejoin: true,
            fallback_hosts: Vec::new(),
        }
    }

    const ALL_STATES: [RoomState; 5] = [
        RoomState::Idle,
        RoomState::Hosting,
        RoomState::Joining,
        RoomState::Joined,
        RoomState::Reconnecting,
    ];

    #[test]
    fn disambiguates_duplicate_room_names_with_host_and_fp_prefix() {
        let mut s = snapshot();
        s.discovered = vec![
            discovered(1, "Office", "Alice", "aaaaaaaa", 1),
            discovered(2, "office", "Bob", "bbbbbbbb", 3),
            discovered(3, "Lab", "Carol", "cccccccc", 2),
            discovered(9, "Studio", "Dana", "dddddddd", 2),
        ];
        s.saved_rooms = vec![saved(9, "Studio", "Dana")];
        let vm = HomeViewModel::from_snapshot(&s);

        let titles: Vec<&str> = vm
            .discovered_rows
            .iter()
            .map(|r| r.title.as_str())
            .collect();
        assert_eq!(
            titles,
            [
                "Office (Alice · aaaaaaaa)",
                "office (Bob · bbbbbbbb)",
                "Lab",
                "Studio"
            ]
        );
        let lab = &vm.discovered_rows[2];
        assert_eq!(lab.subtitle, "Hosted by Carol · 2 of 5 PCs");
        assert_eq!(lab.host_fp_prefix, "cccccccc");
        assert_eq!(lab.room_id, RoomId([3; 16]));
        assert_eq!(
            lab.target,
            RoomTarget::Discovered {
                room_id: RoomId([3; 16]),
                host_fp_prefix: "cccccccc".to_owned(),
            }
        );

        assert_eq!(
            vm.saved_rows,
            [SavedRoomRow {
                room_id: RoomId([9; 16]),
                title: "Studio".to_owned(),
                subtitle: "Hosted by Dana".to_owned(),
                target: RoomTarget::Saved(RoomId([9; 16])),
            }]
        );
    }

    /// Alpha finding: a room nobody is in can never be rejoined, so a
    /// saved row shows only while the room advertises on the network.
    #[test]
    fn saved_rows_only_list_rooms_live_on_the_network() {
        let mut s = snapshot();
        s.discovered = vec![discovered(1, "Office", "Alice", "aaaaaaaa", 1)];
        s.saved_rooms = vec![saved(1, "Office", "Alice"), saved(9, "Studio", "Dana")];
        let vm = HomeViewModel::from_snapshot(&s);
        assert_eq!(vm.saved_rows.len(), 1);
        assert_eq!(vm.saved_rows[0].room_id, RoomId([1; 16]));
    }

    #[test]
    fn validates_join_by_address_input_and_exposes_consent_warning() {
        assert_eq!(
            HomeViewModel::validate_join_address(" 192.168.1.20 "),
            Ok(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
                DEFAULT_PORT
            ))
        );
        assert_eq!(
            HomeViewModel::validate_join_address("10.0.0.5:5000"),
            Ok(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
                5000
            ))
        );
        assert!(HomeViewModel::validate_join_address("[::1]:5000").is_ok());

        let empty = HomeViewModel::validate_join_address("   ").unwrap_err();
        assert!(empty.contains("IP address"), "{empty}");
        for bad in ["my-laptop.local", "0.0.0.0", "10.0.0.5:0", "999.1.1.1"] {
            let err = HomeViewModel::validate_join_address(bad).unwrap_err();
            assert!(err.contains("IP address"), "{err}");
            assert!(!err.contains(bad), "error echoes the input: {err}");
        }

        let s = snapshot();
        let vm = HomeViewModel::from_snapshot(&s);
        assert_eq!(vm.consent_warning, JOIN_CONSENT_WARNING);
        assert!(JOIN_CONSENT_WARNING.contains("control this PC"));
        assert_eq!(vm.device_label, "Desk PC (#11111111)");
        let hint = vm.listen_hint.unwrap();
        assert!(hint.contains("47800"), "{hint}");
        assert!(!vm.identity_problem);

        let mut offline = snapshot();
        offline.listen_port = None;
        offline.this_device.fp_prefix = String::new();
        let vm = HomeViewModel::from_snapshot(&offline);
        assert_eq!(vm.listen_hint, None);
        assert_eq!(vm.device_label, "Desk PC");
    }

    #[test]
    fn maps_every_room_state_to_distinct_screen_descriptor() {
        let mut screens = HashSet::new();
        let mut badges = HashSet::new();
        for state in ALL_STATES {
            let screen = ScreenKind::from_room_state(state);
            screens.insert(format!("{screen:?}"));
            let mut s = snapshot();
            s.room = state;
            assert_eq!(HomeViewModel::from_snapshot(&s).screen, screen);
            let room = crate::RoomScreenViewModel::from_snapshot(&s);
            assert_eq!(room.state, state);
            assert!(!room.status_badge.is_empty());
            badges.insert(room.status_badge);
        }
        assert_eq!(screens.len(), ALL_STATES.len());
        assert_eq!(badges.len(), ALL_STATES.len());
        assert_eq!(
            ScreenKind::from_room_state(RoomState::Idle),
            ScreenKind::Home
        );
        assert_eq!(
            ScreenKind::from_room_state(RoomState::Reconnecting),
            ScreenKind::Reconnecting
        );
    }

    #[test]
    fn marks_trusted_and_incompatible_rooms() {
        let mut s = snapshot();
        let trusted_fp = cert(0xaa);
        s.trusted_peers = vec![TrustedPeer {
            device_id: device(0xaa),
            cert_fp: trusted_fp,
            name: "Alice".to_owned(),
            paired_unix_secs: 0,
            remember_for_rooms: true,
        }];
        let mut future = discovered(3, "Future", "Carol", "cccccccc", 1);
        future.protocol_major = ProtocolVersion::V1.major + 1;
        s.discovered = vec![
            discovered(1, "Known", "Alice", &trusted_fp.prefix_hex(), 1),
            discovered(2, "New", "Bob", "bbbbbbbb", 1),
            future,
        ];
        let rows = HomeViewModel::from_snapshot(&s).discovered_rows;
        let flags: Vec<(bool, bool)> = rows
            .iter()
            .map(|r| (r.already_trusted, r.incompatible))
            .collect();
        assert_eq!(flags, [(true, false), (false, false), (false, true)]);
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
            consent_text.starts_with("Laptop wants to join."),
            "{consent_text}"
        );
        assert!(consent_text.contains("control this PC"), "{consent_text}");

        // The identity reset beats everything.
        s.identity_corrupted = true;
        let Some(ActiveModal::ConfirmCorruptIdentityReset { explanation }) =
            active_modal_from_snapshot(&s, asked)
        else {
            panic!("expected the identity reset");
        };
        assert!(explanation.contains("damaged"), "{explanation}");
        assert!(explanation.contains("pair again"), "{explanation}");
        assert!(HomeViewModel::from_snapshot(&s).identity_problem);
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
                "Enter the 6-digit code shown on the host."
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
