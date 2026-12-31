//! Notices in plain English, and what the other PCs are called.

use yoink_core::{MemberInfo, Notice, SendTrouble, Snapshot, WindowTrouble, format_size};
use yoink_layout::Side;
use yoink_proto::{DEFAULT_DEVICE_NAME, DeviceId, MAX_ROOM_DEVICES};

use crate::display_name;

/// How much attention a notice needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// For information; nothing is broken.
    Info,
    /// Something did not work, but the user can carry on.
    Warning,
    /// Something is broken until the user acts.
    Error,
}

/// One notice shown as a banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeBanner {
    /// Position in [`Snapshot::notices`], for
    /// [`yoink_core::Command::DismissNotice`].
    pub index: usize,
    /// The notice in plain English (see [`render_notice_text`]).
    pub text: String,
    /// How prominently to show it.
    pub severity: Severity,
    /// Whether the Dismiss button shows: only blocking notices — the
    /// ones [`Notice::auto_dismiss_ms`] leaves up — keep it; the rest
    /// clear themselves (alpha finding).
    pub dismissable: bool,
}

/// The peer's name for something it took part in: the roster first, then
/// paired devices — a peer that left meanwhile still gets its name.
pub(crate) fn peer_name(s: &Snapshot, peer: DeviceId) -> String {
    if let Some(member) = s.roster.iter().find(|m| m.device_id == peer) {
        return member_display_name(member);
    }
    s.trusted_peers
        .iter()
        .find(|p| p.device_id == peer)
        .map(|p| display_name(&p.name, DEFAULT_DEVICE_NAME))
        .unwrap_or_else(|| DEFAULT_DEVICE_NAME.to_owned())
}

/// A member's name, followed by `" (#<short id>)"` when another member
/// has the same name.
pub(crate) fn member_display_name(member: &MemberInfo) -> String {
    let name = display_name(&member.name, DEFAULT_DEVICE_NAME);
    match &member.display_disambiguator {
        Some(short_id) => format!("{name} (#{short_id})"),
        None => name,
    }
}

/// The notices in a snapshot as banners, oldest first.
pub fn notice_banners(s: &Snapshot) -> Vec<NoticeBanner> {
    // Promotion vs reclaim is decided where the notice is emitted
    // (`HostChanged` vs `HostReclaimed`, ADR 0009 §1.9), so a banner
    // still showing later can never be rewritten by newer state.
    s.notices
        .iter()
        .enumerate()
        .filter(|(_, notice)| !goes_without_saying(notice))
        .map(|(index, notice)| NoticeBanner {
            index,
            text: render_notice_text(notice),
            severity: notice_severity(notice),
            dismissable: notice.auto_dismiss_ms().is_none(),
        })
        .collect()
}

/// Whether the user sees that anyway: he has just moved a PC on the desk, and there it is.
fn goes_without_saying(notice: &Notice) -> bool {
    let everybody = |missing: &Vec<String>| missing.is_empty();
    matches!(notice, Notice::LayoutSynced { unconfirmed, .. } if everybody(unconfirmed))
}

/// How much attention a notice needs.
pub fn notice_severity(notice: &Notice) -> Severity {
    match notice {
        Notice::IdentityCorrupted
        | Notice::NetworkUnavailable
        | Notice::ProtocolError
        | Notice::IncompatibleVersion { .. }
        | Notice::DisconnectedTimeout
        | Notice::FirewallBlocked { .. } => Severity::Error,
        Notice::SettingsRecoveredFromCorruption
        | Notice::StorageUnavailable
        | Notice::StartNotChanged
        | Notice::DuplicateDeviceSession
        | Notice::InvalidAddress(_)
        | Notice::PairingFailed
        | Notice::PairingLockedOut { .. }
        | Notice::RemovedByHost
        | Notice::ConnectionLostReconnecting
        | Notice::LayoutUpdateRejected
        | Notice::DisplaysUnavailable
        | Notice::InputBlocked { .. }
        | Notice::RemoteSessionUnsupported
        | Notice::ClipboardTooLarge { .. }
        | Notice::ClipboardNotArrived { .. }
        | Notice::WindowNotShown { .. }
        | Notice::FilesNotSent { .. }
        | Notice::EdgeObstructed { .. } => Severity::Warning,
        Notice::AlreadyInRoom
        | Notice::OthersKeptOut
        | Notice::FilesArrived { .. }
        | Notice::AuthenticationRequired
        | Notice::JoinDenied
        | Notice::JoinTimedOut
        | Notice::RoomFull
        | Notice::RoomClosedByHost
        | Notice::NowHosting
        | Notice::HostingAgain
        | Notice::HostChanged { .. }
        | Notice::HostReclaimed { .. }
        | Notice::ControlRefused { .. }
        | Notice::ControlBusy { .. }
        | Notice::FloorChanged { .. }
        | Notice::FloorRegained { .. }
        | Notice::LayoutSynced { .. } => Severity::Info,
    }
}

/// A notice in plain English: what happened and what to do, with no
/// jargon. Never contains a code, key or raw peer data; peer names are
/// cut to [`yoink_proto::MAX_NAME_CHARS`] characters.
pub fn render_notice_text(notice: &Notice) -> String {
    match notice {
        Notice::IdentityCorrupted => "This PC's Yoink identity is damaged, so it can't connect. Reset it, then connect your PCs again.".to_owned(),
        Notice::SettingsRecoveredFromCorruption => "Your settings were damaged, so Yoink went back to the defaults. Check your settings and change anything you need.".to_owned(),
        Notice::StorageUnavailable => "Yoink can't save its settings, so changes will be lost when it closes. Check that your disk has free space.".to_owned(),
        Notice::OthersKeptOut => "Yoink started with Windows, so nobody else can use this PC yet. Turn on \"Other PCs may use this one\" in the settings to change that.".to_owned(),
        Notice::StartNotChanged => "Windows didn't let Yoink change whether it starts with Windows. Nothing has changed. Try again in a moment.".to_owned(),
        Notice::NetworkUnavailable => "Yoink couldn't start its network connection, so PCs can't connect. Close other programs that may use it, then restart Yoink.".to_owned(),
        Notice::AlreadyInRoom => "This PC is connected already. Disconnect it first, then try again.".to_owned(),
        Notice::DuplicateDeviceSession => "This PC is already connected there from another Yoink window. Close the other one, then try again.".to_owned(),
        Notice::AuthenticationRequired => "That PC doesn't know this one yet. Type the 6-digit code that it shows.".to_owned(),
        Notice::ProtocolError => "The other PC sent something Yoink didn't expect, so the connection was closed. Try again, and update Yoink if it keeps happening.".to_owned(),
        // The typed text is not repeated: the user still has it in the box.
        Notice::InvalidAddress(_) => "That isn't an address Yoink can connect to. Type an IP address such as 192.168.1.20.".to_owned(),
        Notice::IncompatibleVersion { peer_major, local_major } => format!(
            "The other PC runs Yoink version {peer_major} and this PC runs version {local_major}. Update both PCs to the same version."
        ),
        Notice::PairingFailed => "That code didn't work. Look at the code on the other PC and try again.".to_owned(),
        Notice::PairingLockedOut { seconds } => {
            let unit = if *seconds == 1 { "second" } else { "seconds" };
            format!("Too many wrong codes. Try again in {seconds} {unit}.")
        }
        Notice::JoinDenied => "The other PC said no. Let this one in there, then try again.".to_owned(),
        Notice::JoinTimedOut => "Nobody answered on the other PC in time. Let this one in there, then try again.".to_owned(),
        Notice::RoomFull => format!(
            "{MAX_ROOM_DEVICES} PCs are connected there already, and more don't fit. Disconnect one of them, then try again."
        ),
        Notice::RemovedByHost => "Another PC has disconnected this one. Connect it again if you want to go on.".to_owned(),
        Notice::RoomClosedByHost => "The connection was ended for all PCs.".to_owned(),
        Notice::ConnectionLostReconnecting => "The connection is lost. Yoink is trying again, so there is nothing to do yet.".to_owned(),
        Notice::DisconnectedTimeout => "The connection is lost. Check the network, and connect again if Yoink doesn't find its way back by itself.".to_owned(),
        Notice::FirewallBlocked { peer_name } => format!(
            "Couldn't reach {}. Check that Windows Firewall allows Yoink on both PCs.",
            display_name(peer_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::LayoutUpdateRejected => {
            "The desk was changed at the same moment, so that change was not taken. Move the PC once more.".to_owned()
        }
        Notice::DisplaysUnavailable => {
            "Yoink couldn't see this PC's screens, so no cursor can come here. Check the display settings.".to_owned()
        }
        Notice::LayoutSynced {
            total, unconfirmed, ..
        } => match &unconfirmed[..] {
            _ if *total == 0 => {
                "The new order counts as soon as another PC is here.".to_owned()
            }
            [] => "The new order counts on all PCs.".to_owned(),
            [one] => format!("The new order counts. {one} gets it as soon as it is back."),
            all => format!(
                "The new order counts. {} get it as soon as they are back.",
                all.join(", ")
            ),
        },
        Notice::NowHosting => {
            "This PC keeps the others together now. New PCs connect to it.".to_owned()
        }
        Notice::HostingAgain => "New PCs connect to this one again.".to_owned(),
        Notice::HostChanged { host_name } => format!(
            "{} keeps the PCs together now. New PCs connect to it.",
            display_name(host_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::HostReclaimed { host_name } => format!(
            "{} is back. New PCs connect to it again.",
            display_name(host_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::ControlRefused { peer_name } => format!(
            "{} doesn't let this PC in. Check the settings there: other PCs may use it, and sharing isn't paused.",
            display_name(peer_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::ControlBusy { peer_name } => format!(
            "{} is already controlling, or being controlled by, another PC. Try again when that ends.",
            display_name(peer_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::InputBlocked { peer_name } => format!(
            "{} blocked the mouse and keyboard, so control came back here. Answer any lock screen or admin prompt on that PC, then try again.",
            display_name(peer_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::RemoteSessionUnsupported => {
            "Mouse and keyboard sharing is off because this PC is used through Remote Desktop. Sign in at the PC itself to use it.".to_owned()
        }
        Notice::FloorChanged { holder_name } => format!(
            "{} is using the PC you control, so your keyboard and mouse just move your cursor there for now. It comes back to you when they pause.",
            display_name(holder_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::FloorRegained { target_name } => format!(
            "You are controlling {} again.",
            display_name(target_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::ClipboardTooLarge { peer_name, cap } => format!(
            "That copy is too big to share with {} (the limit is {}). It stayed on this PC.",
            display_name(peer_name, DEFAULT_DEVICE_NAME),
            format_size(*cap)
        ),
        Notice::ClipboardNotArrived { peer_name } => format!(
            "What you copied on {} didn't arrive here. Please copy it again.",
            display_name(peer_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::WindowNotShown { peer_name, why } => {
            let name = display_name(peer_name, DEFAULT_DEVICE_NAME);
            match why {
                WindowTrouble::NotAllowed => format!(
                    "Windows of this PC aren't shown on {name}, because that is switched off for it in the settings."
                ),
                WindowTrouble::Paused => format!(
                    "Sharing is paused on this PC, so no window is shown on {name}."
                ),
                WindowTrouble::Refused => format!(
                    "{name} doesn't show windows of this PC. Its user can allow that in the settings there."
                ),
                WindowTrouble::TooMany => format!(
                    "{name} can't show any more windows. Send one back first."
                ),
                WindowTrouble::NothingInFront => format!(
                    "There is no window in front that could be shown on {name}."
                ),
                WindowTrouble::NoOtherPc => {
                    "There is no other PC here to show the window on.".to_owned()
                }
                WindowTrouble::Unreachable => format!(
                    "Your window isn't shown on {name} any more, because that PC can't be reached."
                ),
                WindowTrouble::OldVersion => format!(
                    "{name} needs a newer version of Yoink to show windows."
                ),
                WindowTrouble::Closed => format!(
                    "The window you wanted to show on {name} is closed."
                ),
                WindowTrouble::NoPictures => format!(
                    "Windows doesn't let Yoink show that window on {name}."
                ),
            }
        }
        Notice::FilesArrived {
            peer_name,
            name,
            files,
        } => {
            let peer = display_name(peer_name, DEFAULT_DEVICE_NAME);
            match files {
                0 | 1 => {
                    let name = display_name(name, "A file");
                    format!("{name} from {peer} is in your Downloads folder.")
                }
                n => format!("{n} files from {peer} are in your Downloads folder."),
            }
        }
        Notice::FilesNotSent { peer_name, why } => {
            let name = display_name(peer_name, DEFAULT_DEVICE_NAME);
            match why {
                SendTrouble::NotAllowed => format!(
                    "Files don't go to {name}, because that is switched off for it in the settings."
                ),
                SendTrouble::Paused => {
                    "Sharing is paused on this PC, so no files leave it.".to_owned()
                }
                SendTrouble::Refused => format!(
                    "{name} doesn't take files from this PC. Its user can allow that in the settings there."
                ),
                SendTrouble::Unreachable => {
                    "Those files weren't sent, because that PC can't be reached.".to_owned()
                }
                SendTrouble::OldVersion => {
                    format!("{name} needs a newer version of Yoink to get files this way.")
                }
                SendTrouble::NotReadable => {
                    "Those files weren't sent: they can't be read, or there are too many.".to_owned()
                }
            }
        }
        Notice::EdgeObstructed { peer_name, side } => format!(
            "Your cursor can't get to {} {}: another monitor of this PC is connected there. \
             The host can change that on the Workspace page.",
            display_name(peer_name, DEFAULT_DEVICE_NAME),
            match side {
                Side::Left => "on the left",
                Side::Right => "on the right",
                Side::Top => "at the top",
                Side::Bottom => "at the bottom",
            }
        ),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::{BTreeMap, HashSet};

    use yoink_core::{DevicePermissions, RoomState, TrustedPeer};
    use yoink_proto::MAX_NAME_CHARS;

    use super::*;
    use crate::settings_vm::{PermissionKind, SettingsViewModel};
    use crate::test_support::{cert, device, member, snapshot};

    /// One value of every notice variant. The exhaustive match in
    /// `variant_number` fails to compile when a variant is added.
    fn every_notice() -> Vec<Notice> {
        [
            Notice::IdentityCorrupted,
            Notice::SettingsRecoveredFromCorruption,
            Notice::StorageUnavailable,
            Notice::OthersKeptOut,
            Notice::StartNotChanged,
            Notice::NetworkUnavailable,
            Notice::AlreadyInRoom,
            Notice::DuplicateDeviceSession,
            Notice::AuthenticationRequired,
            Notice::ProtocolError,
            Notice::InvalidAddress("deadbeefdeadbeefcafe{oops}".to_owned()),
            Notice::IncompatibleVersion {
                peer_major: 2,
                local_major: 1,
            },
            Notice::PairingFailed,
            Notice::PairingLockedOut { seconds: 90 },
            Notice::JoinDenied,
            Notice::JoinTimedOut,
            Notice::RoomFull,
            Notice::RemovedByHost,
            Notice::RoomClosedByHost,
            Notice::ConnectionLostReconnecting,
            Notice::DisconnectedTimeout,
            Notice::FirewallBlocked {
                peer_name: "x".repeat(300),
            },
            Notice::LayoutUpdateRejected,
            Notice::DisplaysUnavailable,
            Notice::NowHosting,
            Notice::HostingAgain,
            Notice::HostChanged {
                host_name: "Office PC".to_owned(),
            },
            Notice::HostReclaimed {
                host_name: "Workshop".to_owned(),
            },
            Notice::ControlRefused {
                peer_name: "Office PC".to_owned(),
            },
            Notice::ControlBusy {
                peer_name: "Workshop".to_owned(),
            },
            Notice::InputBlocked {
                peer_name: "Office PC".to_owned(),
            },
            Notice::RemoteSessionUnsupported,
            Notice::FloorChanged {
                holder_name: "Office PC".to_owned(),
            },
            Notice::FloorRegained {
                target_name: "Office PC".to_owned(),
            },
            Notice::LayoutSynced {
                confirmed: 1,
                total: 2,
                unconfirmed: vec!["Office PC".to_owned()],
            },
            Notice::ClipboardTooLarge {
                peer_name: "Office PC".to_owned(),
                cap: 33_554_432,
            },
            Notice::ClipboardNotArrived {
                peer_name: "Office PC".to_owned(),
            },
            Notice::EdgeObstructed {
                peer_name: "Office PC".to_owned(),
                side: Side::Left,
            },
        ]
        .into_iter()
        .chain(every_window_trouble())
        .chain(every_send_trouble())
        .chain([1, 3].map(|files| Notice::FilesArrived {
            peer_name: "Office PC".to_owned(),
            name: "letter.pdf".to_owned(),
            files,
        }))
        .collect()
    }

    fn every_send_trouble() -> impl Iterator<Item = Notice> {
        let all = [
            SendTrouble::NotAllowed,
            SendTrouble::Paused,
            SendTrouble::Refused,
            SendTrouble::Unreachable,
            SendTrouble::OldVersion,
            SendTrouble::NotReadable,
        ];
        all.into_iter().map(|why| Notice::FilesNotSent {
            peer_name: "Office PC".to_owned(),
            why,
        })
    }

    fn every_window_trouble() -> impl Iterator<Item = Notice> {
        let all = [
            WindowTrouble::NotAllowed,
            WindowTrouble::Paused,
            WindowTrouble::Refused,
            WindowTrouble::TooMany,
            WindowTrouble::NothingInFront,
            WindowTrouble::NoOtherPc,
            WindowTrouble::Unreachable,
            WindowTrouble::OldVersion,
            WindowTrouble::Closed,
            WindowTrouble::NoPictures,
        ];
        all.into_iter().map(|why| Notice::WindowNotShown {
            peer_name: "Office PC".to_owned(),
            why,
        })
    }

    fn variant_number(notice: &Notice) -> usize {
        match notice {
            Notice::IdentityCorrupted => 0,
            Notice::SettingsRecoveredFromCorruption => 1,
            Notice::StorageUnavailable => 2,
            Notice::NetworkUnavailable => 3,
            Notice::AlreadyInRoom => 4,
            Notice::DuplicateDeviceSession => 5,
            Notice::AuthenticationRequired => 6,
            Notice::ProtocolError => 7,
            Notice::InvalidAddress(_) => 8,
            Notice::IncompatibleVersion { .. } => 9,
            Notice::PairingFailed => 10,
            Notice::PairingLockedOut { .. } => 11,
            Notice::JoinDenied => 12,
            Notice::JoinTimedOut => 13,
            Notice::RoomFull => 14,
            Notice::RemovedByHost => 15,
            Notice::RoomClosedByHost => 16,
            Notice::ConnectionLostReconnecting => 17,
            Notice::DisconnectedTimeout => 18,
            Notice::FirewallBlocked { .. } => 19,
            Notice::LayoutUpdateRejected => 20,
            Notice::DisplaysUnavailable => 21,
            Notice::NowHosting => 22,
            Notice::HostingAgain => 23,
            Notice::HostChanged { .. } => 24,
            Notice::HostReclaimed { .. } => 25,
            Notice::ControlRefused { .. } => 26,
            Notice::ControlBusy { .. } => 27,
            Notice::InputBlocked { .. } => 28,
            Notice::RemoteSessionUnsupported => 29,
            Notice::FloorChanged { .. } => 31,
            Notice::FloorRegained { .. } => 32,
            Notice::LayoutSynced { .. } => 30,
            Notice::ClipboardTooLarge { .. } => 33,
            Notice::ClipboardNotArrived { .. } => 34,
            Notice::EdgeObstructed { .. } => 35,
            Notice::WindowNotShown { .. } => 36,
            Notice::OthersKeptOut => 37,
            Notice::StartNotChanged => 38,
            Notice::FilesNotSent { .. } => 39,
            Notice::FilesArrived { .. } => 40,
        }
    }

    /// The longest run of consecutive ASCII hex digits in `text`.
    fn longest_hex_run(text: &str) -> usize {
        let mut longest = 0;
        let mut run = 0;
        for c in text.chars() {
            if c.is_ascii_hexdigit() {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        longest
    }

    #[test]
    fn every_notice_variant_renders_plain_english_text_without_secrets() {
        let notices = every_notice();
        let covered: HashSet<usize> = notices.iter().map(variant_number).collect();
        assert_eq!(covered.len(), 41);

        let mut texts = HashSet::new();
        for notice in &notices {
            let text = render_notice_text(notice);
            assert!(!text.trim().is_empty(), "{notice:?}");
            assert!(!text.contains('{') && !text.contains('}'), "{text}");
            assert!(longest_hex_run(&text) <= 8, "{text}");
            assert!(text.chars().count() < 200, "{text}");
            assert!(text.ends_with('.'), "{text}");
            assert!(!text.contains("deadbeef"), "{text}");
            texts.insert(text);
        }
        assert_eq!(texts.len(), notices.len(), "every notice reads differently");

        let firewall = render_notice_text(&Notice::FirewallBlocked {
            peer_name: "x".repeat(300),
        });
        assert!(firewall.contains(&"x".repeat(MAX_NAME_CHARS)));
        assert!(!firewall.contains(&"x".repeat(MAX_NAME_CHARS + 1)));
        assert_eq!(
            render_notice_text(&Notice::FirewallBlocked {
                peer_name: "Laptop".to_owned()
            }),
            "Couldn't reach Laptop. Check that Windows Firewall allows Yoink on both PCs."
        );
        let version = render_notice_text(&Notice::IncompatibleVersion {
            peer_major: 2,
            local_major: 1,
        });
        assert!(version.contains("version 2") && version.contains("version 1"));
        assert_eq!(
            render_notice_text(&Notice::PairingLockedOut { seconds: 90 }),
            "Too many wrong codes. Try again in 90 seconds."
        );
        assert_eq!(
            render_notice_text(&Notice::PairingLockedOut { seconds: 1 }),
            "Too many wrong codes. Try again in 1 second."
        );

        assert_eq!(notice_severity(&Notice::IdentityCorrupted), Severity::Error);
        assert_eq!(
            notice_severity(&Notice::ConnectionLostReconnecting),
            Severity::Warning
        );
        assert_eq!(notice_severity(&Notice::JoinDenied), Severity::Info);

        let mut s = snapshot();
        s.notices = vec![Notice::RoomFull, Notice::NetworkUnavailable];
        let banners = notice_banners(&s);
        assert_eq!(banners.len(), 2);
        assert_eq!(banners[1].index, 1);
        assert_eq!(banners[1].severity, Severity::Error);
        assert_eq!(banners[0].text, render_notice_text(&Notice::RoomFull));
    }

    /// The engine's auto-dismiss classes and the banner severities are
    /// two matches over the same variants (contract.rs keeps the TTLs,
    /// this file keeps the colours): a drift makes a blocking notice
    /// vanish or a transient one pin itself. For every variant,
    /// `auto_dismiss_ms` is `None` exactly on the Error group.
    #[test]
    fn auto_dismiss_classes_match_severities() {
        for notice in every_notice() {
            let sticky = notice.auto_dismiss_ms().is_none();
            let error = notice_severity(&notice) == Severity::Error;
            assert_eq!(sticky, error, "{notice:?}");
        }
    }

    #[test]
    fn input_notices_render() {
        let name = |n: &str| n.to_owned();
        let cases = [
            (
                Notice::ControlRefused {
                    peer_name: name("Office PC"),
                },
                "Office PC doesn't let this PC in. Check the settings there: other PCs may use it, and sharing isn't paused.",
                Severity::Info,
            ),
            (
                Notice::ControlBusy {
                    peer_name: name("Workshop"),
                },
                "Workshop is already controlling, or being controlled by, another PC. Try again when that ends.",
                Severity::Info,
            ),
            (
                Notice::InputBlocked {
                    peer_name: name("Laptop"),
                },
                "Laptop blocked the mouse and keyboard, so control came back here. Answer any lock screen or admin prompt on that PC, then try again.",
                Severity::Warning,
            ),
            (
                Notice::RemoteSessionUnsupported,
                "Mouse and keyboard sharing is off because this PC is used through Remote Desktop. Sign in at the PC itself to use it.",
                Severity::Warning,
            ),
        ];
        for (notice, text, severity) in cases {
            assert_eq!(render_notice_text(&notice), text);
            assert_eq!(notice_severity(&notice), severity, "{notice:?}");
        }

        // Peer names are cleaned and capped like every other notice,
        // and a full-length name still fits the banner limit.
        let long = render_notice_text(&Notice::InputBlocked {
            peer_name: format!("{}\u{202E}", "x".repeat(300)),
        });
        assert!(long.starts_with(&format!("{} blocked", "x".repeat(MAX_NAME_CHARS))));
        assert!(!long.contains('\u{202E}'));
        assert!(long.chars().count() < 200, "{long}");
        assert_eq!(
            render_notice_text(&Notice::ControlBusy {
                peer_name: String::new()
            }),
            "Yoink device is already controlling, or being controlled by, another PC. Try again when that ends."
        );
    }

    #[test]
    fn host_change_and_reclaim_notices_render() {
        // The promotion and reclaim notices named by ADR 0009 §1.7.
        assert_eq!(
            render_notice_text(&Notice::NowHosting),
            "This PC keeps the others together now. New PCs connect to it."
        );
        assert_eq!(
            render_notice_text(&Notice::HostingAgain),
            "New PCs connect to this one again."
        );

        // A member whose walk landed under a successor (not the original host). The
        // variant decides the wording, so later roster state cannot rewrite it.
        let mut s = snapshot();
        s.room = RoomState::Joined;
        s.original_host = Some(device(3));
        s.roster = vec![
            member(2, "Office PC", true, true),
            member(1, "Desk PC", false, true),
            member(3, "Workshop", false, true),
        ];
        s.notices = vec![Notice::HostChanged {
            host_name: "Office PC".to_owned(),
        }];
        assert_eq!(
            notice_banners(&s)[0].text,
            "Office PC keeps the PCs together now. New PCs connect to it."
        );

        // The original host is back.
        s.roster[0].is_host = false;
        s.roster[2].is_host = true;
        s.notices = vec![Notice::HostReclaimed {
            host_name: "Workshop".to_owned(),
        }];
        let banners = notice_banners(&s);
        assert_eq!(
            banners[0].text,
            "Workshop is back. New PCs connect to it again."
        );
        assert_eq!(banners[0].severity, Severity::Info);

        // A promotion banner still displayed when the original host reclaims keeps its
        // wording.
        s.notices = vec![
            Notice::HostChanged {
                host_name: "Office PC".to_owned(),
            },
            Notice::HostReclaimed {
                host_name: "Workshop".to_owned(),
            },
        ];
        let banners = notice_banners(&s);
        assert_eq!(
            banners[0].text,
            "Office PC keeps the PCs together now. New PCs connect to it."
        );
        assert_eq!(
            banners[1].text,
            "Workshop is back. New PCs connect to it again."
        );
    }

    /// Only what is missing is worth a word.
    #[test]
    fn a_new_order_that_everybody_has_is_not_announced() {
        let mut s = snapshot();
        let synced = |unconfirmed: &[&str]| Notice::LayoutSynced {
            confirmed: 1,
            total: 1 + unconfirmed.len(),
            unconfirmed: unconfirmed.iter().map(|&name| name.to_owned()).collect(),
        };
        s.notices = vec![synced(&[]), synced(&["Laptop"])];
        let banners = notice_banners(&s);
        let [only] = &banners[..] else {
            panic!("{banners:?}");
        };
        assert_eq!(only.index, 1);
        let text = "The new order counts. Laptop gets it as soon as it is back.";
        assert_eq!(only.text, text);
    }

    #[test]
    fn settings_view_model_lists_trusted_devices_with_default_permissions_on() {
        let mut s = snapshot();
        s.settings.sharing_paused = true;
        s.settings.close_to_tray = false;
        s.trusted_peers = vec![
            TrustedPeer {
                device_id: device(4),
                cert_fp: cert(0x44),
                name: "Laptop".to_owned(),
                paired_unix_secs: 0,
                remember_for_rooms: true,
            },
            TrustedPeer {
                device_id: device(5),
                cert_fp: cert(0x55),
                name: "Tablet".to_owned(),
                paired_unix_secs: 0,
                remember_for_rooms: true,
            },
        ];
        let narrowed = DevicePermissions {
            allow_clipboard: false,
            ..DevicePermissions::default()
        };
        s.settings.per_device = BTreeMap::from([(device(5), narrowed.clone())]);

        let vm = SettingsViewModel::from_snapshot(&s);
        assert_eq!(vm.device_name, "Desk PC");
        assert!(vm.sharing_paused);
        assert!(!vm.close_to_tray);
        assert_eq!(vm.trusted_devices.len(), 2);

        let laptop = &vm.trusted_devices[0];
        assert_eq!(laptop.device_id, device(4));
        assert_eq!(laptop.name, "Laptop");
        assert_eq!(laptop.fp_prefix, "44444444");
        assert_eq!(laptop.permissions, DevicePermissions::default());
        assert_eq!(laptop.toggles.len(), 4);
        assert!(laptop.toggles.iter().all(|t| t.enabled));
        let labels: HashSet<&str> = laptop.toggles.iter().map(|t| t.label).collect();
        assert_eq!(labels.len(), 4);
        assert!(!laptop.remove_label.is_empty());

        let tablet = &vm.trusted_devices[1];
        assert_eq!(tablet.permissions, narrowed);
        let clipboard = tablet
            .toggles
            .iter()
            .find(|t| t.kind == PermissionKind::Clipboard)
            .unwrap();
        assert!(!clipboard.enabled);

        // Flipping a toggle gives the permissions to send back.
        assert_eq!(
            PermissionKind::Clipboard.with(&tablet.permissions, true),
            DevicePermissions::default()
        );
        assert!(
            !PermissionKind::Control
                .with(&tablet.permissions, false)
                .allow_control
        );
    }

    /// P4-T5: the too-large notice names the peer and the cap in human
    /// units, and lands as a dismissable warning.
    #[test]
    fn clipboard_too_large_notice_reads_plain_english() {
        let notice = Notice::ClipboardTooLarge {
            peer_name: "Laptop".to_owned(),
            cap: 33_554_432,
        };
        assert_eq!(notice_severity(&notice), Severity::Warning);
        let text = render_notice_text(&notice);
        assert!(text.contains("Laptop"), "{text}");
        assert!(text.contains("32.0 MB"), "{text}");
        assert!(text.contains("too big"), "{text}");
    }
}
