//! What stands at the top of the window, and what the page of the PCs says: how they hold
//! together, each of them, and what goes from one to another.

use std::net::SocketAddr;
use std::time::Duration;

use yoink_core::{
    ControlState, DEFAULT_PORT, DevicePermissions, MemberInfo, RoomState, ShareDirection,
    ShareKind, Snapshot, TransferEnd, TransferState, format_size,
};
use yoink_proto::{DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, DeviceId};

use crate::display_name;
use crate::rooms_vm::format_pairing_code;
use crate::roster_vm::{member_display_name, peer_name};
use crate::settings_vm::{PermissionKind, PermissionToggle, hotkey_text};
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

/// What stands at the top of every page: the one thing that matters most right now, and
/// what the user may want to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderViewModel {
    /// `"Connected to DELTAX"`.
    pub state: String,
    /// How that is meant.
    pub tone: Tone,
    /// What the button beside it does.
    pub action: Option<HeaderAction>,
    /// The keys that do the same. Whoever uses another PC cannot get at the button.
    pub keys: Option<String>,
}

/// What can be done right at the top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderAction {
    /// Nothing leaves this PC, and nothing gets in.
    Pause,
    /// The end of that.
    Resume,
    /// The mouse and the keyboard come back to this PC.
    TakeBack,
    /// The cursor may leave this PC again.
    LetGo,
}

impl HeaderAction {
    /// What stands on the button.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pause => "Pause sharing",
            Self::Resume => "Resume sharing",
            Self::TakeBack => "Take back",
            Self::LetGo => "Let it go",
        }
    }
}

impl HeaderViewModel {
    /// Builds it from a snapshot.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let on_the_way = matches!(s.room, RoomState::Idle | RoomState::Joining);
        let (state, tone, action) = match s.control {
            _ if s.settings.sharing_paused => {
                let state = "Sharing is paused".to_owned();
                (state, Tone::Warning, Some(HeaderAction::Resume))
            }
            // If somebody is here, that comes first.
            ControlState::ControlledBy(by)
            | ControlState::Mutual {
                controlled_by: by, ..
            } => {
                let state = format!("{} is using this PC", peer_name(s, by));
                (state, Tone::Busy, Some(HeaderAction::TakeBack))
            }
            ControlState::Controlling(on) => {
                let state = format!("Your mouse is on {}", peer_name(s, on));
                (state, Tone::Busy, Some(HeaderAction::TakeBack))
            }
            _ if s.cursor_locked && !on_the_way => {
                let state = "The cursor stays on this PC".to_owned();
                (state, Tone::Warning, Some(HeaderAction::LetGo))
            }
            _ => {
                let (state, tone) = how_connected(s);
                (state, tone, (!on_the_way).then_some(HeaderAction::Pause))
            }
        };
        let keys = match action {
            Some(HeaderAction::TakeBack) => Some(s.settings.panic_hotkey),
            Some(HeaderAction::LetGo) => Some(s.settings.lock_cursor_hotkey),
            _ => None,
        };
        Self {
            state,
            tone,
            action,
            keys: keys.map(hotkey_text),
        }
    }
}

fn how_connected(s: &Snapshot) -> (String, Tone) {
    let (state, tone) = match s.room {
        RoomState::Idle if s.looking_for.is_some() => ("Looking for your PCs…", Tone::Busy),
        RoomState::Idle => ("Not connected", Tone::Quiet),
        RoomState::Joining => ("Connecting…", Tone::Busy),
        RoomState::Reconnecting => ("Connection lost, trying again…", Tone::Warning),
        RoomState::Hosting | RoomState::Joined => {
            let there = s.roster.iter().filter(|m| m.online && !is_self(s, m));
            let there: Vec<&MemberInfo> = there.collect();
            return match there[..] {
                [] => ("No other PC here yet".to_owned(), Tone::Quiet),
                [only] => {
                    let name = member_display_name(only);
                    (format!("Connected to {name}"), Tone::Good)
                }
                _ => (format!("Connected to {} PCs", there.len()), Tone::Good),
            };
        }
    };
    (state.to_owned(), tone)
}

/// Whose cursor is on a PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorHere {
    /// This PC's own user's.
    Mine,
    /// Somebody else's, from the PC with this name.
    From(String),
}

/// One PC: on the desk, and what there is to say about it below that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcViewModel {
    /// Which one.
    pub device: DeviceId,
    /// Its name.
    pub name: String,
    /// `"#a86a8956"`: whoever lets it in somewhere can compare that.
    pub id: String,
    /// It is this one.
    pub is_self: bool,
    /// `"This PC"`, `"Connected"` or `"Not here now"`.
    pub state: &'static str,
    /// How that is meant.
    pub tone: Tone,
    /// `"Connected, 6 ms · 2560 × 1600"`.
    pub about: String,
    /// How long it takes there and back, while it is there: `"6 ms"`.
    pub round_trip: Option<String>,
    /// Whose cursors are there now.
    pub cursors: Vec<CursorHere>,
    /// Files that are dropped on it go there.
    pub takes_files: bool,
    /// What it may do here, in the order of [`PermissionKind::ALL`]. Empty for this one.
    pub toggles: Vec<PermissionToggle>,
    /// The same, to be changed.
    pub permissions: DevicePermissions,
    /// A window of this PC can be shown on it.
    pub can_show_window: bool,
    /// This PC can disconnect it from all of them.
    pub can_remove: bool,
    /// Its sharing is paused: for this one right away, for the others as the
    /// room says it. Nothing crosses their edges while it is.
    pub paused: bool,
}

/// How this PC and the others hold together.
#[derive(Clone, PartialEq, Eq)]
pub struct Connection {
    /// Through whom, and what happens when this PC goes.
    pub about: String,
    /// It is only just being made: with which PC, if that is known.
    pub joining: bool,
    /// The PC that new ones connect to, if it is another one. Its user lets them in.
    pub there: Option<String>,
    /// Where new PCs reach that one, or this: `"192.168.1.20"`.
    pub address: Option<String>,
    /// `"896 543"`. None if the PC that new ones connect to has told none.
    pub code: Option<String>,
    /// This PC may end it for everybody.
    pub can_end: bool,
}

/// Never shows the code (I6).
impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("about", &self.about)
            .field("has_code", &self.code.is_some())
            .finish_non_exhaustive()
    }
}

/// What an [`Activity`] is about, for its icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    /// Files and folders.
    Files,
    /// A clipboard.
    Clipboard,
    /// A window.
    Window,
}

/// How an [`Activity`] stands.
#[derive(Debug, Clone, PartialEq)]
pub enum ActivityState {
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
pub struct Activity {
    /// What it is.
    pub kind: ActivityKind,
    /// Its name.
    pub title: String,
    /// From or to where, and how large.
    pub detail: String,
    /// How it stands.
    pub state: ActivityState,
}

/// Everything on the page of the PCs but for their order.
#[derive(Debug, Clone, PartialEq)]
pub struct PcsViewModel {
    /// The connected PCs, this one first. Without a connection only this one.
    pub pcs: Vec<PcViewModel>,
    /// What holds them together; `None` when this PC is on its own.
    pub connection: Option<Connection>,
    /// This PC connects again by itself; with what, in a sentence.
    pub looking_for: Option<String>,
    /// What is under way first, then the latest.
    pub activity: Vec<Activity>,
    /// Files that are dropped anywhere in the window go to this PC: it is the only one.
    pub drop_target: Option<DeviceId>,
    /// The cursor stays on this PC.
    pub cursor_locked: bool,
    /// The keys for that: `"Ctrl+Alt+L"`.
    pub lock_hotkey: String,
}

impl PcsViewModel {
    /// Builds it from a snapshot. `unix_secs` is the time now.
    pub fn from_snapshot(s: &Snapshot, unix_secs: u64) -> Self {
        let mut pcs: Vec<PcViewModel> = s.roster.iter().map(|m| pc(s, m)).collect();
        pcs.sort_by_key(|pc| !pc.is_self);
        if pcs.is_empty() {
            pcs.push(alone(s));
        }
        let mut takers = pcs.iter().filter(|pc| pc.takes_files);
        let (first, more) = (takers.next(), takers.next().is_some());
        let drop_target = first.filter(|_| !more).map(|pc| pc.device);
        Self {
            connection: connection(s),
            looking_for: s.looking_for.as_deref().map(|room| {
                let room = display_name(room, DEFAULT_ROOM_NAME);
                format!("“{room}” is not here yet. This PC connects by itself as soon as it is.")
            }),
            activity: activity(s, unix_secs),
            drop_target,
            cursor_locked: s.cursor_locked,
            lock_hotkey: hotkey_text(s.settings.lock_cursor_hotkey),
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
    let (state, tone) = match (is_self, member.online) {
        (true, _) => ("This PC", Tone::Good),
        (false, true) => ("Connected", Tone::Good),
        (false, false) => ("Not here now", Tone::Quiet),
    };
    let permissions = s.settings.per_device.get(&device);
    let permissions = permissions.cloned().unwrap_or_default();
    let toggles = PermissionKind::ALL.iter().filter(|_| !is_self);
    let toggles = toggles.map(|&kind| PermissionToggle {
        kind,
        label: kind.label(),
        enabled: kind.is_allowed(&permissions),
    });
    let there = member.online && !is_self;
    let displays = member.monitors.iter();
    let displays = displays.map(|m| (m.rect.width(), m.rect.height()));
    let displays = displays_text(&displays.collect::<Vec<_>>());
    let round_trip = s.round_trips.get(&device).filter(|_| there);
    let round_trip = round_trip.map(|time| time_text(*time));
    let id = format!("#{}", member.cert_fp.prefix_hex());
    let about = match &round_trip {
        Some(time) => format!("{state}, {time} · {displays}"),
        None if is_self => format!("{state} · {displays} · {id}"),
        None if member.online => format!("{state} · {displays}"),
        None => state.to_owned(),
    };
    PcViewModel {
        device,
        name: member_display_name(member),
        id,
        is_self,
        state,
        tone,
        about,
        round_trip,
        cursors: cursors_on(s, device, is_self),
        takes_files: there
            && !s.settings.sharing_paused
            && PermissionKind::Files.is_allowed(&permissions)
            && PermissionKind::Clipboard.is_allowed(&permissions),
        toggles: toggles.collect(),
        permissions,
        can_show_window: there,
        can_remove: s.room == RoomState::Hosting && !is_self,
        paused: if is_self {
            s.settings.sharing_paused
        } else {
            member.sharing_paused
        },
    }
}

/// This PC while it is connected to none.
fn alone(s: &Snapshot) -> PcViewModel {
    PcViewModel {
        device: s.this_device.id,
        name: display_name(&s.this_device.name, DEFAULT_DEVICE_NAME),
        id: format!("#{}", s.this_device.fp_prefix),
        is_self: true,
        state: "This PC",
        tone: Tone::Good,
        about: "This PC".to_owned(),
        round_trip: None,
        cursors: vec![CursorHere::Mine],
        takes_files: false,
        paused: s.settings.sharing_paused,
        toggles: Vec::new(),
        permissions: DevicePermissions::default(),
        can_show_window: false,
        can_remove: false,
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

fn connection(s: &Snapshot) -> Option<Connection> {
    if s.room == RoomState::Idle {
        return None;
    }
    let hosts = s.room == RoomState::Hosting;
    let host = s.roster.iter().find(|m| m.is_host);
    let next = s.next_host.filter(|_| hosts);
    let next = next.and_then(|next| s.roster.iter().find(|m| m.device_id == next));
    let about = match (s.room, next, host) {
        (RoomState::Joining, ..) => {
            format!(
                "Connecting… Somebody may have to let this PC in on the other one. Its number is #{}.",
                s.this_device.fp_prefix
            )
        }
        (RoomState::Hosting, Some(next), _) => format!(
            "New PCs connect to this one. When it leaves, {} takes over.",
            member_display_name(next)
        ),
        (RoomState::Hosting, None, _) => "New PCs connect to this one.".to_owned(),
        (_, _, Some(host)) => format!("New PCs connect to {}.", member_display_name(host)),
        _ => "It comes back by itself once the other PC is there again.".to_owned(),
    };
    // In a room of another PC its host has told the code, and the new one connects there.
    let joined = s.room == RoomState::Joined;
    let code = s.host_pairing_code.as_ref().filter(|_| hosts || joined);
    let port = s.listen_port.unwrap_or(DEFAULT_PORT);
    let own = s.this_device.address.map(|at| SocketAddr::new(at, port));
    let address = if hosts { own } else { s.host_address };
    let address = address.filter(|_| code.is_some());
    Some(Connection {
        about,
        joining: s.room == RoomState::Joining,
        there: host.filter(|_| joined).map(member_display_name),
        address: address.map(|at| match at.port() {
            DEFAULT_PORT => at.ip().to_string(),
            _ => at.to_string(),
        }),
        code: code.map(|code| format_pairing_code(code.expose_display())),
        can_end: hosts,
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

fn activity(s: &Snapshot, now: u64) -> Vec<Activity> {
    let windows = shared_window_rows(s).into_iter().map(|window| Activity {
        kind: ActivityKind::Window,
        title: window.title,
        detail: window.detail,
        state: ActivityState::Away(window.id, window.button),
    });
    let running = s.transfers.iter();
    let running = running.filter(|t| t.state == TransferState::Running && !t.ahead);
    let running = running.map(|t| {
        let way = way(t.direction, &peer_name(s, t.peer));
        let (done, total) = (format_size(t.done), format_size(t.total));
        Activity {
            kind: ActivityKind::Files,
            title: files_text(&t.name, t.files),
            detail: if t.waiting {
                format!("{way}, waiting for that PC")
            } else {
                format!("{way}, {done} of {total}")
            },
            state: ActivityState::Running(t.id, part(t.done, t.total)),
        }
    });
    let latest = s.activity.iter().take(LATEST).map(|record| {
        let peer = peer_name(s, record.peer);
        let ago = ago_text(now.saturating_sub(record.unix_secs));
        match &record.what {
            ShareKind::Clipboard(formats) => Activity {
                kind: ActivityKind::Clipboard,
                title: clipboard_text(formats).to_owned(),
                detail: way(record.direction, &peer),
                state: ActivityState::Over(ago, Tone::Quiet),
            },
            ShareKind::Files { name, files, end } => Activity {
                kind: ActivityKind::Files,
                title: files_text(name, *files),
                detail: format!(
                    "{}, {}",
                    way(record.direction, &peer),
                    format_size(record.total_bytes)
                ),
                state: match end {
                    TransferEnd::Finished => ActivityState::Over(ago, Tone::Quiet),
                    TransferEnd::Cancelled | TransferEnd::GivenUp => {
                        ActivityState::Over("Stopped".to_owned(), Tone::Quiet)
                    }
                    _ => ActivityState::Over("Not complete".to_owned(), Tone::Warning),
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
