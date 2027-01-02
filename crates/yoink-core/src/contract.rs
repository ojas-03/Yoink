//! The core/UI contract (spec 3.3). The UI renders a [`Snapshot`] and
//! sends [`Command`]s; it holds no business logic. The engine runs on its
//! own thread and communicates only by messages, which keeps it testable
//! without a UI and makes the later service/UI split cheap.
//!
//! This is the full phase 1 contract.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use yoink_net::discovery::DiscoveredRoom;
use yoink_net::pairing::PairingCode;
use yoink_net::trust::TrustedPeer;
use yoink_platform::{
    AppPaths, Autostart, Clock, Displays, Hotkey, InputDevices, MapPlacement, OwnRights,
    SecretStore, StartState, SystemClock, UserRights, WindowId,
};
use yoink_proto::{DeviceId, RoomId, WireErrorCode};

use crate::files::TransferEnd;
use crate::persistence::{DevicePermissions, SavedRoom};
use crate::room::{MemberInfo, PendingJoin};
use crate::update::{UpdateState, Updates};

/// The UDP port the engine listens on by default. Fixed rather than
/// random so "join by address" needs only an IP: the joiner assumes this
/// port when the user types none.
pub const DEFAULT_PORT: u16 = 47_800;

/// How many events may wait for the UI before new ones are dropped. The
/// snapshot is the source of truth (notices and join requests live in it
/// too), so a dropped event loses no state; the cap only bounds memory if
/// the UI stops reading. A healthy UI drains the queue every frame.
pub(crate) const EVENT_QUEUE_CAPACITY: usize = 256;

/// The most clipboard shares kept in [`Snapshot::activity`]; the
/// oldest is dropped (phase-4, spec 4.4 — the feed shows format kinds
/// and sizes, never content).
pub const MAX_ACTIVITY: usize = 64;

/// Which way one clipboard share went (phase-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareDirection {
    /// The peer's clipboard was applied locally.
    In,
    /// Our clipboard was offered to the peer.
    Out,
}

/// What went from one PC to another.
#[derive(Clone, PartialEq, Eq)]
pub enum ShareKind {
    /// Somebody's clipboard, by the wire ids of its formats.
    Clipboard(Vec<u8>),
    /// Files: pasted, dragged or sent.
    Files {
        /// The first of them. Shown to the user, never logged (I6).
        name: String,
        /// How many there are.
        files: usize,
        /// How it ended.
        end: TransferEnd,
    },
}

impl fmt::Debug for ShareKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Clipboard(formats) => f.debug_tuple("Clipboard").field(formats).finish(),
            Self::Files { files, end, .. } => f
                .debug_struct("Files")
                .field("files", files)
                .field("end", end)
                .finish_non_exhaustive(),
        }
    }
}

/// One thing that went to or came from another PC, for the list of them (phase-4
/// P4-T3). Never content (invariant I6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRecord {
    /// Which way it went.
    pub direction: ShareDirection,
    /// The session peer.
    pub peer: DeviceId,
    /// What it was.
    pub what: ShareKind,
    /// How large all of it is.
    pub total_bytes: u64,
    /// When it happened, wall-clock seconds since the UNIX epoch —
    /// shown to the user, never used for timeouts.
    pub unix_secs: u64,
}

/// How a [`TransferInfo`] stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferState {
    /// Under way, or waiting for the program that pastes.
    Running,
    /// Over. It stays in [`Snapshot::transfers`] for a few seconds, or until
    /// [`Command::DismissTransfer`] if a paste here did not get everything.
    Ended(TransferEnd),
}

/// How a [`SharedWindow`] stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedWindowState {
    /// The other PC has not answered yet.
    Connecting,
    /// It is shown there, or here.
    Live,
    /// Its user has minimised it, so there is nothing to see.
    Minimized,
    /// The other PC is out of reach. It goes on when it comes back soon.
    Away,
}

/// A window of one PC that is shown on another (phase 6).
#[derive(Clone, PartialEq, Eq)]
pub struct SharedWindow {
    /// What [`Command::EndWindow`] names it by.
    pub id: u64,
    /// The other PC.
    pub peer: DeviceId,
    /// `Out` when it is a window of this PC.
    pub direction: ShareDirection,
    /// Which one it is then.
    pub window: Option<WindowId>,
    /// What it calls itself. Shown to the user, never logged (I6).
    pub title: String,
    /// How it stands.
    pub state: SharedWindowState,
}

impl fmt::Debug for SharedWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedWindow")
            .field("id", &self.id)
            .field("direction", &self.direction)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Why files do not go to another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendTrouble {
    /// The user of this PC has switched it off for that one.
    NotAllowed,
    /// The user of this PC has paused all sharing.
    Paused,
    /// The other PC does not take them.
    Refused,
    /// The other PC cannot be reached.
    Unreachable,
    /// Its Yoink is too old for this.
    OldVersion,
    /// They cannot be read.
    NotReadable,
}

/// Why a window of this PC is not shown on another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowTrouble {
    /// The user of this PC has switched it off for that one.
    NotAllowed,
    /// The user of this PC has paused all sharing.
    Paused,
    /// The other PC does not take it.
    Refused,
    /// As many are shown as can be.
    TooMany,
    /// Nothing that could be shown is in front.
    NothingInFront,
    /// There is no other PC to show it on.
    NoOtherPc,
    /// The other PC cannot be reached.
    Unreachable,
    /// Its Yoink is too old for this.
    OldVersion,
    /// The window is closed.
    Closed,
    /// Windows gives no pictures of it.
    NoPictures,
}

/// One copy of files between this PC and another (phase 5). Every paste is
/// one, and so is fetching a small copy before anyone has pasted it.
#[derive(Clone, PartialEq, Eq)]
pub struct TransferInfo {
    /// What [`Command::CancelTransfer`] names it by.
    pub id: u64,
    /// The other PC.
    pub peer: DeviceId,
    /// Which way the files go.
    pub direction: ShareDirection,
    /// The path of the file at work. Shown to the user, never logged (I6).
    pub name: String,
    /// The number of that file, from 1, and how many there are.
    pub file: usize,
    /// See [`Self::file`]. Folders are not counted.
    pub files: usize,
    /// Bytes behind.
    pub done: u64,
    /// Bytes of all files together.
    pub total: u64,
    /// The average of the last seconds.
    pub bytes_per_sec: u64,
    /// Files that could not be had.
    pub failed: usize,
    /// Files and folders that were copied but are not offered: links,
    /// whatever cannot be looked at, and names no other PC would take.
    pub left_out: usize,
    /// Fetched before anyone has pasted it.
    pub ahead: bool,
    /// The connection broke. The transfer goes on when it comes back soon.
    pub waiting: bool,
    /// How long it has been running, or ran.
    pub running_ms: u64,
    /// Whether it still runs.
    pub state: TransferState,
}

impl fmt::Debug for TransferInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferInfo")
            .field("id", &self.id)
            .field("direction", &self.direction)
            .field("file", &self.file)
            .field("files", &self.files)
            .field("done", &self.done)
            .field("total", &self.total)
            .field("failed", &self.failed)
            .field("left_out", &self.left_out)
            .field("ahead", &self.ahead)
            .field("waiting", &self.waiting)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// The most notices kept in [`Snapshot::notices`]; the oldest is dropped
/// first. Enough for a screenful the user can work through, and bounds
/// the snapshot if something raises notices in a loop.
pub const MAX_NOTICES: usize = 16;

/// Identity of the device this process runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// The device id (hash of the device public key). All zeros while the
    /// identity is unavailable (see [`Snapshot::identity_corrupted`]).
    pub id: DeviceId,
    /// The first 8 hex characters of the certificate fingerprint, shown so
    /// users can compare devices. Empty while the identity is unavailable.
    pub fp_prefix: String,
    /// Display name reported to other devices in a room.
    pub name: String,
    /// Where others on the network reach it, for "join by address". Only while it hosts.
    pub address: Option<IpAddr>,
}

/// Device settings as the UI shows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The effective, sanitised device name: the user's choice or, if none
    /// was set, the computer name.
    pub device_name: String,
    /// When `true`, no input, clipboard or stream data leaves this device.
    pub sharing_paused: bool,
    /// Closing the main window hides Yoink to the tray instead of quitting.
    pub close_to_tray: bool,
    /// The global master switch (I9): peers may control this device's
    /// input only while it is on. Default on. Off as well after Windows has started
    /// Yoink, until somebody here turns it on, unless [`Self::open_after_start`] is on.
    pub allow_control: bool,
    /// Whether Windows starts Yoink when its user signs in.
    pub start_with_windows: StartState,
    /// Others may use this PC right after that. Default off.
    pub open_after_start: bool,
    /// The key combo that returns control to this device at once (I2).
    /// Default Ctrl+Alt+Shift+H.
    pub panic_hotkey: Hotkey,
    /// The key combo that pins the cursor to this device so edge
    /// crossings stop firing. Default Ctrl+Alt+L.
    pub lock_cursor_hotkey: Hotkey,
    /// The key combo that shows the window in front on the other PC, or sends
    /// it back. Default Ctrl+Alt+W.
    pub send_window_hotkey: Hotkey,
    /// A window that another PC shows leaves the screen of this one, and a small
    /// widget stays. Default on.
    pub windows_leave: bool,
    /// Where the topology mini-map sits while this device is controlled
    /// (phase-3b §P3b-B).
    pub minimap_placement: MapPlacement,
    /// What each peer may do. Peers without an entry get
    /// [`DevicePermissions::default`].
    pub per_device: BTreeMap<DeviceId, DevicePermissions>,
    /// Whether this device shares its clipboard at all (phase-4).
    /// On by default — the Settings Clipboard card can switch it off.
    pub clipboard_sharing: bool,
}

/// How the engine is set up. [`EngineConfig::production`] gives the real
/// configuration; tests swap in temporary paths, a fake clock and a fake
/// secret store.
pub struct EngineConfig {
    /// Where settings, identity, trust store and saved rooms live.
    pub paths: AppPaths,
    /// Encrypts the identity at rest.
    pub secrets: Arc<dyn SecretStore>,
    /// Source of time for timestamps and timeouts.
    pub clock: Arc<dyn Clock>,
    /// The local UDP address for the QUIC endpoint. Port 0 picks a free
    /// port; [`Snapshot::listen_port`] shows the one in use.
    pub bind_addr: SocketAddr,
    /// Whether to advertise and browse rooms over mDNS. Off in headless
    /// tests, which join by address.
    pub enable_mdns: bool,
    /// Monitor enumeration and change notification, driving the room's
    /// display reports (spec 3.4). `None` still converges on the shared
    /// layout but this device never reports monitors.
    pub displays: Option<Arc<dyn Displays>>,
    /// The rights for reading files that another program has named.
    pub rights: Arc<dyn UserRights>,
    /// Lets Windows start Yoink. `None` for a copy that has nothing to do with that.
    pub autostart: Option<Arc<dyn Autostart>>,
    /// Windows has started it, so nobody may be here.
    pub by_windows: bool,
    /// Where new versions come from. `None`: it never looks for any.
    pub updates: Option<Updates>,
    /// The platform input stack (phase-3 §1.15): capture, injection,
    /// cursor presentation, session events
    /// and foreground state. `None` means no hooks are installed and no
    /// input is shared.
    pub input: Option<InputDevices>,
}

impl EngineConfig {
    /// The real configuration: system clock, every interface on
    /// [`DEFAULT_PORT`], mDNS on.
    pub fn production(paths: AppPaths, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            paths,
            secrets,
            clock: Arc::new(SystemClock::new()),
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_PORT),
            enable_mdns: true,
            // yoink-core cannot name the platform's real implementation;
            // the binary wires it in.
            displays: None,
            rights: Arc::new(OwnRights),
            autostart: None,
            by_windows: false,
            updates: None,
            input: None,
        }
    }
}

impl fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineConfig")
            .field("paths", &self.paths)
            .field("bind_addr", &self.bind_addr)
            .field("enable_mdns", &self.enable_mdns)
            .finish_non_exhaustive()
    }
}

/// Which room a [`Command::JoinRoom`] means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomTarget {
    /// A room seen on the local network.
    Discovered {
        /// The advertised room id.
        room_id: RoomId,
        /// The host's advertised fingerprint prefix; the connection is
        /// refused if the host's certificate does not match it.
        host_fp_prefix: String,
    },
    /// A host typed in by address.
    Address(SocketAddr),
    /// A room joined before, rejoined without a pairing code.
    Saved(RoomId),
}

/// Who this device's input belongs to right now (spec 3.3 plus
/// `Entering`, a deliberate phase-3 extension — §1.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    /// Input goes to local windows; nothing is shared.
    Local,
    /// A crossing fired and an `Enter` is waiting for the target's
    /// answer. Capture is still `Observe`, so the user keeps full local
    /// control for the whole wait.
    Entering(DeviceId),
    /// This device controls `0`'s input (capture `Swallow`, cursor
    /// hidden).
    Controlling(DeviceId),
    /// `0` controls this device's input.
    ControlledBy(DeviceId),
    /// Both at once (ADR 0013): this device controls `controlling`'s
    /// input while `controlled_by` controls this device's.
    Mutual {
        /// The device this device is controlling.
        controlling: DeviceId,
        /// The device controlling this device.
        controlled_by: DeviceId,
    },
}

/// Who holds the floor of the session this device's `Remote` leg is in
/// (phase-3b §P3b-C, ADR 0011) — the controller-side chip state.
/// `Remote` starts `Holder`; a `Floor` ruling moves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloorState {
    /// No guest ruling applies: no `Remote` leg, or ours is the active
    /// one — our input is injected.
    Holder,
    /// Our leg is a guest: the target's own local user holds the
    /// floor; our motion draws a labelled cursor sprite there.
    GuestLocal,
    /// Our leg is a guest: the named controller's session holds the
    /// floor.
    GuestPeer(DeviceId),
}

/// Commands the UI sends into the engine (spec 3.3).
#[derive(Debug, Clone)]
pub enum Command {
    /// Host a new room with this name.
    CreateRoom {
        /// The room name; sanitised by the engine.
        name: String,
    },
    /// Join a room. `code` is the host's pairing code, needed unless the
    /// host already trusts this device.
    JoinRoom {
        /// The room to join.
        target: RoomTarget,
        /// The pairing code read off the host's screen.
        code: Option<PairingCode>,
    },
    /// The host's answer to a join request.
    AnswerJoinRequest {
        /// The device that asked.
        device: DeviceId,
        /// Let it in.
        allow: bool,
        /// Let it rejoin later without asking.
        remember: bool,
    },
    /// Leave the current room. A member just drops off; a host hands the
    /// room over to the next-ranked migration member — or closes it when
    /// nobody can take over.
    LeaveRoom,
    /// The same because Yoink ends. It goes back into the room at its next
    /// start (ADR 0025).
    LeaveUntilNextStart,
    /// Host only: close the room for everyone (ADR 0009 §1.11 — the
    /// pre-migration `LeaveRoom` behaviour). Every member is told the
    /// room ended and returns to `Idle` without falling over, and the
    /// reclaim marker is dropped — unlike `LeaveRoom`, no restart
    /// reclaims it. Ignored outside `RoomState::Hosting`.
    CloseRoom,
    /// Remove a member from the hosted room.
    RemoveMember {
        /// The member to remove.
        device: DeviceId,
    },
    /// Dismiss the notice at this index in [`Snapshot::notices`]. An index
    /// out of range is ignored.
    DismissNotice {
        /// Position in [`Snapshot::notices`].
        index: usize,
    },
    /// Rename this device. Empty or whitespace-only input goes back to the
    /// computer name.
    UpdateDeviceName {
        /// The new name; sanitised by the engine.
        name: String,
    },
    /// Change what one peer may do.
    UpdateDevicePermissions {
        /// The peer.
        device: DeviceId,
        /// Its new permissions.
        perms: DevicePermissions,
    },
    /// Forget a paired device; it must pair again to join.
    RemoveTrustedDevice {
        /// The device to forget.
        device: DeviceId,
    },
    /// Whether closing the window hides Yoink to the tray.
    SetCloseToTray(bool),
    /// Pause or resume all outbound sharing (input routing, clipboard,
    /// streams). While paused, nothing leaves this device.
    SetSharingPaused(bool),
    /// The global master switch (I9): while off, this device refuses
    /// every `Enter` — even from peers whose per-device permissions
    /// allow control. Persisted.
    SetAllowControl(bool),
    /// Whether Windows starts Yoink when its user signs in. Windows keeps that itself.
    SetStartWithWindows(bool),
    /// Whether others may use this PC right after that. Persisted.
    SetOpenAfterStart(bool),
    /// Asks for a newer version of Yoink. Nothing else ever does.
    LookForUpdate,
    /// Loads the one in [`UpdateState::Found`].
    LoadUpdate,
    /// The panic hotkey (I2): the input thread restores local control
    /// the moment the combo is pressed, even if the engine is
    /// deadlocked. Persisted.
    SetPanicHotkey(Hotkey),
    /// The lock-cursor hotkey: toggles `Snapshot::cursor_locked`.
    /// Persisted.
    SetLockCursorHotkey(Hotkey),
    /// The hotkey that shows the window in front on the other PC, or sends it
    /// back. Persisted.
    SetSendWindowHotkey(Hotkey),
    /// Where the topology mini-map sits while this device is controlled
    /// (phase-3b §P3b-B). Persisted; applies live while the map is up.
    SetMinimapPlacement(MapPlacement),
    /// Turns clipboard sharing on or off entirely (phase-4). On by
    /// default; toggled from the Settings Clipboard card. Persisted.
    SetClipboardSharing(bool),
    /// Stops the copy of files with this [`TransferInfo::id`]. Ignored once
    /// it has ended.
    CancelTransfer(u64),
    /// The user has read how the copy with this [`TransferInfo::id`] went.
    /// One that did not go well stays in [`Snapshot::transfers`] until then.
    DismissTransfer(u64),
    /// Shows a window of this PC on another one of the room. While that does, it
    /// is off the screen here if [`Settings::windows_leave`] says so.
    ShowWindow {
        /// Which.
        window: WindowId,
        /// Where.
        on: DeviceId,
    },
    /// Ends the showing of the window with this [`SharedWindow::id`], on
    /// whichever of the two PCs. The window itself stays open.
    EndWindow(u64),
    /// Whether windows that another PC shows leave the screen of this one, also
    /// those that are over there already. Persisted.
    SetWindowsLeave(bool),
    /// Pins or releases the cursor on this device; edge crossings are
    /// suppressed while locked (§1.10). A runtime toggle, not
    /// persisted.
    SetCursorLocked(bool),
    /// Mouse and keyboard are this PC's own user's again, as with
    /// [`Settings::panic_hotkey`].
    TakeBackControl,
    /// Shows the window behind Yoink's own on the PC that is likely meant, as with
    /// [`Settings::send_window_hotkey`].
    SendActiveWindow,
    /// Sends files and folders into the Downloads folder of another PC.
    SendFiles {
        /// The other PC.
        to: DeviceId,
        /// What is sent. It stays here too.
        paths: Vec<PathBuf>,
    },
    /// The user agreed to replace a damaged identity with a new one.
    /// Ignored unless [`Snapshot::identity_corrupted`] is set.
    ConfirmResetIdentity,
    /// Replace the whole room layout (spec 3.5). Only the host writes
    /// the layout, so the command is ignored on a member or outside a
    /// room. `base_revision` must equal the revision in the current
    /// [`Snapshot::layout`]; otherwise the change is refused with
    /// [`Notice::LayoutUpdateRejected`] so two edits cannot silently
    /// clobber each other.
    ReplaceLayout {
        /// The layout revision the edit was made against.
        base_revision: u64,
        /// The new layout. Its `revision` is ignored: the stored
        /// revision becomes `base_revision + 1`.
        layout: yoink_layout::Layout,
    },
    /// Test builds only: abruptly closes every control connection, as if
    /// the network dropped, so tests can exercise reconnecting
    /// deterministically.
    #[cfg(any(test, feature = "test-hooks"))]
    SimulateLinkLoss,
    /// Test builds only: this room is announced on the network, by a host on
    /// this PC.
    #[cfg(any(test, feature = "test-hooks"))]
    SimulateAdvert(yoink_net::discovery::AdvertisedRoom),
    /// Test builds only: makes this device lie about its own certificate
    /// in the next `JoinRequest`, `Approved` or `RosterSync` it sends to
    /// `to` (every one if `persistent`), as a malicious peer would.
    #[cfg(any(test, feature = "test-hooks"))]
    TamperControl {
        /// The receiver whose messages are tampered with.
        to: DeviceId,
        /// The certificate claimed instead of ours.
        fake_fp: yoink_proto::CertFingerprint,
        /// Tamper with every such message, not just the next.
        persistent: bool,
    },
    /// Test builds only: fills the queue of control messages waiting to be
    /// written to `to` and keeps it full, as a peer that stopped reading
    /// would, so the next message sent to it overflows.
    #[cfg(any(test, feature = "test-hooks"))]
    JamControlQueue {
        /// The peer whose queue is jammed.
        to: DeviceId,
    },
    /// Test builds only: control messages to `to` are written nowhere,
    /// as a peer whose app froze mid-room: the link stays up and the
    /// roster keeps it online, but it answers nothing.
    #[cfg(any(test, feature = "test-hooks"))]
    SilenceControlTo {
        /// The peer that never hears us again.
        to: DeviceId,
    },
    /// Test builds only: the engine does nothing at all for this long.
    #[cfg(any(test, feature = "test-hooks"))]
    Hang(Duration),
    /// Test builds only: what this device advertises in the `Hello` of
    /// every later connection, so a test can stand in for an older build.
    #[cfg(any(test, feature = "test-hooks"))]
    SetCapabilities(yoink_proto::Capabilities),
    /// Test builds only: while `blocked`, every link to `peer` is
    /// refused and the current one dropped, as a one-way network
    /// partition for host-migration tests. Unblocking lets the
    /// redialers and rank probes reconnect; each side blocks
    /// independently, so one blocked direction already kills the link.
    #[cfg(any(test, feature = "test-hooks"))]
    SimulateBlock {
        /// The peer to block or unblock.
        peer: DeviceId,
        /// Whether traffic to it is refused.
        blocked: bool,
    },
    /// Test builds only: feeds an edge crossing into the control
    /// machine — what the §1.10 trigger produces once the edge
    /// detector is wired to capture. `target` is the device entered
    /// (`self` walks a `Remote` session back home), `entry` the
    /// landing point in its space, `at` the local cursor position at
    /// fire time.
    #[cfg(any(test, feature = "test-hooks"))]
    SimulateCrossing {
        /// The device the cursor crossed into.
        target: DeviceId,
        /// The landing point in the target's space.
        entry: yoink_layout::PxPoint,
        /// The local cursor position when the crossing fired.
        at: yoink_layout::PxPoint,
    },
    /// Test builds only: drops this device's input-channel handles to
    /// `peer` (both directions) while the canonical link stays up —
    /// the channel's writers finish their streams, so both sides see
    /// `InputDown` as a channel dying mid-session would produce.
    #[cfg(any(test, feature = "test-hooks"))]
    DropInputChannels {
        /// The peer whose channels end.
        peer: DeviceId,
    },
}

/// Where this device is in the room lifecycle (spec 3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomState {
    /// Not in a room.
    Idle,
    /// This device created a room and is accepting members.
    Hosting,
    /// A join request is in flight.
    Joining,
    /// This device is an active member of a room.
    Joined,
    /// The room connection dropped and the engine is re-establishing it.
    Reconnecting,
}

/// Something the user should be told about, in plain words (spec 3.3).
/// Carries no secrets: never a key, code or file content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// This device's identity file is damaged. Nothing that needs the
    /// identity works until the user confirms a reset
    /// ([`Command::ConfirmResetIdentity`]); other devices must then pair
    /// with it again.
    IdentityCorrupted,
    /// The settings file was damaged; defaults are in use and the old file
    /// was set aside.
    SettingsRecoveredFromCorruption,
    /// Settings or the list of paired devices could not be read or saved.
    /// The app keeps running with the values in memory, which are lost on
    /// exit.
    StorageUnavailable,
    /// Windows has started Yoink, and others cannot use this PC until somebody here
    /// allows it.
    OthersKeptOut,
    /// Windows did not let it be changed whether it starts Yoink.
    StartNotChanged,
    /// The network port could not be opened (another program may be using
    /// it), so rooms cannot be created or joined until Yoink restarts.
    NetworkUnavailable,
    /// This device is already in a room; leave it first.
    AlreadyInRoom,
    /// Another session for the same device is already connected.
    DuplicateDeviceSession,
    /// The other device does not trust this one; pair first.
    AuthenticationRequired,
    /// The other device sent something unexpected and the connection was
    /// closed.
    ProtocolError,
    /// The address typed in is not a valid address.
    InvalidAddress(String),
    /// The other device runs a Yoink version this one cannot talk to.
    IncompatibleVersion {
        /// The major protocol version the other device speaks.
        peer_major: u16,
        /// The major protocol version this device speaks.
        local_major: u16,
    },
    /// Pairing failed: the code was wrong or had expired.
    PairingFailed,
    /// Too many wrong pairing codes; pairing is blocked for a while.
    PairingLockedOut {
        /// Seconds until pairing may be tried again.
        seconds: u32,
    },
    /// The host said no to the join request.
    JoinDenied,
    /// The host did not answer the join request in time.
    JoinTimedOut,
    /// The room already has the most devices it can hold.
    RoomFull,
    /// The host removed this device from the room.
    RemovedByHost,
    /// The host closed the room.
    RoomClosedByHost,
    /// The connection to the room dropped; trying to get it back.
    ConnectionLostReconnecting,
    /// The connection could not be restored in time; this device has left
    /// the room.
    DisconnectedTimeout,
    /// A firewall seems to block the connection to another device.
    FirewallBlocked {
        /// The other device's display name.
        peer_name: String,
    },
    /// A [`Command::ReplaceLayout`] was refused: the layout changed under
    /// the edit or the new layout breaks a rule. Re-apply on the current
    /// [`Snapshot::layout`].
    LayoutUpdateRejected,
    /// A [`Command::ReplaceLayout`] was applied here and sent to every
    /// online member: how many confirmed it within the wait window, and
    /// who did not. Members that went offline meanwhile are dropped
    /// from the count; a member with no online peers sees `total` 0.
    LayoutSynced {
        /// Online members that confirmed the new layout.
        confirmed: usize,
        /// Online members the layout was sent to.
        total: usize,
        /// Display names of the members that did not confirm.
        unconfirmed: Vec<String>,
    },
    /// This device's monitors could not be enumerated, so other devices
    /// cannot see or link to them until enumeration succeeds again.
    DisplaysUnavailable,
    /// The room's host went away and this device took over hosting it
    /// (host migration, ADR 0009).
    NowHosting,
    /// This device created the room and is hosting it again after a
    /// successor had taken over (host migration, ADR 0009).
    HostingAgain,
    /// The room's host went away and the room now stands at a different
    /// host (host migration, ADR 0009).
    HostChanged {
        /// The new host's display name.
        host_name: String,
    },
    /// The room's original host returned and took the room back (host
    /// migration, ADR 0009 §1.9).
    HostReclaimed {
        /// The original host's display name.
        host_name: String,
    },
    /// A control request was refused by the other device — its
    /// settings deny control (I9), or it is paused or out of the room's
    /// link path.
    ControlRefused {
        /// The device that refused.
        peer_name: String,
    },
    /// A control request was refused because the other device is
    /// already in a control session.
    ControlBusy {
        /// The device that is busy.
        peer_name: String,
    },
    /// Injection on the other device was blocked (secure desktop,
    /// elevated UI, UIPI), so the session ended (phase-3 §1.5/§1.7
    /// `Fault` path).
    InputBlocked {
        /// The device whose injection was blocked.
        peer_name: String,
    },
    /// This session is remote (RDP): input capture and injection are
    /// disabled and control sessions are refused (spec edge case,
    /// phase-3 §1.14).
    RemoteSessionUnsupported,
    /// Another participant took the floor on the device this one
    /// controls (ADR 0011): our input now moves a labelled cursor
    /// sprite there instead of steering, until the holder goes idle.
    FloorChanged {
        /// Who holds the floor now (the target's own user, or another
        /// controller's display name).
        holder_name: String,
    },
    /// A window of this PC is not shown on another one, or not any more.
    WindowNotShown {
        /// The other PC.
        peer_name: String,
        /// Why.
        why: WindowTrouble,
    },
    /// Files that the user has sent do not get to the other PC.
    FilesNotSent {
        /// The other PC.
        peer_name: String,
        /// Why.
        why: SendTrouble,
    },
    /// Files that somebody on another PC has sent are in the Downloads folder.
    FilesArrived {
        /// The other PC.
        peer_name: String,
        /// What the first of them is called now. Shown to the user, never logged (I6).
        name: String,
        /// How many there are.
        files: usize,
    },
    /// The floor came back to this controller after the holder paused
    /// (ADR 0011): its input injects on the target again.
    FloorRegained {
        /// The target this device controls again.
        target_name: String,
    },
    /// Copied text or a picture is more than
    /// [`yoink_proto::CLIPBOARD_FETCH_MAX`], so it was not shared (phase-4
    /// P4-T5). Copied files have no limit. Raised once while an identical
    /// notice is still up — a copy burst never stacks toasts.
    ClipboardTooLarge {
        /// The peer the copy would have gone to.
        peer_name: String,
        /// The most there may be, in bytes.
        cap: u64,
    },
    /// A copy a peer offered did not make it here (ADR 0015). The
    /// clipboard was cleared for it, so a paste gives nothing.
    ClipboardNotArrived {
        /// The peer the copy was coming from.
        peer_name: String,
    },
    /// Another monitor of this PC stands on the side that leads to a
    /// linked PC, so the cursor cannot get there: the layout has to use
    /// another side or that monitor.
    EdgeObstructed {
        /// The PC the edge leads to.
        peer_name: String,
        /// The side of this PC.
        side: yoink_layout::Side,
    },
}

impl Notice {
    /// The notice to show for a reason code received from a peer.
    pub fn from_wire_error(code: WireErrorCode) -> Self {
        match code {
            WireErrorCode::IncompatibleVersion {
                peer_major,
                supported_major,
            } => Self::IncompatibleVersion {
                peer_major,
                local_major: supported_major,
            },
            WireErrorCode::RoomFull => Self::RoomFull,
            WireErrorCode::JoinDenied => Self::JoinDenied,
            WireErrorCode::JoinTimedOut => Self::JoinTimedOut,
            WireErrorCode::AlreadyInRoom => Self::AlreadyInRoom,
            WireErrorCode::DuplicateDevice => Self::DuplicateDeviceSession,
            WireErrorCode::RemovedByHost => Self::RemovedByHost,
            WireErrorCode::RoomClosedByHost => Self::RoomClosedByHost,
            WireErrorCode::Unauthenticated => Self::AuthenticationRequired,
            WireErrorCode::PairingFailed | WireErrorCode::PairingExpired => Self::PairingFailed,
            WireErrorCode::PairingLockedOut { retry_after_secs } => Self::PairingLockedOut {
                seconds: retry_after_secs,
            },
            WireErrorCode::ProtocolViolation => Self::ProtocolError,
        }
    }

    /// How long the banner stays up before it dismisses itself, `None`
    /// when it needs the user (alpha finding): informational notices
    /// leave after [`NOTICE_INFO_MS`], warnings after
    /// [`NOTICE_WARNING_MS`], and only the blocking ones — the
    /// `Severity::Error` group in `yoink-ui-model`'s
    /// `notice_severity`, which this list mirrors — wait for the
    /// Dismiss button. The two classifiers stay exhaustive over the
    /// same variants, so a new notice lands in both at once.
    pub fn auto_dismiss_ms(&self) -> Option<u64> {
        match self {
            Self::IdentityCorrupted
            | Self::NetworkUnavailable
            | Self::ProtocolError
            | Self::IncompatibleVersion { .. }
            | Self::DisconnectedTimeout
            | Self::FirewallBlocked { .. } => None,
            Self::SettingsRecoveredFromCorruption
            | Self::StorageUnavailable
            | Self::OthersKeptOut
            | Self::StartNotChanged
            | Self::DuplicateDeviceSession
            | Self::InvalidAddress(_)
            | Self::PairingFailed
            | Self::PairingLockedOut { .. }
            | Self::RemovedByHost
            | Self::ConnectionLostReconnecting
            | Self::LayoutUpdateRejected
            | Self::DisplaysUnavailable
            | Self::InputBlocked { .. }
            | Self::RemoteSessionUnsupported
            | Self::ClipboardTooLarge { .. }
            | Self::ClipboardNotArrived { .. }
            | Self::WindowNotShown { .. }
            | Self::FilesNotSent { .. }
            | Self::FilesArrived { .. }
            | Self::EdgeObstructed { .. } => Some(NOTICE_WARNING_MS),
            Self::AlreadyInRoom
            | Self::AuthenticationRequired
            | Self::JoinDenied
            | Self::JoinTimedOut
            | Self::RoomFull
            | Self::RoomClosedByHost
            | Self::NowHosting
            | Self::HostingAgain
            | Self::HostChanged { .. }
            | Self::HostReclaimed { .. }
            | Self::ControlRefused { .. }
            | Self::ControlBusy { .. }
            | Self::FloorChanged { .. }
            | Self::FloorRegained { .. }
            | Self::LayoutSynced { .. } => Some(NOTICE_INFO_MS),
        }
    }
}

/// An informational notice's time on screen (alpha finding).
pub const NOTICE_INFO_MS: u64 = 3_000;
/// A warning notice's time on screen (alpha finding).
pub const NOTICE_WARNING_MS: u64 = 6_000;

/// Events the engine raises for the UI (spec 3.3). Every event is also
/// reflected in the [`Snapshot`], so a UI that misses one loses nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The snapshot changed; re-read it with [`CoreHandle::snapshot`].
    SnapshotChanged,
    /// A notice was added to [`Snapshot::notices`].
    Notice(Notice),
    /// A device asks to join the hosted room; answer with
    /// [`Command::AnswerJoinRequest`].
    JoinRequested {
        /// The device asking.
        device_id: DeviceId,
        /// Its sanitised display name.
        name: String,
        /// Its certificate fingerprint prefix, for the user to compare.
        fp_prefix: String,
    },
}

/// The read model the UI renders (spec 3.3). The engine replaces the whole
/// snapshot atomically on every state change, so readers never observe a
/// torn state. `Debug` never shows the pairing code (I6).
#[derive(Clone)]
pub struct Snapshot {
    /// This device's identity.
    pub this_device: DeviceInfo,
    /// The identity file is damaged and the user has not yet confirmed a
    /// reset. Room commands are refused while set.
    pub identity_corrupted: bool,
    /// Current room lifecycle state.
    pub room: RoomState,
    /// The layout can be changed here: this device hosts the room, or its host lets
    /// members do that.
    pub can_arrange: bool,
    /// The name of the room this device hosts or is in.
    pub active_room_name: Option<String>,
    /// The name of the room it goes back into by itself, as soon as that is
    /// there (ADR 0025). It is in none meanwhile.
    pub looking_for: Option<String>,
    /// The code that new PCs type in: the own one while hosting, and in a room what its
    /// host has told. An older host tells none.
    pub host_pairing_code: Option<PairingCode>,
    /// Where new PCs find the host. `Some` only in a room of another PC.
    pub host_address: Option<SocketAddr>,
    /// The UDP port this device listens on, shown for "join by address".
    /// `None` while the network is unavailable.
    pub listen_port: Option<u16>,
    /// Rooms seen on the local network.
    pub discovered: Vec<DiscoveredRoom>,
    /// Rooms joined before.
    pub saved_rooms: Vec<SavedRoom>,
    /// Paired devices.
    pub trusted_peers: Vec<TrustedPeer>,
    /// The devices in the current room.
    pub roster: Vec<MemberInfo>,
    /// How long it takes to those that are connected, and back.
    pub round_trips: BTreeMap<DeviceId, Duration>,
    /// The device that created the room and takes it back automatically
    /// when it returns (host migration, ADR 0009). `None` outside a
    /// room and under a host that does not speak migration — such a
    /// room has no succession record.
    pub original_host: Option<DeviceId>,
    /// Who hosts the room if the current host leaves now: the first
    /// candidate of the succession record still online in the roster
    /// (ADR 0009 §1.2). `None` outside a room, without a succession
    /// record, or when no candidate is online.
    pub next_host: Option<DeviceId>,
    /// Join requests waiting for an answer (host only).
    pub pending_joins: Vec<PendingJoin>,
    /// Notices not yet dismissed, oldest first, at most
    /// [`MAX_NOTICES`].
    pub notices: Vec<Notice>,
    /// The room's shared monitor layout (edge links and diagram
    /// positions), identical on every device once it converges. Empty
    /// outside a room.
    pub layout: yoink_layout::Layout,
    /// The links currently unusable because an end names a device or
    /// monitor that has not reported displays. They heal when it returns.
    pub broken_links: Vec<yoink_layout::LinkId>,
    /// Who this device's input belongs to (spec 3.3, phase-3 §1.15).
    pub control: ControlState,
    /// The floor ruling for our `Remote` leg (phase-3b §P3b-C, ADR
    /// 0011): `Holder` unless the target told us we are a guest.
    pub floor: FloorState,
    /// The cursor is pinned to this device: edge crossings are
    /// suppressed until the lock-cursor hotkey or
    /// [`Command::SetCursorLocked`] releases it. A runtime toggle.
    pub cursor_locked: bool,
    /// Somebody from another PC has the mouse and the keyboard of this one right now.
    /// Yoink itself is not for them, so nothing that comes meanwhile is his doing.
    pub visitor_has_mouse: bool,
    /// This session is remote (RDP): input capture and injection are
    /// unavailable (phase-3 §1.14).
    pub remote_session: bool,
    /// Recent clipboard shares, newest first, at most [`MAX_ACTIVITY`]
    /// (phase-4; format kinds and sizes, never content).
    pub activity: Vec<ShareRecord>,
    /// Copies of files under way or just over, oldest first.
    pub transfers: Vec<TransferInfo>,
    /// Windows of this PC on others, and of others here, oldest first.
    pub windows: Vec<SharedWindow>,
    /// What is known about a newer version of Yoink.
    pub update: UpdateState,
    /// Current settings.
    pub settings: Settings,
}

/// Stands in for a secret in `Debug` output.
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("this_device", &self.this_device)
            .field("identity_corrupted", &self.identity_corrupted)
            .field("room", &self.room)
            .field("active_room_name", &self.active_room_name)
            .field("looking_for", &self.looking_for)
            .field(
                "host_pairing_code",
                &self.host_pairing_code.as_ref().map(|_| Redacted),
            )
            .field("host_address", &self.host_address)
            .field("listen_port", &self.listen_port)
            .field("discovered", &self.discovered)
            .field("saved_rooms", &self.saved_rooms)
            .field("trusted_peers", &self.trusted_peers)
            .field("roster", &self.roster)
            .field("original_host", &self.original_host)
            .field("next_host", &self.next_host)
            .field("pending_joins", &self.pending_joins)
            .field("notices", &self.notices)
            .field("layout", &self.layout)
            .field("broken_links", &self.broken_links)
            .field("control", &self.control)
            .field("cursor_locked", &self.cursor_locked)
            .field("visitor_has_mouse", &self.visitor_has_mouse)
            .field("remote_session", &self.remote_session)
            .field("activity", &self.activity)
            .field("transfers", &self.transfers)
            .field("windows", &self.windows)
            .field("update", &self.update)
            .field("settings", &self.settings)
            .finish()
    }
}

/// Why [`EventReceiver::try_recv`] returned no event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TryRecvEventError {
    /// No event is queued right now.
    #[error("no event is queued")]
    Empty,
    /// The engine has stopped and every queued event has been read.
    #[error("the engine has stopped")]
    Closed,
}

/// Why [`EventReceiver::recv_blocking`] or [`EventReceiver::recv`]
/// returned no event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecvEventError {
    /// The engine has stopped and every queued event has been read.
    #[error("the engine has stopped")]
    Closed,
}

/// Receives [`Event`]s raised by the engine (spec 3.3).
///
/// Cloning shares one queue, so events are split between clones rather
/// than broadcast: use a single consumer. There is no `recv_timeout`
/// (`async-channel` has none); await [`EventReceiver::recv`] under the
/// caller's own timer instead.
#[derive(Clone)]
pub struct EventReceiver {
    /// The engine's event queue.
    inner: async_channel::Receiver<Event>,
}

impl EventReceiver {
    /// Wraps the receiving end of the engine's event queue.
    pub(crate) fn new(inner: async_channel::Receiver<Event>) -> Self {
        Self { inner }
    }

    /// Returns an event if one is already queued. Never blocks.
    pub fn try_recv(&self) -> Result<Event, TryRecvEventError> {
        self.inner.try_recv().map_err(|e| match e {
            async_channel::TryRecvError::Empty => TryRecvEventError::Empty,
            async_channel::TryRecvError::Closed => TryRecvEventError::Closed,
        })
    }

    /// Blocks the calling thread until an event arrives or the engine is
    /// gone. Never call this from an async task.
    pub fn recv_blocking(&self) -> Result<Event, RecvEventError> {
        self.inner
            .recv_blocking()
            .map_err(|_| RecvEventError::Closed)
    }

    /// Waits for an event or for the engine to stop. Works on any async
    /// executor (GPUI's or Tokio's).
    pub async fn recv(&self) -> Result<Event, RecvEventError> {
        self.inner.recv().await.map_err(|_| RecvEventError::Closed)
    }
}

/// The latest published snapshot, swapped as a whole on every change.
pub(crate) type SharedSnapshot = Arc<RwLock<Arc<Snapshot>>>;

/// The UI-facing handle into the engine (spec 3.3). Cheap to clone; the
/// engine thread exits when every clone is dropped.
///
/// Dropping the last clone closes every connection without a goodbye, so
/// members of a hosted room only see the connection drop (they reconnect
/// for 30 s, then give up). To quit cleanly, send [`Command::LeaveRoom`]
/// and wait for a snapshot in [`RoomState::Idle`] first; members then see
/// "room closed by host" at once.
#[derive(Clone)]
pub struct CoreHandle {
    /// Command channel into the engine thread.
    commands: async_channel::Sender<Command>,
    /// The latest published snapshot.
    snapshot: SharedSnapshot,
    /// The shared event queue.
    events: EventReceiver,
    /// Closed once the engine thread has ended.
    stopped: async_channel::Receiver<()>,
}

impl CoreHandle {
    /// Starts the engine with [`EngineConfig::production`].
    pub fn spawn(paths: AppPaths, secrets: Arc<dyn SecretStore>) -> Self {
        Self::spawn_with(EngineConfig::production(paths, secrets))
    }

    /// Starts the engine on a dedicated thread (`yoink-core`) and returns
    /// its handle once the engine has loaded its files and published its
    /// first snapshot, so [`CoreHandle::snapshot`] never shows a half-loaded
    /// state. Problems found while loading are in [`Snapshot::notices`] and
    /// queued as [`Event::Notice`].
    ///
    /// If the OS refuses the thread or its runtime, the handle still works
    /// but shows a placeholder snapshot, drops commands and its
    /// [`CoreHandle::events`] report closed.
    pub fn spawn_with(config: EngineConfig) -> Self {
        let (commands_tx, commands_rx) = async_channel::unbounded();
        let (events_tx, events_rx) = async_channel::bounded(EVENT_QUEUE_CAPACITY);
        let snapshot: SharedSnapshot = Arc::new(RwLock::new(Arc::new(Snapshot::placeholder())));
        let (running, stopped) = async_channel::bounded(1);
        crate::engine::start(
            config,
            commands_rx,
            events_tx,
            Arc::clone(&snapshot),
            running,
        );
        Self {
            commands: commands_tx,
            snapshot,
            events: EventReceiver::new(events_rx),
            stopped,
        }
    }

    /// Stops the engine, whoever else holds a handle, and waits until it
    /// has cleaned up after itself (I10): input released, connections
    /// closed, received files off the clipboard and the disk. For the end
    /// of the process, which would cut that short. Returns whether it was
    /// done within `limit`.
    pub fn stop(&self, limit: Duration) -> bool {
        self.commands.close();
        let give_up = Instant::now() + limit;
        while !self.stopped.is_closed() {
            if Instant::now() >= give_up {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Queues a command for the engine. Never blocks and never panics; a
    /// stopped engine silently drops it.
    pub fn send(&self, command: Command) {
        // The command channel is unbounded, so this fails only once the
        // engine has stopped.
        let _ = self.commands.try_send(command);
    }

    /// The current snapshot; replaced atomically on every state change.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        match self.snapshot.read() {
            Ok(guard) => Arc::clone(&guard),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// A receiver for engine events (see [`EventReceiver`]).
    pub fn events(&self) -> EventReceiver {
        self.events.clone()
    }
}

impl Snapshot {
    /// What the handle shows before the engine publishes, and forever if
    /// the engine could not start: no identity, default settings.
    pub(crate) fn placeholder() -> Self {
        let name = yoink_net::identity::default_device_name();
        Self {
            this_device: DeviceInfo {
                id: DeviceId([0; 32]),
                fp_prefix: String::new(),
                name: name.clone(),
                address: None,
            },
            identity_corrupted: false,
            room: RoomState::Idle,
            can_arrange: false,
            active_room_name: None,
            looking_for: None,
            host_pairing_code: None,
            host_address: None,
            listen_port: None,
            discovered: Vec::new(),
            saved_rooms: Vec::new(),
            trusted_peers: Vec::new(),
            roster: Vec::new(),
            round_trips: BTreeMap::new(),
            original_host: None,
            next_host: None,
            pending_joins: Vec::new(),
            notices: Vec::new(),
            layout: yoink_layout::Layout::default(),
            broken_links: Vec::new(),
            control: ControlState::Local,
            floor: FloorState::Holder,
            cursor_locked: false,
            visitor_has_mouse: false,
            remote_session: false,
            activity: Vec::new(),
            transfers: Vec::new(),
            windows: Vec::new(),
            update: UpdateState::Unknown,
            settings: Settings {
                device_name: name,
                sharing_paused: false,
                // Matches `PersistedSettings::default` (spec 3.1).
                close_to_tray: true,
                allow_control: true,
                start_with_windows: StartState::Off,
                open_after_start: false,
                panic_hotkey: Hotkey::DEFAULT_PANIC,
                lock_cursor_hotkey: Hotkey::DEFAULT_LOCK_CURSOR,
                send_window_hotkey: Hotkey::DEFAULT_SEND_WINDOW,
                windows_leave: true,
                minimap_placement: MapPlacement::TopCentre,
                per_device: BTreeMap::new(),
                clipboard_sharing: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::time::Duration;

    /// Upper bound for a receive that must succeed; a hang guard only.
    const HANG_GUARD: Duration = Duration::from_secs(5);

    #[test]
    fn event_receiver_supports_sync_and_async_receive() {
        let (tx, rx) = async_channel::bounded(EVENT_QUEUE_CAPACITY);
        let events = EventReceiver::new(rx);
        assert_eq!(events.try_recv(), Err(TryRecvEventError::Empty));

        tx.try_send(Event::SnapshotChanged).unwrap();
        tx.try_send(Event::Notice(Notice::AlreadyInRoom)).unwrap();
        tx.try_send(Event::Notice(Notice::RoomFull)).unwrap();
        assert_eq!(events.try_recv(), Ok(Event::SnapshotChanged));
        assert_eq!(
            events.recv_blocking(),
            Ok(Event::Notice(Notice::AlreadyInRoom))
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let received = runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, events.recv())
                .await
                .unwrap()
        });
        assert_eq!(received, Ok(Event::Notice(Notice::RoomFull)));

        // Clones share one queue: an event goes to exactly one of them.
        let clone = events.clone();
        tx.try_send(Event::SnapshotChanged).unwrap();
        assert_eq!(clone.try_recv(), Ok(Event::SnapshotChanged));
        assert_eq!(events.try_recv(), Err(TryRecvEventError::Empty));

        // Queued events survive the sender; then every form reports closed.
        tx.try_send(Event::SnapshotChanged).unwrap();
        drop(tx);
        assert_eq!(events.try_recv(), Ok(Event::SnapshotChanged));
        assert_eq!(events.try_recv(), Err(TryRecvEventError::Closed));
        assert_eq!(events.recv_blocking(), Err(RecvEventError::Closed));
        let received = runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, events.recv())
                .await
                .unwrap()
        });
        assert_eq!(received, Err(RecvEventError::Closed));
    }

    #[test]
    fn notice_from_wire_error_matches_table() {
        use yoink_proto::WireErrorCode as W;
        let table = [
            (
                W::IncompatibleVersion {
                    peer_major: 2,
                    supported_major: 1,
                },
                Notice::IncompatibleVersion {
                    peer_major: 2,
                    local_major: 1,
                },
            ),
            (W::RoomFull, Notice::RoomFull),
            (W::JoinDenied, Notice::JoinDenied),
            (W::JoinTimedOut, Notice::JoinTimedOut),
            (W::AlreadyInRoom, Notice::AlreadyInRoom),
            (W::DuplicateDevice, Notice::DuplicateDeviceSession),
            (W::RemovedByHost, Notice::RemovedByHost),
            (W::RoomClosedByHost, Notice::RoomClosedByHost),
            (W::Unauthenticated, Notice::AuthenticationRequired),
            (W::PairingFailed, Notice::PairingFailed),
            (W::PairingExpired, Notice::PairingFailed),
            (
                W::PairingLockedOut {
                    retry_after_secs: 90,
                },
                Notice::PairingLockedOut { seconds: 90 },
            ),
            (W::ProtocolViolation, Notice::ProtocolError),
        ];
        assert_eq!(table.len(), 13);
        for (code, notice) in table {
            assert_eq!(Notice::from_wire_error(code), notice, "{code:?}");
        }
    }
}
