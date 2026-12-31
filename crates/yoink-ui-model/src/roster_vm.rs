//! The room screen (spec 3.7): the room's status, the host's pairing
//! code, the members, who has the mouse and keyboard (phase-3 §1.15),
//! and notices in plain English.

use std::fmt;

use yoink_core::{
    ControlState, MemberInfo, Notice, RoomState, Snapshot, WindowTrouble, format_size,
};
use yoink_layout::Side;
use yoink_proto::{DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, DeviceId, MAX_ROOM_DEVICES};

use crate::display_name;
use crate::rooms_vm::format_pairing_code;

/// Status text for the host's own row.
const STATUS_HOST: &str = "Host";

/// Status text for a connected member.
const STATUS_ONLINE: &str = "Online";

/// Status text for a member the host has lost touch with.
const STATUS_OFFLINE: &str = "Offline — reconnecting";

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

/// One chip beside the room's status: who has the mouse and keyboard,
/// or that the cursor is locked here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlChip {
    /// E.g. `"Controlled by Laptop"`.
    pub text: String,
    /// Highlight it: input is crossing between PCs right now.
    pub accent: bool,
}

/// One device in the room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRow {
    /// The device, for [`yoink_core::Command::RemoveMember`].
    pub device_id: DeviceId,
    /// The name, followed by `" (#<short id>)"` when another member has
    /// the same name.
    pub display_name: String,
    /// The device hosts the room.
    pub is_host: bool,
    /// The device created the room and takes it back automatically when
    /// it returns (host migration, ADR 0009); show an "original host"
    /// badge.
    pub is_original_host: bool,
    /// The device is this PC.
    pub is_self: bool,
    /// The host has a connection to the device.
    pub online: bool,
    /// Show a "Remove" action: this PC hosts the room and the row is
    /// another device.
    pub can_remove: bool,
    /// Show an action that opens the list of this PC's windows: the row is
    /// another device, and it can be reached.
    pub can_show_window: bool,
    /// `"Host"`, `"Online"` or `"Offline — reconnecting"`.
    pub status_text: String,
}

/// Everything the room screen shows. `Debug` hides the pairing code
/// (invariant I6).
#[derive(Clone, PartialEq, Eq)]
pub struct RoomScreenViewModel {
    /// The room lifecycle state.
    pub state: RoomState,
    /// The room's name.
    pub room_title: String,
    /// The state in plain words, different for every state.
    pub status_badge: String,
    /// The pairing code as `"123 456"`. Only while hosting.
    pub pairing_code_display: Option<String>,
    /// The devices in the room, in snapshot order.
    pub members: Vec<MemberRow>,
    /// Notices to show as banners, oldest first.
    pub notice_banners: Vec<NoticeBanner>,
    /// Show a "Leave room" action.
    pub can_leave: bool,
    /// Beside "Leave room", who takes over when the host leaves, e.g.
    /// `"Laptop will host"`. `Some` only while this PC hosts with an
    /// online migration successor (ADR 0009 §1.2); members get no hint.
    pub leave_hint: Option<String>,
    /// Show a "Close room for everyone" action: only this room's host
    /// may end the room for all members (ADR 0009 §1.11).
    pub can_close_room: bool,
    /// Control-state chips, see [`control_chips`]. Empty while input is
    /// local and the cursor is free.
    pub control_chips: Vec<ControlChip>,
    /// The hotkey that undoes the current state, in a sentence; `None`
    /// when there is nothing to undo.
    pub control_hint: Option<String>,
    /// The cursor is locked to this PC (the "Keep the cursor on this PC"
    /// switch).
    pub cursor_locked: bool,
    /// Recent clipboard shares, newest first (phase-4 P4-T5): the
    /// "Recent shares" card. Format kinds and sizes only — never
    /// content (invariant I6).
    pub activity: Vec<ShareRow>,
}

/// One clipboard share in the room page's "Recent shares" list
/// (phase-4 P4-T5). Carries no content: kinds, size, peer and age.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRow {
    /// `"→"` for a share we sent, `"←"` for one we received.
    pub arrow: &'static str,
    /// The session peer's display name.
    pub peer_name: String,
    /// Short labels for the advertised formats, e.g. `["text",
    /// "image"]` — one badge per kind.
    pub kinds: Vec<&'static str>,
    /// The advertised total, e.g. `"4.0 KB"`.
    pub size_text: String,
    /// How long ago, e.g. `"just now"`, `"5 min ago"`.
    pub ago_text: String,
}

impl fmt::Debug for RoomScreenViewModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoomScreenViewModel")
            .field("state", &self.state)
            .field("room_title", &self.room_title)
            .field("status_badge", &self.status_badge)
            .field(
                "pairing_code_display",
                &self.pairing_code_display.as_ref().map(|_| "<redacted>"),
            )
            .field("members", &self.members)
            .field("notice_banners", &self.notice_banners)
            .field("can_leave", &self.can_leave)
            .field("leave_hint", &self.leave_hint)
            .field("can_close_room", &self.can_close_room)
            .field("control_chips", &self.control_chips)
            .field("control_hint", &self.control_hint)
            .field("cursor_locked", &self.cursor_locked)
            .field("activity", &self.activity)
            .finish()
    }
}

impl RoomScreenViewModel {
    /// Builds the room screen from a snapshot.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let viewer_hosts = s.room == RoomState::Hosting;
        let members = s
            .roster
            .iter()
            .map(|member| {
                let display_name = member_display_name(member);
                let is_self = member.device_id == s.this_device.id;
                // `online` describes the host's link to a device, so it
                // says nothing about the host's own row.
                let status_text = if member.is_host {
                    STATUS_HOST
                } else if member.online {
                    STATUS_ONLINE
                } else {
                    STATUS_OFFLINE
                };
                MemberRow {
                    device_id: member.device_id,
                    display_name,
                    is_host: member.is_host,
                    is_original_host: s.original_host == Some(member.device_id),
                    is_self,
                    online: member.online,
                    can_remove: viewer_hosts && !is_self,
                    can_show_window: member.online && !is_self,
                    status_text: status_text.to_owned(),
                }
            })
            .collect();
        let pairing_code_display = if viewer_hosts {
            s.host_pairing_code
                .as_ref()
                .map(|code| format_pairing_code(code.expose_display()))
        } else {
            None
        };
        // The named successor is a roster member by construction; a
        // missing entry means the hint cannot name anyone, so none is
        // shown.
        let leave_hint = if viewer_hosts {
            s.next_host
                .and_then(|next| s.roster.iter().find(|m| m.device_id == next))
                .map(|m| format!("{} will host", display_name(&m.name, DEFAULT_DEVICE_NAME)))
        } else {
            None
        };
        Self {
            state: s.room,
            room_title: display_name(
                s.active_room_name.as_deref().unwrap_or_default(),
                DEFAULT_ROOM_NAME,
            ),
            status_badge: status_badge(s.room).to_owned(),
            pairing_code_display,
            members,
            notice_banners: notice_banners(s),
            can_leave: s.room != RoomState::Idle,
            leave_hint,
            can_close_room: viewer_hosts,
            control_chips: control_chips(s),
            control_hint: control_hint(s),
            cursor_locked: s.cursor_locked,
            activity: activity_rows(s),
        }
    }
}

/// The room page's "Recent shares" rows: every [`crate::ShareDirection`]
/// mapped to its arrow, wire format ids to short labels (they are the
/// protocol's stable kind ids), sizes to human units and `unix_secs` to
/// relative age.
fn activity_rows(s: &Snapshot) -> Vec<ShareRow> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    s.activity
        .iter()
        .map(|record| ShareRow {
            arrow: match record.direction {
                yoink_core::ShareDirection::Out => "→",
                yoink_core::ShareDirection::In => "←",
            },
            peer_name: peer_name(s, record.peer),
            kinds: record.formats.iter().map(|id| share_kind(*id)).collect(),
            size_text: format_size(record.total_bytes),
            ago_text: ago_text(now.saturating_sub(record.unix_secs)),
        })
        .collect()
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

/// A clipboard wire format id as a short label (proto 1.5: 1 text,
/// 2 HTML, 3 RTF, 4 and 5 image, 6 image files; proto 1.6: 7 files;
/// anything newer shows as "data").
fn share_kind(wire_id: u8) -> &'static str {
    match wire_id {
        1 => "text",
        2 => "HTML",
        3 => "RTF",
        4..=6 => "image",
        7 => "files",
        _ => "data",
    }
}

/// An age in seconds as a relative label: the activity list needn't be
/// a clock.
fn ago_text(secs: u64) -> String {
    if secs < 60 {
        "just now".to_owned()
    } else if secs < 3_600 {
        format!("{} min ago", secs / 60)
    } else {
        format!("{} h ago", secs / 3_600)
    }
}

/// A member's name, followed by `" (#<short id>)"` when another member
/// has the same name.
fn member_display_name(member: &MemberInfo) -> String {
    let name = display_name(&member.name, DEFAULT_DEVICE_NAME);
    match &member.display_disambiguator {
        Some(short_id) => format!("{name} (#{short_id})"),
        None => name,
    }
}

/// The roster name of `device`, as the member list shows it. A device
/// missing from the roster gets the default device name.
fn roster_name(s: &Snapshot, device: DeviceId) -> String {
    s.roster
        .iter()
        .find(|m| m.device_id == device)
        .map_or_else(|| DEFAULT_DEVICE_NAME.to_owned(), member_display_name)
}

/// The control-state chips: `"Connecting to <name>…"` while an enter
/// waits for its answer, `"Controlling <name>"`, `"Controlled by
/// <name>"` — both under mutual control (ADR 0013) — then `"Cursor
/// locked"` when the cursor is pinned here.
pub fn control_chips(s: &Snapshot) -> Vec<ControlChip> {
    let mut chips = Vec::new();
    match s.control {
        ControlState::Local => {}
        ControlState::Entering(d) => chips.push(format!("Connecting to {}…", roster_name(s, d))),
        ControlState::Controlling(d) => chips.push(format!("Controlling {}", roster_name(s, d))),
        ControlState::ControlledBy(d) => chips.push(format!("Controlled by {}", roster_name(s, d))),
        ControlState::Mutual {
            controlling,
            controlled_by,
        } => {
            chips.push(format!("Controlling {}", roster_name(s, controlling)));
            chips.push(format!("Controlled by {}", roster_name(s, controlled_by)));
        }
    }
    let mut chips: Vec<ControlChip> = chips
        .into_iter()
        .map(|text| ControlChip { text, accent: true })
        .collect();
    if s.cursor_locked {
        chips.push(ControlChip {
            text: "Cursor locked".to_owned(),
            accent: false,
        });
    }
    chips
}

/// How to undo the current state: the take-back hotkey during a
/// session, else the lock-cursor hotkey while locked.
fn control_hint(s: &Snapshot) -> Option<String> {
    let panic = s.settings.panic_hotkey;
    match s.control {
        // Mutual too (ADR 0013): the panic ends every leg, local input
        // included.
        ControlState::ControlledBy(_) | ControlState::Mutual { .. } => Some(format!(
            "Press {panic} to take this PC's mouse and keyboard back."
        )),
        ControlState::Controlling(_) => Some(format!(
            "Press {panic} to bring the mouse and keyboard back to this PC."
        )),
        ControlState::Local | ControlState::Entering(_) => s.cursor_locked.then(|| {
            format!(
                "The cursor stays on this PC. Press {} to unlock it.",
                s.settings.lock_cursor_hotkey
            )
        }),
    }
}

/// The room state in plain words.
fn status_badge(state: RoomState) -> &'static str {
    match state {
        RoomState::Idle => "Not in a room",
        RoomState::Hosting => "Hosting",
        RoomState::Joining => "Joining…",
        RoomState::Joined => "Connected",
        RoomState::Reconnecting => "Reconnecting…",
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
        .map(|(index, notice)| NoticeBanner {
            index,
            text: render_notice_text(notice),
            severity: notice_severity(notice),
            dismissable: notice.auto_dismiss_ms().is_none(),
        })
        .collect()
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
        | Notice::EdgeObstructed { .. } => Severity::Warning,
        Notice::AlreadyInRoom
        | Notice::OthersKeptOut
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
        Notice::IdentityCorrupted => "This PC's Yoink identity is damaged, so rooms can't be used. Reset it, then pair your devices again.".to_owned(),
        Notice::SettingsRecoveredFromCorruption => "Your settings were damaged, so Yoink went back to the defaults. Check your settings and change anything you need.".to_owned(),
        Notice::StorageUnavailable => "Yoink can't save its settings, so changes will be lost when it closes. Check that your disk has free space.".to_owned(),
        Notice::OthersKeptOut => "Yoink started with Windows, so nobody else can use this PC yet. Turn on \"Let paired devices control this PC\" in the settings to change that.".to_owned(),
        Notice::StartNotChanged => "Windows didn't let Yoink change whether it starts with Windows. Nothing has changed. Try again in a moment.".to_owned(),
        Notice::NetworkUnavailable => "Yoink couldn't start its network connection, so rooms won't work. Close other programs that may use it, then restart Yoink.".to_owned(),
        Notice::AlreadyInRoom => "This PC is already in a room. Leave that room first, then try again.".to_owned(),
        Notice::DuplicateDeviceSession => "This PC is already connected to that room from another Yoink window. Close the other one, then try again.".to_owned(),
        Notice::AuthenticationRequired => "The host doesn't know this PC yet. Enter the 6-digit code shown on the host to pair.".to_owned(),
        Notice::ProtocolError => "The other PC sent something Yoink didn't expect, so the connection was closed. Try again, and update Yoink if it keeps happening.".to_owned(),
        // The typed text is not repeated: the user still has it in the box.
        Notice::InvalidAddress(_) => "That isn't an address Yoink can connect to. Type an IP address such as 192.168.1.20.".to_owned(),
        Notice::IncompatibleVersion { peer_major, local_major } => format!(
            "The other PC runs Yoink version {peer_major} and this PC runs version {local_major}. Update both PCs to the same version."
        ),
        Notice::PairingFailed => "That code didn't work. Check the code on the host's screen and try again.".to_owned(),
        Notice::PairingLockedOut { seconds } => {
            let unit = if *seconds == 1 { "second" } else { "seconds" };
            format!("Too many wrong codes. Try again in {seconds} {unit}.")
        }
        Notice::JoinDenied => "The host said no to your request to join. Ask the host to let you in, then try again.".to_owned(),
        Notice::JoinTimedOut => "The host didn't answer in time. Ask the host to watch for your request, then try again.".to_owned(),
        Notice::RoomFull => format!(
            "That room already has {MAX_ROOM_DEVICES} PCs, the most it can hold. Ask someone to leave, then try again."
        ),
        Notice::RemovedByHost => "The host removed this PC from the room. Ask the host if you want to join again.".to_owned(),
        Notice::RoomClosedByHost => "The host closed the room. Create or join another room to carry on.".to_owned(),
        Notice::ConnectionLostReconnecting => "Lost the connection to the room. Yoink is reconnecting, so there is nothing to do yet.".to_owned(),
        Notice::DisconnectedTimeout => "Couldn't reconnect to the room, so this PC has left it. Check the network, then join again.".to_owned(),
        Notice::FirewallBlocked { peer_name } => format!(
            "Couldn't reach {}. Check that Windows Firewall allows Yoink on both PCs.",
            display_name(peer_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::LayoutUpdateRejected => {
            "The layout changed while you were editing, so that change was refused. Try again from the current layout.".to_owned()
        }
        Notice::DisplaysUnavailable => {
            "Yoink couldn't see this PC's monitors, so other devices can't link to them. Check the display settings.".to_owned()
        }
        Notice::LayoutSynced {
            confirmed,
            total,
            unconfirmed,
        } => {
            let device_word = |n: usize| if n == 1 { "device" } else { "devices" };
            if *total == 0 {
                "Layout saved — no other devices are online right now.".to_owned()
            } else if unconfirmed.is_empty() {
                format!("Layout synced to {} {}.", total, device_word(*total))
            } else {
                let names = unconfirmed.join(", ");
                format!(
                    "Layout synced to {confirmed} of {total} {} — {names} didn't confirm and will pick it up when back online.",
                    device_word(*total)
                )
            }
        }
        Notice::NowHosting => {
            "You now host this room. Approve joins and arrange screens here.".to_owned()
        }
        Notice::HostingAgain => "You're hosting again.".to_owned(),
        Notice::HostChanged { host_name } => format!(
            "{} now hosts the room.",
            display_name(host_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::HostReclaimed { host_name } => format!(
            "{} took the room back.",
            display_name(host_name, DEFAULT_DEVICE_NAME)
        ),
        Notice::ControlRefused { peer_name } => format!(
            "{} refused control. On that PC, check that Settings allows control and sharing isn't paused.",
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
        Notice::EdgeObstructed { peer_name, side } => format!(
            "Your cursor can't get to {} {}: another monitor of this PC is connected there. \
             The host can change that on the Layout page.",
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

    use yoink_core::{DevicePermissions, PairingCode, TrustedPeer};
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
        .collect()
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
    fn duplicate_member_names_display_short_id_suffix() {
        let mut s = snapshot();
        s.room = RoomState::Joined;
        let mut a = member(4, "Laptop", false, true);
        a.display_disambiguator = Some(device(4).short_hex());
        let mut b = member(5, "laptop", false, true);
        b.display_disambiguator = Some(device(5).short_hex());
        s.roster = vec![member(2, "Office PC", true, true), a, b];

        let names: Vec<String> = RoomScreenViewModel::from_snapshot(&s)
            .members
            .into_iter()
            .map(|m| m.display_name)
            .collect();
        assert_eq!(
            names,
            ["Office PC", "Laptop (#04040404)", "laptop (#05050505)"]
        );
    }

    #[test]
    fn every_notice_variant_renders_plain_english_text_without_secrets() {
        let notices = every_notice();
        let covered: HashSet<usize> = notices.iter().map(variant_number).collect();
        assert_eq!(covered.len(), 39);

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
        assert_eq!(
            RoomScreenViewModel::from_snapshot(&s).notice_banners,
            banners
        );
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
    fn host_sees_remove_actions_and_pairing_code_while_member_does_not() {
        let mut host = snapshot();
        host.room = RoomState::Hosting;
        host.active_room_name = Some("Office".to_owned());
        host.host_pairing_code = Some(PairingCode::parse("123456").unwrap());
        host.roster = vec![
            member(1, "Desk PC", true, true),
            member(4, "Laptop", false, true),
            member(5, "Tablet", false, false),
        ];
        let vm = RoomScreenViewModel::from_snapshot(&host);
        assert_eq!(vm.room_title, "Office");
        assert_eq!(vm.pairing_code_display.as_deref(), Some("123 456"));
        assert!(vm.can_leave);
        let rows: Vec<(bool, bool, &str)> = vm
            .members
            .iter()
            .map(|m| (m.is_self, m.can_remove, m.status_text.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                (true, false, "Host"),
                (false, true, "Online"),
                (false, true, "Offline — reconnecting"),
            ]
        );
        let debug = format!("{vm:?}");
        assert!(!debug.contains("123"), "{debug}");

        let mut joined = snapshot();
        joined.room = RoomState::Joined;
        joined.active_room_name = Some("Office".to_owned());
        // Never shown outside hosting, even if present.
        joined.host_pairing_code = Some(PairingCode::parse("123456").unwrap());
        joined.roster = vec![
            member(2, "Office PC", true, true),
            member(1, "Desk PC", false, true),
            member(4, "Laptop", false, true),
        ];
        let vm = RoomScreenViewModel::from_snapshot(&joined);
        assert_eq!(vm.pairing_code_display, None);
        assert!(vm.members.iter().all(|m| !m.can_remove));
        assert!(vm.members[1].is_self && !vm.members[0].is_self);
        assert_eq!(vm.members[0].status_text, "Host");
        assert!(vm.can_leave);

        let idle = RoomScreenViewModel::from_snapshot(&snapshot());
        assert!(!idle.can_leave);
        assert!(idle.members.is_empty());
    }

    #[test]
    fn control_chip_states_render() {
        let mut s = snapshot();
        s.room = RoomState::Joined;
        let mut twin = member(5, "Laptop", false, true);
        twin.display_disambiguator = Some(device(5).short_hex());
        s.roster = vec![
            member(2, "Office PC", true, true),
            member(1, "Desk PC", false, true),
            twin,
        ];
        let render = |s: &Snapshot| {
            let vm = RoomScreenViewModel::from_snapshot(s);
            let chips: Vec<(String, bool)> = vm
                .control_chips
                .into_iter()
                .map(|c| (c.text, c.accent))
                .collect();
            (chips, vm.control_hint)
        };
        let chip = |text: &str, accent| (text.to_owned(), accent);

        // Local and unlocked: nothing to show.
        assert_eq!(render(&s), (vec![], None));

        s.control = ControlState::Entering(device(2));
        assert_eq!(
            render(&s),
            (vec![chip("Connecting to Office PC…", true)], None)
        );

        s.control = ControlState::Controlling(device(2));
        assert_eq!(
            render(&s),
            (
                vec![chip("Controlling Office PC", true)],
                Some(
                    "Press ctrl+alt+shift+h to bring the mouse and keyboard back to this PC."
                        .to_owned()
                )
            )
        );

        // Names match the member list, disambiguator included.
        s.control = ControlState::ControlledBy(device(5));
        assert_eq!(
            render(&s),
            (
                vec![chip("Controlled by Laptop (#05050505)", true)],
                Some(
                    "Press ctrl+alt+shift+h to take this PC's mouse and keyboard back.".to_owned()
                )
            )
        );

        // A device the roster cannot name falls back to the default.
        s.control = ControlState::ControlledBy(device(9));
        assert_eq!(render(&s).0, vec![chip("Controlled by Yoink device", true)]);

        // ADR 0013: both directions at once show both chips.
        s.control = ControlState::Mutual {
            controlling: device(2),
            controlled_by: device(5),
        };
        assert_eq!(
            render(&s),
            (
                vec![
                    chip("Controlling Office PC", true),
                    chip("Controlled by Laptop (#05050505)", true)
                ],
                Some(
                    "Press ctrl+alt+shift+h to take this PC's mouse and keyboard back.".to_owned()
                )
            )
        );

        // Locked while local: the lock chip and how to unlock.
        s.control = ControlState::Local;
        s.cursor_locked = true;
        assert_eq!(
            render(&s),
            (
                vec![chip("Cursor locked", false)],
                Some("The cursor stays on this PC. Press ctrl+alt+l to unlock it.".to_owned())
            )
        );
        assert!(RoomScreenViewModel::from_snapshot(&s).cursor_locked);

        // Both: the session chip first, and its hint wins.
        s.control = ControlState::Controlling(device(2));
        let (chips, hint) = render(&s);
        assert_eq!(
            chips,
            vec![
                chip("Controlling Office PC", true),
                chip("Cursor locked", false)
            ]
        );
        assert!(hint.unwrap().contains("ctrl+alt+shift+h"));

        // The hint follows the configured hotkeys.
        s.settings.panic_hotkey = yoink_core::Hotkey::parse("ctrl+f12").unwrap();
        assert!(render(&s).1.unwrap().starts_with("Press ctrl+f12 "));
    }

    #[test]
    fn input_notices_render() {
        let name = |n: &str| n.to_owned();
        let cases = [
            (
                Notice::ControlRefused {
                    peer_name: name("Office PC"),
                },
                "Office PC refused control. On that PC, check that Settings allows control and sharing isn't paused.",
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
            "You now host this room. Approve joins and arrange screens here."
        );
        assert_eq!(
            render_notice_text(&Notice::HostingAgain),
            "You're hosting again."
        );

        // A member whose walk landed under a successor (not the
        // original host): "now hosts the room". The variant decides the
        // wording, so later roster state cannot rewrite it.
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
        assert_eq!(notice_banners(&s)[0].text, "Office PC now hosts the room.");

        // The original host took the room back.
        s.roster[0].is_host = false;
        s.roster[2].is_host = true;
        s.notices = vec![Notice::HostReclaimed {
            host_name: "Workshop".to_owned(),
        }];
        let banners = notice_banners(&s);
        assert_eq!(banners[0].text, "Workshop took the room back.");
        assert_eq!(banners[0].severity, Severity::Info);

        // A promotion banner still displayed when the original host
        // reclaims keeps its wording — it is not rewritten to "took the
        // room back".
        s.notices = vec![
            Notice::HostChanged {
                host_name: "Office PC".to_owned(),
            },
            Notice::HostReclaimed {
                host_name: "Workshop".to_owned(),
            },
        ];
        let banners = notice_banners(&s);
        assert_eq!(banners[0].text, "Office PC now hosts the room.");
        assert_eq!(banners[1].text, "Workshop took the room back.");
    }

    #[test]
    fn close_room_for_everyone_shown_to_host_only() {
        let roster = || {
            vec![
                member(2, "Office PC", true, true),
                member(1, "Desk PC", false, true),
            ]
        };
        let mut host = snapshot();
        host.room = RoomState::Hosting;
        host.roster = vec![
            member(1, "Desk PC", true, true),
            member(2, "Laptop", false, true),
        ];
        let vm = RoomScreenViewModel::from_snapshot(&host);
        assert!(vm.can_close_room);
        assert!(vm.can_leave);

        // Members — joined or reconnecting — get neither the close
        // action nor the next-host leave hint, only "Leave room".
        for state in [RoomState::Joined, RoomState::Reconnecting] {
            let mut s = snapshot();
            s.room = state;
            s.roster = roster();
            s.next_host = Some(device(1));
            let vm = RoomScreenViewModel::from_snapshot(&s);
            assert!(!vm.can_close_room, "{state:?}");
            assert!(vm.leave_hint.is_none(), "{state:?}");
            assert!(vm.can_leave, "{state:?}");
        }
    }

    #[test]
    fn leave_hint_names_next_host() {
        let mut s = snapshot();
        s.room = RoomState::Hosting;
        s.roster = vec![
            member(1, "Desk PC", true, true),
            member(2, "Laptop", false, true),
            member(3, "Tablet", false, false),
        ];
        s.next_host = Some(device(2));
        let vm = RoomScreenViewModel::from_snapshot(&s);
        assert_eq!(vm.leave_hint.as_deref(), Some("Laptop will host"));

        // The hint names the original host when it is next in line.
        s.roster.push(member(4, "Workshop", false, true));
        s.original_host = Some(device(4));
        s.next_host = Some(device(4));
        let vm = RoomScreenViewModel::from_snapshot(&s);
        assert_eq!(vm.leave_hint.as_deref(), Some("Workshop will host"));

        // No online successor, or one the roster cannot name: no hint.
        s.next_host = None;
        assert_eq!(RoomScreenViewModel::from_snapshot(&s).leave_hint, None);
        s.next_host = Some(device(9));
        assert_eq!(RoomScreenViewModel::from_snapshot(&s).leave_hint, None);
    }

    #[test]
    fn original_host_badge_marks_room_creator() {
        let mut s = snapshot();
        s.room = RoomState::Joined;
        s.original_host = Some(device(3));
        s.roster = vec![
            member(2, "Office PC", true, true),
            member(1, "Desk PC", false, true),
            member(3, "Workshop", false, true),
        ];
        let vm = RoomScreenViewModel::from_snapshot(&s);
        let flags: Vec<bool> = vm.members.iter().map(|m| m.is_original_host).collect();
        assert_eq!(flags, [false, false, true]);

        // Without a record (a host that does not speak migration, or
        // one that has not sent it yet) nothing is badged.
        s.original_host = None;
        let vm = RoomScreenViewModel::from_snapshot(&s);
        assert!(vm.members.iter().all(|m| !m.is_original_host));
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

    /// P4-T5: the room page's "Recent shares" rows render direction,
    /// peer (roster first, then paired devices), kind labels, size and
    /// relative age — metadata only.
    #[test]
    fn activity_rows_show_direction_peer_kinds_size_and_age() {
        use yoink_core::{ShareDirection, ShareRecord};

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut s = snapshot();
        s.room = RoomState::Joined;
        s.roster = vec![
            member(2, "Office PC", true, true),
            member(4, "Laptop", false, true),
        ];
        s.trusted_peers = vec![TrustedPeer {
            device_id: device(5),
            cert_fp: cert(0x55),
            name: "Tablet".to_owned(),
            paired_unix_secs: 0,
            remember_for_rooms: true,
        }];
        s.activity = vec![
            ShareRecord {
                direction: ShareDirection::Out,
                peer: device(4),
                formats: vec![1, 4],
                total_bytes: 4_096,
                unix_secs: now - 120,
            },
            // A peer that left still keeps its paired name.
            ShareRecord {
                direction: ShareDirection::In,
                peer: device(5),
                formats: vec![1],
                total_bytes: 840,
                unix_secs: now - 7_200,
            },
        ];

        let rows = RoomScreenViewModel::from_snapshot(&s).activity;
        assert_eq!(rows.len(), 2);

        assert_eq!(rows[0].arrow, "→");
        assert_eq!(rows[0].peer_name, "Laptop");
        assert_eq!(rows[0].kinds, ["text", "image"]);
        assert_eq!(rows[0].size_text, "4.0 KB");
        assert_eq!(rows[0].ago_text, "2 min ago");

        assert_eq!(rows[1].arrow, "←");
        assert_eq!(rows[1].peer_name, "Tablet");
        assert_eq!(rows[1].kinds, ["text"]);
        assert_eq!(rows[1].size_text, "840 B");
        assert_eq!(rows[1].ago_text, "2 h ago");

        // A fresh record reads "just now".
        s.activity = vec![ShareRecord {
            direction: ShareDirection::In,
            peer: device(4),
            formats: vec![2],
            total_bytes: 1_048_576 + 200_000,
            unix_secs: now,
        }];
        let rows = RoomScreenViewModel::from_snapshot(&s).activity;
        assert_eq!(rows[0].kinds, ["HTML"]);
        assert_eq!(rows[0].size_text, "1.2 MB");
        assert_eq!(rows[0].ago_text, "just now");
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
