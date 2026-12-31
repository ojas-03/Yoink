//! What the window's header and the workspace page say: the state of this PC, each PC on
//! the desk, the room, and what went from one PC to another lately.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use yoink_core::{
    ControlState, DevicePermissions, MemberInfo, RoomState, ShareDirection, ShareKind, Snapshot,
    TransferEnd, TransferState, format_size,
};
use yoink_proto::{DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, DeviceId};

use crate::display_name;
use crate::rooms_vm::format_pairing_code;
use crate::roster_vm::{control_hint, member_display_name, peer_name};
use crate::settings_vm::{PermissionKind, PermissionToggle};
use crate::windows_vm::shared_window_rows;

/// So many of the latest things are shown.
const LATEST: usize = 6;

/// How something stands, which is also its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// It works.
    Good,
    /// It is at work.
    Busy,
    /// The user should know.
    Warning,
    /// Nothing is going on.
    Quiet,
}

/// The bar at the top of every page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderViewModel {
    /// This PC: `"DELTAX · #0d53fb91"`.
    pub device: String,
    /// `"Hosting · 2 PCs linked"`.
    pub state: String,
    /// How that is meant.
    pub tone: Tone,
    /// Nothing leaves this PC.
    pub paused: bool,
}

impl HeaderViewModel {
    /// Builds it from a snapshot.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let name = display_name(&s.this_device.name, DEFAULT_DEVICE_NAME);
        let device = match s.this_device.fp_prefix.as_str() {
            "" => name,
            id => format!("{name} · #{id}"),
        };
        let linked = || {
            let online = s.roster.iter().filter(|m| m.online || is_self(s, m));
            match online.count() {
                0 | 1 => "no other PC yet".to_owned(),
                n => format!("{n} PCs linked"),
            }
        };
        let paused = s.settings.sharing_paused;
        let (state, tone) = match s.room {
            RoomState::Idle if s.looking_for.is_some() => {
                ("Looking for your room".to_owned(), Tone::Busy)
            }
            RoomState::Idle => ("Not in a room".to_owned(), Tone::Quiet),
            RoomState::Joining => ("Joining…".to_owned(), Tone::Busy),
            RoomState::Reconnecting => ("Reconnecting…".to_owned(), Tone::Warning),
            RoomState::Hosting | RoomState::Joined if paused => {
                ("Sharing paused".to_owned(), Tone::Warning)
            }
            RoomState::Hosting => (format!("Hosting · {}", linked()), Tone::Good),
            RoomState::Joined => (format!("Connected · {}", linked()), Tone::Good),
        };
        Self {
            device,
            state,
            tone,
            paused,
        }
    }
}

/// Whose cursor is on a PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorHere {
    /// This PC's own user's.
    Mine,
    /// Somebody else's, from the PC with this name.
    From(String),
}

/// One PC of the room: on the desk, and on its card beside that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcViewModel {
    /// Which one.
    pub device: DeviceId,
    /// Its name.
    pub name: String,
    /// `"#a86a8956"`.
    pub id: String,
    /// It is this one.
    pub is_self: bool,
    /// `"This PC · Host"`, `"Connected"` or the like.
    pub state: &'static str,
    /// How that is meant.
    pub tone: Tone,
    /// `"2560 × 1440"`, or how many displays it has.
    pub displays: String,
    /// Its address without the port.
    pub address: Option<String>,
    /// Whose cursors are there now.
    pub cursors: Vec<CursorHere>,
    /// How long it takes there and back: `"1.2 ms"`.
    pub round_trip: Option<String>,
    /// Files that are dropped on it go there.
    pub takes_files: bool,
    /// What it may do here, in the order of [`PermissionKind::ALL`]. Empty for this one.
    pub toggles: Vec<PermissionToggle>,
    /// The same, to be changed.
    pub permissions: DevicePermissions,
    /// A window of this PC can be shown on it.
    pub can_show_window: bool,
    /// This PC hosts the room and can remove it from there.
    pub can_remove: bool,
    /// It has made the room, and hosts it again when it comes back (ADR 0009).
    pub made_room: bool,
}

/// The card about the room.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomCard {
    /// The room's name.
    pub title: String,
    /// Where others reach it, or who hosts it.
    pub place: Option<String>,
    /// `"Hosting"`.
    pub state: &'static str,
    /// How that is meant.
    pub tone: Tone,
    /// `"896 543"`, only on the PC that hosts it.
    pub code: Option<String>,
    /// What happens when this PC leaves.
    pub leave_hint: Option<String>,
    /// Only the host may end it for everybody.
    pub can_close: bool,
}

/// Never shows the code (I6).
impl std::fmt::Debug for RoomCard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomCard")
            .field("title", &self.title)
            .field("state", &self.state)
            .field("has_code", &self.code.is_some())
            .finish_non_exhaustive()
    }
}

/// What a [`Handoff`] is about, for its icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffKind {
    /// Files and folders.
    Files,
    /// A clipboard.
    Clipboard,
    /// A window.
    Window,
}

/// How a [`Handoff`] stands.
#[derive(Debug, Clone, PartialEq)]
pub enum HandoffState {
    /// It is over: how it went, or how long ago that was.
    Over(String, Tone),
    /// Files under way: names the transfer in `Command::CancelTransfer`, and how far it
    /// is, from 0 to 1.
    Running(u64, f32),
    /// A window that is away: names it in `Command::EndWindow`, and what that does.
    Away(u64, &'static str),
}

/// Something that goes or went from one PC to another.
#[derive(Debug, Clone, PartialEq)]
pub struct Handoff {
    /// What it is.
    pub kind: HandoffKind,
    /// Its name.
    pub title: String,
    /// From or to where, and how large.
    pub detail: String,
    /// How it stands.
    pub state: HandoffState,
}

/// Everything on the workspace page but for the arrangement of the PCs.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceViewModel {
    /// The PCs in the room, this one first. Without a room only this one.
    pub pcs: Vec<PcViewModel>,
    /// The room; `None` when this PC is in none.
    pub room: Option<RoomCard>,
    /// This PC goes back into a room by itself; which one, in a sentence.
    pub looking_for: Option<String>,
    /// What is under way first, then the latest.
    pub handoffs: Vec<Handoff>,
    /// What the zone for files says.
    pub zone: String,
    /// Files dropped into the zone go to this PC.
    pub zone_target: Option<DeviceId>,
    /// The cursor stays on this PC.
    pub cursor_locked: bool,
    /// The hotkey for that.
    pub lock_hotkey: String,
    /// Somebody else uses this PC, or this one uses another.
    pub can_take_back: bool,
    /// There is a PC that a window can be sent to.
    pub can_send_window: bool,
    /// The hotkey that undoes the current state, in a sentence.
    pub control_hint: Option<String>,
}

impl WorkspaceViewModel {
    /// Builds it from a snapshot. `unix_secs` is the time now.
    pub fn from_snapshot(s: &Snapshot, unix_secs: u64) -> Self {
        let mut pcs: Vec<PcViewModel> = s.roster.iter().map(|m| pc(s, m)).collect();
        pcs.sort_by_key(|pc| !pc.is_self);
        if pcs.is_empty() {
            pcs.push(alone(s));
        }
        let mut takers = pcs.iter().filter(|pc| pc.takes_files);
        let (first, more) = (takers.next(), takers.next().is_some());
        let zone = match first {
            _ if more => {
                "Drag any file onto one of the PCs above, or across the edge of the screen to it."
                    .to_owned()
            }
            Some(pc) => format!(
                "Drag any file here or across the edge of the screen to send it directly to {}.",
                pc.name
            ),
            None if pcs.len() > 1 => {
                "No other PC takes files from this one at the moment.".to_owned()
            }
            None => "Once another PC is in the room, files you drag here go to it.".to_owned(),
        };
        let zone_target = first.filter(|_| !more).map(|pc| pc.device);
        let can_send_window = pcs.iter().any(|pc| pc.can_show_window);
        Self {
            room: room_card(s),
            looking_for: s.looking_for.as_deref().map(|room| {
                let room = display_name(room, DEFAULT_ROOM_NAME);
                format!(
                    "Yoink goes back into “{room}” by itself, as soon as one of its PCs is there."
                )
            }),
            handoffs: handoffs(s, unix_secs),
            zone,
            zone_target,
            cursor_locked: s.cursor_locked,
            lock_hotkey: s.settings.lock_cursor_hotkey.to_string(),
            can_take_back: s.control != ControlState::Local,
            can_send_window,
            control_hint: control_hint(s),
            pcs,
        }
    }

    /// The PC with this id in the layout.
    pub fn pc(&self, device: yoink_layout::DeviceId) -> Option<&PcViewModel> {
        self.pcs.iter().find(|pc| pc.device.0 == device.0)
    }
}

fn is_self(s: &Snapshot, member: &MemberInfo) -> bool {
    member.device_id == s.this_device.id
}

fn pc(s: &Snapshot, member: &MemberInfo) -> PcViewModel {
    let device = member.device_id;
    let is_self = is_self(s, member);
    let (state, tone) = match (is_self, member.is_host, member.online) {
        (true, true, _) => ("This PC · Host", Tone::Good),
        (true, false, _) => ("This PC", Tone::Good),
        (false, true, true) => ("Host", Tone::Good),
        (false, false, true) => ("Connected", Tone::Good),
        (false, _, false) => ("Offline", Tone::Quiet),
    };
    let permissions = s.settings.per_device.get(&device);
    let permissions = permissions.cloned().unwrap_or_default();
    let toggles = PermissionKind::ALL.iter().filter(|_| !is_self);
    let toggles = toggles.map(|&kind| PermissionToggle {
        kind,
        label: kind.short_label(),
        enabled: kind.is_allowed(&permissions),
    });
    let there = member.online && !is_self;
    let displays = member.monitors.iter();
    let displays = displays.map(|m| (m.rect.width(), m.rect.height()));
    PcViewModel {
        device,
        name: member_display_name(member),
        id: format!("#{}", member.cert_fp.prefix_hex()),
        is_self,
        state,
        tone,
        displays: displays_text(&displays.collect::<Vec<_>>()),
        address: address(&member.addrs).map(|at| at.ip().to_string()),
        cursors: cursors_on(s, device, is_self),
        round_trip: s.round_trips.get(&device).map(|time| time_text(*time)),
        takes_files: there
            && !s.settings.sharing_paused
            && PermissionKind::Files.is_allowed(&permissions)
            && PermissionKind::Clipboard.is_allowed(&permissions),
        toggles: toggles.collect(),
        permissions,
        can_show_window: there,
        can_remove: s.room == RoomState::Hosting && !is_self,
        made_room: s.original_host == Some(device),
    }
}

/// This PC while it is in no room.
fn alone(s: &Snapshot) -> PcViewModel {
    PcViewModel {
        device: s.this_device.id,
        name: display_name(&s.this_device.name, DEFAULT_DEVICE_NAME),
        id: format!("#{}", s.this_device.fp_prefix),
        is_self: true,
        state: "This PC",
        tone: Tone::Good,
        displays: String::new(),
        address: None,
        cursors: vec![CursorHere::Mine],
        round_trip: None,
        takes_files: false,
        toggles: Vec::new(),
        permissions: DevicePermissions::default(),
        can_show_window: false,
        can_remove: false,
        made_room: false,
    }
}

/// Our own cursor is on this PC or on the one we control. Of the others we only know who
/// is here.
fn cursors_on(s: &Snapshot, device: DeviceId, is_self: bool) -> Vec<CursorHere> {
    let (mine, visitor) = match s.control {
        ControlState::Local | ControlState::Entering(_) => (None, None),
        ControlState::Controlling(on) => (Some(on), None),
        ControlState::ControlledBy(by) => (None, Some(by)),
        ControlState::Mutual {
            controlling,
            controlled_by,
        } => (Some(controlling), Some(controlled_by)),
    };
    let mut there = Vec::new();
    if mine.map_or(is_self, |on| on == device) {
        there.push(CursorHere::Mine);
    }
    if let Some(by) = visitor.filter(|_| is_self) {
        there.push(CursorHere::From(peer_name(s, by)));
    }
    there
}

/// The address that a person on the same network would type.
fn address(all: &[SocketAddr]) -> Option<SocketAddr> {
    let of_a_network = |at: &&SocketAddr| match at.ip() {
        IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local(),
        IpAddr::V6(_) => false,
    };
    all.iter().find(of_a_network).or(all.first()).copied()
}

/// "2560 × 1440" for one display, or how many there are.
fn displays_text(all: &[(i32, i32)]) -> String {
    match all {
        [] => "No display".to_owned(),
        [(width, height)] => format!("{width} × {height}"),
        _ => format!("{} displays", all.len()),
    }
}

/// "1.2 ms", without a fraction from 10 on.
fn time_text(time: Duration) -> String {
    let ms = time.as_secs_f64() * 1_000.0;
    if ms < 9.95 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

fn room_card(s: &Snapshot) -> Option<RoomCard> {
    let (state, tone) = match s.room {
        RoomState::Idle => return None,
        RoomState::Hosting => ("Hosting", Tone::Good),
        RoomState::Joining => ("Joining…", Tone::Busy),
        RoomState::Joined => ("Connected", Tone::Good),
        RoomState::Reconnecting => ("Reconnecting…", Tone::Warning),
    };
    let hosts = s.room == RoomState::Hosting;
    let own = s.roster.iter().find(|m| is_self(s, m));
    let host = s.roster.iter().find(|m| m.is_host);
    let place = if hosts {
        own.and_then(|m| address(&m.addrs)).map(|at| at.to_string())
    } else {
        host.map(|m| format!("Hosted by {}", member_display_name(m)))
    };
    let code = s.host_pairing_code.as_ref().filter(|_| hosts);
    let next = s.next_host.filter(|_| hosts);
    let next = next.and_then(|next| s.roster.iter().find(|m| m.device_id == next));
    Some(RoomCard {
        title: display_name(
            s.active_room_name.as_deref().unwrap_or_default(),
            DEFAULT_ROOM_NAME,
        ),
        place,
        state,
        tone,
        code: code.map(|code| format_pairing_code(code.expose_display())),
        leave_hint: next.map(|m| {
            let name = display_name(&m.name, DEFAULT_DEVICE_NAME);
            format!("If you leave, {name} hosts the room.")
        }),
        can_close: hosts,
    })
}

/// "To DELTAX" or "From DELTAX".
fn way(direction: ShareDirection, peer: &str) -> String {
    match direction {
        ShareDirection::Out => format!("To {peer}"),
        ShareDirection::In => format!("From {peer}"),
    }
}

/// A file by its name, or how many there are.
fn files_text(name: &str, files: usize) -> String {
    match files {
        0 | 1 => name.rsplit('/').next().unwrap_or_default().to_owned(),
        n => format!("{n} files"),
    }
}

fn handoffs(s: &Snapshot, now: u64) -> Vec<Handoff> {
    let windows = shared_window_rows(s).into_iter().map(|window| Handoff {
        kind: HandoffKind::Window,
        title: window.title,
        detail: window.detail,
        state: HandoffState::Away(window.id, window.button),
    });
    let running = s.transfers.iter();
    let running = running.filter(|t| t.state == TransferState::Running && !t.ahead);
    let running = running.map(|t| {
        let way = way(t.direction, &peer_name(s, t.peer));
        let (done, total) = (format_size(t.done), format_size(t.total));
        Handoff {
            kind: HandoffKind::Files,
            title: files_text(&t.name, t.files),
            detail: if t.waiting {
                format!("{way} · waiting for that PC")
            } else {
                format!("{way} · {done} of {total}")
            },
            state: HandoffState::Running(t.id, part(t.done, t.total)),
        }
    });
    let latest = s.activity.iter().take(LATEST).map(|record| {
        let peer = peer_name(s, record.peer);
        let ago = ago_text(now.saturating_sub(record.unix_secs));
        match &record.what {
            ShareKind::Clipboard(formats) => Handoff {
                kind: HandoffKind::Clipboard,
                title: clipboard_text(formats).to_owned(),
                detail: match record.direction {
                    ShareDirection::Out => format!("Shared with {peer}"),
                    ShareDirection::In => format!("From {peer}"),
                },
                state: HandoffState::Over(ago, Tone::Quiet),
            },
            ShareKind::Files { name, files, end } => Handoff {
                kind: HandoffKind::Files,
                title: files_text(name, *files),
                detail: format!(
                    "{} · {}",
                    way(record.direction, &peer),
                    format_size(record.total_bytes)
                ),
                state: match end {
                    TransferEnd::Finished => HandoffState::Over("Done".to_owned(), Tone::Good),
                    TransferEnd::Cancelled | TransferEnd::GivenUp => {
                        HandoffState::Over("Stopped".to_owned(), Tone::Quiet)
                    }
                    _ => HandoffState::Over("Not complete".to_owned(), Tone::Warning),
                },
            },
        }
    });
    windows.chain(running).chain(latest).collect()
}

fn part(done: u64, total: u64) -> f32 {
    match total {
        0 => 1.0,
        total => (done as f64 / total as f64).min(1.0) as f32,
    }
}

/// What a copy was, by the most telling of its formats (proto 1.5: 1 text, 2 HTML, 3 RTF,
/// 4 and 5 picture, 6 picture files; proto 1.6: 7 files).
fn clipboard_text(formats: &[u8]) -> &'static str {
    let has = |ids: &[u8]| formats.iter().any(|id| ids.contains(id));
    match () {
        () if has(&[7]) => "Copied files",
        () if has(&[1, 2, 3]) => "Copied text",
        () if has(&[4, 5, 6]) => "Copied picture",
        () => "Clipboard",
    }
}

/// How long ago something was. It needn't be a clock.
fn ago_text(secs: u64) -> String {
    match secs {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{} min ago", secs / 60),
        _ => format!("{} h ago", secs / 3_600),
    }
}

#[cfg(test)]
mod tests;
