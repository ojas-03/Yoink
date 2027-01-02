//! The engine thread (spec 3.3). [`Engine`] owns every piece of state,
//! applies [`Command`]s one at a time and publishes a fresh [`Snapshot`]
//! after each change, followed by [`Event::SnapshotChanged`] and any
//! [`Event::Notice`]s the change raised.
//!
//! The thread runs a multi-thread Tokio runtime but drives the engine
//! itself with `block_on`, so engine state never leaves the `yoink-core`
//! thread and needs no locks. The worker threads run the network tasks
//! the engine spawns (accept loop, control sessions, pairing, redialers),
//! so the engine's synchronous file writes never stall network I/O. Those
//! tasks report back only through one channel of [`net::NetEvent`]s; the
//! run loop selects over commands, network events and a one-second tick.

mod autostart;
mod away;
mod back;
mod clipboard;
mod drag;
mod edges;
mod files;
mod hands;
mod input;
mod loan;
mod mesh;
mod net;
mod rooms;
mod sent;
mod update;
mod windows;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc};
use std::thread;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use yoink_net::connector::{LinkRegistry, RedialerHandle};
use yoink_net::discovery::{DiscoveryTable, MdnsAdvertiser, MdnsBrowser};
use yoink_net::endpoint::{PinSet, TransportEndpoint};
use yoink_net::identity::{DeviceIdentity, IdentityError, IdentityStore, default_device_name};
use yoink_net::pairing::{HostPairingGate, PairingCode};
use yoink_net::trust::TrustStore;
use yoink_platform::{AppPaths, CaptureConfig, Clock, InputDevices};
use yoink_proto::{
    Capabilities, CertFingerprint, ControlMessage, DeviceId, InputMessage, MAX_NAME_CHARS, RoomId,
    sanitize_name,
};

use crate::contract::{
    Command, ControlState, DeviceInfo, EngineConfig, Event, FloorState, MAX_NOTICES, Notice,
    RoomState, Settings, SharedSnapshot, Snapshot,
};
use crate::layout::LayoutMachine;
use crate::layout_wire::layout_device;
use crate::persistence::{
    MAX_PER_DEVICE_ENTRIES, PersistedSettings, SavedPlace, load_saved_rooms, load_settings,
    save_settings,
};
use crate::room::RoomMachine;

/// Tokio worker threads beside the engine thread. The engine loop itself
/// runs on the `yoink-core` thread; two workers carry the network tasks
/// of a five-device room with room to spare, and stay idle until then.
const ENGINE_WORKER_THREADS: usize = 2;

/// The device id shown while this device has no usable identity.
const NO_DEVICE_ID: DeviceId = DeviceId([0; 32]);

/// What this build advertises in its `Hello`: layout sync, from members
/// too, host migration, whose sharing is paused, and the code at every PC.
const LOCAL_CAPABILITIES: Capabilities = Capabilities(
    Capabilities::LAYOUT.0
        | Capabilities::MIGRATION.0
        | Capabilities::ARRANGE.0
        | Capabilities::STATUS.0
        | Capabilities::CODE.0,
);

/// How often the room timers, the host's code rotation and discovery
/// expiry are checked. The timers read the injected clock, so this only
/// bounds how late a timeout is noticed.
const TICK_INTERVAL: Duration = Duration::from_secs(1);

/// Starts the engine thread and returns once it has published its first
/// snapshot, or once it has failed to start. A failed start drops
/// `commands` and `events`, so the handle sees a stopped engine.
/// `running` is dropped when the thread ends.
pub(crate) fn start(
    config: EngineConfig,
    commands: async_channel::Receiver<Command>,
    events: async_channel::Sender<Event>,
    snapshot: SharedSnapshot,
    running: async_channel::Sender<()>,
) {
    let (ready_tx, ready_rx) = std_mpsc::sync_channel::<()>(1);
    let spawned = thread::Builder::new()
        .name("yoink-core".into())
        .spawn(move || {
            run_thread(config, commands, events, snapshot, ready_tx);
            drop(running);
        });
    match spawned {
        // An error means the thread ended without signalling: it already
        // logged why, and the handle shows a stopped engine.
        Ok(_detached) => {
            let _ = ready_rx.recv();
        }
        Err(e) => tracing::error!(error = %e, "could not start the engine thread"),
    }
}

/// The body of the `yoink-core` thread.
fn run_thread(
    config: EngineConfig,
    commands: async_channel::Receiver<Command>,
    events: async_channel::Sender<Event>,
    snapshot: SharedSnapshot,
    ready: std_mpsc::SyncSender<()>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(ENGINE_WORKER_THREADS)
        .thread_name("yoink-core-worker")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::error!(error = %e, "could not start the engine runtime");
            return;
        }
    };
    // Loading binds the endpoint and spawns its accept task, which needs
    // the runtime; the first snapshot then already shows the port.
    let mut engine = {
        let _context = runtime.enter();
        Engine::load(config, events, snapshot)
    };
    engine.publish();
    let _ = ready.send(());
    runtime.block_on(engine.run(commands));
    tracing::info!("engine stopped");
}

/// The current control session with one peer.
struct Session {
    /// The connection's `stable_id`.
    stable_id: usize,
    /// Messages for the peer, written by the session's writer task.
    /// Dropping it disconnects the peer gracefully.
    writer: mpsc::Sender<ControlMessage>,
    /// The capabilities both sides negotiated in their `Hello`s, once
    /// the session's `ControlUp` reported them.
    capabilities: Capabilities,
    /// The room's code that this member was told last, or that there is none.
    told_code: Option<Option<PairingCode>>,
    /// The input channel the peer opened on this conn (`input_acceptor`'s,
    /// `InputUp` with `opened: false`): it carries the peer's `Enter`,
    /// `Ping`s and forwarded input, and our answers ride it back. Both
    /// this and `input_out` may exist at once — only while both sides
    /// tried to cross at the same moment — so each is keyed by channel
    /// id (T4b review).
    input_in: Option<net::InputSession>,
    /// The input channel we opened on this conn (`input_opener`'s): our
    /// `Enter`, input and motion datagrams ride it. Dropping it ends
    /// the channel's tasks.
    input_out: Option<net::InputSession>,
    /// Ordered messages for `input_out` queued while its channel is
    /// still opening — in practice just the `Enter` that follows
    /// `OpenInput`; flushed at `InputUp`.
    input_pending: std::collections::VecDeque<InputMessage>,
    /// The session tag the peer's channel carries, learned from its
    /// tagged messages (`None` until the first arrives).
    in_session: Option<u32>,
    /// The session tag our opened channel carries, set when the
    /// machine's `OpenInput` spawned `input_opener`.
    out_session: Option<u32>,
    /// The `SendMotion` sequence number stamped on `input_out`'s next
    /// datagram.
    motion_seq: u32,
    /// The motion counters of our newest opened channel (P3-T10). Kept
    /// apart from `input_out`, which a dying channel clears before the
    /// machine ends its leg; taken by that leg's `SessionEnded` log.
    out_meter: Option<Arc<net::MotionMeter>>,
}

/// A join waiting for pairing with the host to finish.
struct PendingPairing {
    /// Matches the task's events to this attempt.
    id: u64,
    /// The room asked for; `None` when joining by address.
    room_id: Option<RoomId>,
    /// The host's other candidate addresses, for the redialer.
    addrs: Vec<SocketAddr>,
    /// What to call the host in a firewall notice.
    label: String,
    /// The pairing task.
    task: JoinHandle<()>,
}

/// The member's outgoing link to the host: a redialer that keeps a
/// connection up while this device joins or is in the room.
struct HostLink {
    /// The host.
    host: DeviceId,
    /// The certificate the redialer pins for it; a retarget naming a
    /// different fingerprint must respawn, not refresh.
    cert_fp: CertFingerprint,
    /// Keeps the connection; dropping it stops redialing.
    redialer: RedialerHandle,
    /// Passes the redialer's connections on to the engine.
    forward: JoinHandle<()>,
    /// The host's candidate addresses; kept so the list stays open.
    _addrs: watch::Sender<Vec<SocketAddr>>,
}

/// Test builds: see `Command::TamperControl`.
#[cfg(any(test, feature = "test-hooks"))]
struct Tamper {
    /// The receiver whose messages are tampered with.
    to: DeviceId,
    /// The certificate claimed instead of ours.
    fake_fp: CertFingerprint,
    /// Every message, not just the next.
    persistent: bool,
}

/// Test builds: see `Command::JamControlQueue`.
#[cfg(any(test, feature = "test-hooks"))]
struct JammedQueue {
    /// The session's real writer queue; dropping it would close the link.
    _writer: mpsc::Sender<ControlMessage>,
    /// Holds the jammed queue's only slot.
    _slot: mpsc::OwnedPermit<ControlMessage>,
    /// The jammed queue's receiver; never read.
    _outbox: mpsc::Receiver<ControlMessage>,
}

/// How long the host's Sync button waits for member `LayoutAck`s before
/// reporting who did not confirm.
const SYNC_CONFIRM_MS: u64 = 3_000;

/// The watch behind the host's Sync button: the revision sent and which
/// online members confirmed adopting it.
struct PendingSync {
    /// The layout revision the acks belong to.
    revision: u64,
    /// Members that were online when the layout went out.
    expected: BTreeSet<DeviceId>,
    /// Of `expected`, who has acked so far.
    confirmed: BTreeSet<DeviceId>,
    /// When the watch reports the stragglers.
    deadline_ms: u64,
}

impl Drop for HostLink {
    fn drop(&mut self) {
        self.forward.abort();
    }
}

/// All engine state. Lives on the `yoink-core` thread only.
struct Engine {
    /// Where the engine's files live.
    paths: AppPaths,
    /// The only time source.
    clock: Arc<dyn Clock>,
    /// Where the QUIC endpoint binds.
    bind_addr: SocketAddr,
    /// Whether mDNS advertising and browsing are on.
    enable_mdns: bool,
    /// Loads and resets this device's identity.
    identity_store: IdentityStore,
    /// This device's identity; `None` while corrupted or unavailable.
    identity: Option<DeviceIdentity>,
    /// The identity file is damaged and the user has not confirmed a reset.
    identity_corrupted: bool,
    /// Paired devices; `None` if `trust.json` could not be read.
    trust: Option<TrustStore>,
    /// Devices paired this run whose trust entry could not be saved; kept
    /// pinned until exit.
    unsaved_pins: BTreeSet<CertFingerprint>,
    /// When each entry of `view.notices` was raised (clock ms), kept
    /// index-parallel so `expire_notices` can age them out (alpha
    /// finding: banners stayed up until manually dismissed).
    notice_raised_ms: Vec<u64>,
    /// Settings as stored in `config.toml`.
    settings: PersistedSettings,
    /// The computer name, used when the user has not chosen a name.
    computer_name: String,
    /// The room lifecycle; `None` without an identity.
    room: Option<RoomMachine>,
    /// The room's shared layout: layout, per-device monitors and report
    /// generations. Reset whenever this device leaves a room.
    layout: LayoutMachine,
    /// The host was asked for this layout and has not answered yet.
    layout_wish: Option<yoink_layout::Layout>,
    /// Where others reach this device while it hosts.
    address: Option<std::net::IpAddr>,
    /// Members the layout catch-up was already sent to (host side).
    /// Cleared when a member disconnects or the room ends, so a rejoin
    /// re-sends everything.
    catchup_sent: BTreeSet<DeviceId>,
    /// The monitors last enumerated locally; reported on joining and
    /// after each change.
    local_monitors: Option<Vec<yoink_layout::Monitor>>,
    /// The display-change watcher task; `None` without a `Displays`.
    displays_task: Option<JoinHandle<()>>,
    /// The platform input stack (phase-3 §1.15); `None` means this
    /// device never installs hooks and shares no input. Capture is
    /// started at [`Engine::load`] (a remote session skips it, §1.14)
    /// and the control machine's actions drive it.
    input: Option<InputDevices>,
    /// The control-session machine (phase-3 §1.6): pure and
    /// deterministic like the layout machine — the engine feeds it
    /// crossings, wire events, capture events and ticks, and executes
    /// its [`crate::control::ControlAction`]s. `None` without an
    /// identity.
    control: Option<crate::control::ControlMachine>,
    /// Clipboard sharing policy (phase-4 P4-T3): offer/serve/apply
    /// bookkeeping; the platform object itself is `input.clipboard`.
    clipboard_sync: clipboard::ClipboardSync,
    /// Copies of files, and those under way (phase 5).
    files: files::FileShare,
    /// Files that are sent without anybody going there.
    sent: sent::SentFiles,
    /// Files that cursors carry from PC to PC (phase 5b).
    drag: drag::DragShare,
    /// Windows that are shown on another PC (phase 6).
    windows: windows::WindowShare,
    /// Windows of this PC that are used from another one (phase 6).
    hands: hands::Hands,
    /// The windows of this PC that have left its screen.
    absences: away::Absences,
    /// Whether Windows starts Yoink, and has done so now.
    start: autostart::Start,
    update: update::Update,
    back: back::Back,
    /// The task writing `InputHeartbeat` beats while capture runs
    /// (I1, §1.2); `None` until capture starts or without input devices.
    heartbeat_task: Option<JoinHandle<()>>,
    /// The local cursor's last reported position, kept so local
    /// button-ups on a `Remote` return go where the cursor is.
    cursor_pos: yoink_layout::PxPoint,
    /// The room map on screen: while our cursor is on another PC or a
    /// visitor's is here.
    map: Option<yoink_platform::RoomMap>,
    /// The §1.10 edge trigger fed by raw capture deltas; its crossings
    /// drive the control machine.
    edge: crate::edge::EdgeTrigger,
    /// What was already said about edges that do not let a cursor out.
    edge_watch: edges::EdgeWatch,
    /// The target of the last crossing the edge trigger fired.
    last_crossing: Option<DeviceId>,
    /// A target that just refused (or was busy) and when it may be asked
    /// again.
    cross_cooldown: Option<(DeviceId, u64)>,
    /// The watch behind the host's Sync button: which online members the
    /// last accepted `ReplaceLayout` was sent to, and who confirmed.
    pending_sync: Option<PendingSync>,
    /// The sink `InputCapture::start` is given when capture starts
    /// (phase-3 §1.4); `forward_capture` already drains its receiver
    /// into [`NetEvent::LocalInput`]. `None` without input devices.
    capture_sink: Option<yoink_platform::CaptureSink>,
    /// The generation stamped on the next display report this device
    /// originates. Per-device and only increasing, so a stale report is
    /// ignored; it survives rooms so a rejoin after the host forgot the
    /// watermark is still accepted.
    report_generation: u64,
    /// An enumeration failure already raised
    /// [`Notice::DisplaysUnavailable`]; reset on the next success.
    displays_failed: bool,
    /// Whether this device reported its monitors for the current stint
    /// as host or member.
    layout_reported: bool,
    /// The device name the room machine was built with.
    room_device_name: String,
    /// Host: the pairing code and its attempt policy, shared with the
    /// pairing tasks.
    gate: Option<Arc<Mutex<HostPairingGate>>>,
    /// Host: pairing connections being served.
    pairings_in_flight: usize,
    /// Joiner: pairing with the host is under way.
    pending_pairing: Option<PendingPairing>,
    /// Joiner: a probe is reading the certificate at an address.
    pending_probe: Option<(u64, SocketAddr, tokio::task::JoinHandle<()>)>,
    /// The next join attempt id.
    next_attempt: u64,
    /// Member: the redialer to the host.
    host_link: Option<HostLink>,
    /// Member: the code that new PCs type in, and the host that told it.
    hosts_code: Option<(DeviceId, PairingCode)>,
    /// Member: links to other members, dialed or accepted for control
    /// sessions (phase-3 §1.13); roster-scoped.
    peer_links: HashMap<DeviceId, mesh::PeerLink>,
    /// Acting host: the higher-ranked devices the current probe targets
    /// (ADR 0009 §1.8), so a probe's dialed connection is adopted.
    probe_peers: BTreeSet<DeviceId>,
    /// Acting host: the next [`Clock::now_ms`] at which probes may go
    /// out — [`RANK_PROBE_INTERVAL_MS`](crate::room::RANK_PROBE_INTERVAL_MS)
    /// apart.
    next_probe_ms: u64,
    /// The QUIC endpoint; `None` without an identity or if binding failed.
    endpoint: Option<Arc<TransportEndpoint>>,
    /// The bound port.
    listen_port: Option<u16>,
    /// The accept loop.
    accept_task: Option<JoinHandle<()>>,
    /// Certificates accepted on `yoink/1`: trusted peers, the room roster
    /// and `unsaved_pins`. Shared with the endpoint.
    pins: PinSet,
    /// The room's certificates from the last `AllowSessionFingerprints`.
    session_fps: BTreeSet<CertFingerprint>,
    /// The saved-room join's target certificates, pinned for the length
    /// of the attempt only (ADR 0009 §1.10).
    join_pins: BTreeSet<CertFingerprint>,
    /// The canonical connection per peer.
    links: LinkRegistry,
    /// The control session on each peer's canonical connection.
    sessions: HashMap<DeviceId, Session>,
    /// The rights for reading files that another program has named.
    rights: Arc<dyn yoink_platform::UserRights>,
    /// Network tasks report here.
    net_tx: mpsc::Sender<NetEvent>,
    /// Taken by [`Engine::run`].
    net_rx: Option<mpsc::Receiver<NetEvent>>,
    /// Rooms seen over mDNS.
    discovery: Arc<Mutex<DiscoveryTable>>,
    /// Advertises the hosted room.
    advertiser: Option<MdnsAdvertiser>,
    /// Browses for rooms.
    browser: Option<MdnsBrowser>,
    /// The working copy of the snapshot. Fields derived from the state
    /// above are refreshed by [`Engine::publish`].
    view: Snapshot,
    /// Where snapshots are published for the handles.
    published: SharedSnapshot,
    /// The UI's event queue.
    events: async_channel::Sender<Event>,
    /// Events raised by the current command, sent after the next publish
    /// so the UI always finds them reflected in the snapshot.
    outbox: Vec<Event>,
    /// The state changed since the last publish.
    dirty: bool,
    /// What this device advertises in its `Hello`s. Always
    /// [`LOCAL_CAPABILITIES`] outside tests.
    local_caps: Capabilities,
    /// Test builds: a lie to tell in outgoing control messages.
    #[cfg(any(test, feature = "test-hooks"))]
    tamper: Option<Tamper>,
    /// Test builds: what keeps jammed control queues full and their
    /// sessions' real writers open. See `Command::JamControlQueue`.
    #[cfg(any(test, feature = "test-hooks"))]
    jammed: Vec<JammedQueue>,
    /// Test builds: peers this device refuses links to. See
    /// `Command::SimulateBlock`.
    #[cfg(any(test, feature = "test-hooks"))]
    blocked: BTreeSet<DeviceId>,
    /// Test builds: peers that get nothing we send. See
    /// `Command::SilenceControlTo`.
    #[cfg(any(test, feature = "test-hooks"))]
    silenced: BTreeSet<DeviceId>,
}

use net::NetEvent;

/// Locks a mutex shared with other threads, recovering it if a holder
/// panicked: the guarded values (discovery table, pairing gate) stay
/// consistent after any single update.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Engine {
    /// Loads settings, identity, trust store and saved rooms, then starts
    /// the network. Never fails: each problem becomes a notice and the
    /// engine runs with defaults. Must run inside the Tokio runtime.
    fn load(
        config: EngineConfig,
        events: async_channel::Sender<Event>,
        published: SharedSnapshot,
    ) -> Self {
        let EngineConfig {
            paths,
            secrets,
            clock,
            bind_addr,
            enable_mdns,
            displays,
            rights,
            autostart,
            by_windows,
            updates,
            input,
        } = config;
        let mut notices = Vec::new();

        // Phase-3 §1.14: a remote (RDP) session cannot capture or inject
        // input; the flag is published and the user told once at startup.
        if input
            .as_ref()
            .is_some_and(|i| i.session_events.remote_session())
        {
            notices.push(Notice::RemoteSessionUnsupported);
        }

        let settings = match load_settings(&paths, clock.as_ref()) {
            Ok(outcome) => {
                if outcome.quarantined_corrupt.is_some() {
                    notices.push(Notice::SettingsRecoveredFromCorruption);
                }
                outcome.value
            }
            Err(e) => {
                tracing::warn!(error = %e, "settings could not be read; using defaults");
                notices.push(Notice::StorageUnavailable);
                PersistedSettings::default()
            }
        };

        let identity_store = IdentityStore::new(paths.clone(), secrets, Arc::clone(&clock));
        let (identity, identity_corrupted) = match identity_store.load_or_create() {
            Ok(identity) => (Some(identity), false),
            Err(IdentityError::Corrupted { .. }) => {
                notices.push(Notice::IdentityCorrupted);
                (None, true)
            }
            Err(e) => {
                tracing::warn!(error = %e, "identity could not be loaded or created");
                notices.push(Notice::StorageUnavailable);
                (None, false)
            }
        };

        let trust = match TrustStore::load(&paths, clock.as_ref()) {
            Ok((store, moved)) => {
                if moved.is_some() {
                    notices.push(Notice::SettingsRecoveredFromCorruption);
                }
                Some(store)
            }
            Err(e) => {
                tracing::warn!(error = %e, "paired devices could not be read");
                notices.push(Notice::StorageUnavailable);
                None
            }
        };

        let mut view = Snapshot::placeholder();
        match load_saved_rooms(&paths, clock.as_ref()) {
            Ok(outcome) => {
                if outcome.quarantined_corrupt.is_some() {
                    notices.push(Notice::SettingsRecoveredFromCorruption);
                }
                view.saved_rooms = outcome.value;
            }
            Err(e) => {
                tracing::warn!(error = %e, "saved rooms could not be read");
                notices.push(Notice::StorageUnavailable);
            }
        }

        let (net_tx, net_rx) = mpsc::channel(net::NET_QUEUE);
        let local_id = identity
            .as_ref()
            .map_or(NO_DEVICE_ID, DeviceIdentity::device_id);
        // The INPUT flag is advertised only with an input stack to back
        // it — a peer reading it may open an input channel (phase-3
        // §1.1) — and never in a remote session (§1.14). FLOOR rides
        // with it: the floor rulings of ADR 0011 are part of this
        // build's input protocol.
        let local_caps = match &input {
            Some(devices) if !devices.session_events.remote_session() => {
                let mut caps = LOCAL_CAPABILITIES.0 | Capabilities::INPUT.0 | Capabilities::FLOOR.0;
                // CLIPBOARD is advertised only with a backend to back it
                // (phase-4 §P4-T3): a peer reading it may send offers and
                // open fetch channels.
                if devices.clipboard.is_some() {
                    caps |= Capabilities::CLIPBOARD.0 | Capabilities::FILES.0;
                    caps |= Capabilities::SEND.0;
                    if devices.drags.is_some() {
                        caps |= Capabilities::DRAG.0;
                    }
                }
                if devices.stage.is_some() {
                    caps |= Capabilities::WINDOWS.0 | Capabilities::PULL.0;
                    caps |= Capabilities::SIZE.0;
                }
                Capabilities(caps)
            }
            _ => LOCAL_CAPABILITIES,
        };
        // The control machine rides the same identity (§1.2).
        let control = identity
            .as_ref()
            .map(|i| crate::control::ControlMachine::new(i.device_id()));
        let mut engine = Self {
            paths,
            discovery: Arc::new(Mutex::new(DiscoveryTable::new(Arc::clone(&clock)))),
            clock,
            bind_addr,
            enable_mdns,
            identity_store,
            identity,
            identity_corrupted,
            trust,
            unsaved_pins: BTreeSet::new(),
            notice_raised_ms: Vec::new(),
            settings,
            computer_name: default_device_name(),
            room: None,
            layout: LayoutMachine::new(),
            layout_wish: None,
            address: None,
            catchup_sent: BTreeSet::new(),
            local_monitors: None,
            displays_task: None,
            input,
            control,
            clipboard_sync: clipboard::ClipboardSync::default(),
            files: files::FileShare::default(),
            sent: sent::SentFiles::default(),
            drag: drag::DragShare::default(),
            windows: windows::WindowShare::default(),
            hands: hands::Hands::default(),
            absences: away::Absences::default(),
            start: autostart::Start::new(autostart, by_windows),
            update: update::Update::new(updates),
            back: back::Back::default(),
            heartbeat_task: None,
            cursor_pos: yoink_layout::PxPoint::default(),
            map: None,
            edge: crate::edge::EdgeTrigger::new(),
            edge_watch: edges::EdgeWatch::default(),
            last_crossing: None,
            cross_cooldown: None,
            pending_sync: None,
            capture_sink: None,
            report_generation: 0,
            displays_failed: false,
            layout_reported: false,
            room_device_name: String::new(),
            gate: None,
            pairings_in_flight: 0,
            pending_pairing: None,
            pending_probe: None,
            next_attempt: 0,
            host_link: None,
            hosts_code: None,
            peer_links: HashMap::new(),
            probe_peers: BTreeSet::new(),
            next_probe_ms: 0,
            endpoint: None,
            listen_port: None,
            accept_task: None,
            pins: PinSet::new(),
            session_fps: BTreeSet::new(),
            join_pins: BTreeSet::new(),
            links: LinkRegistry::new(local_id),
            sessions: HashMap::new(),
            rights,
            net_tx,
            net_rx: Some(net_rx),
            advertiser: None,
            browser: None,
            view,
            published,
            events,
            outbox: Vec::new(),
            dirty: true,
            local_caps,
            #[cfg(any(test, feature = "test-hooks"))]
            tamper: None,
            #[cfg(any(test, feature = "test-hooks"))]
            jammed: Vec::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            blocked: BTreeSet::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            silenced: BTreeSet::new(),
        };
        // One notice per kind of startup problem is enough.
        for notice in notices {
            if !engine.view.notices.contains(&notice) {
                engine.raise(notice);
            }
        }
        engine.look_at_start();
        engine.rebuild_room_machine();
        engine.start_discovery();
        engine.start_endpoint();
        engine.begin_to_go_back();
        if let Some(displays) = displays {
            engine.displays_task = Some(tokio::spawn(net::watch_displays(
                displays,
                engine.net_tx.clone(),
            )));
        }
        if let Some(input) = &engine.input {
            // The capture sink exists before capture does:
            // `start_capture` gives it to `InputCapture::start` and this
            // task just waits for events to coalesce and forward.
            let (sink, events) = async_channel::bounded(net::CAPTURE_QUEUE);
            engine.capture_sink = Some(sink);
            tokio::spawn(net::forward_capture(events, engine.net_tx.clone()));
            tokio::spawn(net::forward_session_events(
                input.session_events.events(),
                engine.net_tx.clone(),
            ));
            if let Some(drags) = &input.drags {
                tokio::spawn(net::forward_drags(drags.events(), engine.net_tx.clone()));
            }
            if let Some(stage) = &input.stage {
                let (events, net) = (stage.events(), engine.net_tx.clone());
                tokio::spawn(windows::forward_shown(events, net));
            }
            if let Some(away) = &input.away {
                let (events, net) = (away.events(), engine.net_tx.clone());
                tokio::spawn(away::forward_away(events, net));
            }
        }
        let widgets = engine.settings.widgets;
        let away = engine.input.as_mut().and_then(|input| input.away.as_mut());
        if let Some((away, SavedPlace(at))) = away.zip(widgets) {
            away.put_widgets(at);
        }
        // The clipboard moves onto its own worker thread: no clipboard
        // call ever runs on (and stalls) the engine loop.
        if let Some(clip) = engine.input.as_mut().and_then(|i| i.clipboard.take()) {
            tokio::spawn(net::forward_clipboard(clip.events(), engine.net_tx.clone()));
            engine.clipboard_sync =
                clipboard::ClipboardSync::new(clipboard::ClipWorker::spawn(clip));
            engine.sweep_files();
        }
        engine.start_capture();
        engine
    }

    /// The event loop. Each command, network event and tick is applied in
    /// turn and followed by a publish if anything changed. Ends when every
    /// handle is dropped.
    async fn run(mut self, commands: async_channel::Receiver<Command>) {
        let Some(mut net_rx) = self.net_rx.take() else {
            return;
        };
        let mut tick = tokio::time::interval(TICK_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The control machine's Enter deadline and session lease need a
        // finer beat than the room timers (phase-3 §1.7).
        let mut control_tick =
            tokio::time::interval(Duration::from_millis(crate::control::SESSION_PING_MS));
        control_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Ok(command) => self.handle(command),
                    Err(_) => break,
                },
                // The engine holds a sender, so this never ends.
                Some(event) = net_rx.recv() => self.on_net(event),
                _ = tick.tick() => self.on_tick(),
                _ = control_tick.tick() => self.on_control_tick(),
            }
            self.publish_if_dirty();
        }
        // Whoever would still wait for an answer learns that none comes.
        drop(net_rx);
        self.shutdown().await;
    }

    /// Applies one command to the state. Never blocks on the network.
    fn handle(&mut self, command: Command) {
        tracing::debug!(command = command_kind(&command), "command received");
        match command {
            Command::CreateRoom { name } => self.create_room(&name),
            Command::JoinRoom { target, code } => self.join_room(target, code),
            Command::AnswerJoinRequest {
                device,
                allow,
                remember,
            } => self.answer_join(device, allow, remember),
            Command::LeaveRoom => self.leave_room(),
            Command::LeaveUntilNextStart => self.leave_for_now(),
            Command::CloseRoom => self.close_room(),
            Command::RemoveMember { device } => self.remove_member(device),
            Command::DismissNotice { index } => {
                if index < self.view.notices.len() {
                    self.view.notices.remove(index);
                    self.notice_raised_ms.remove(index);
                    self.dirty = true;
                }
            }
            Command::UpdateDeviceName { name } => {
                let clean = sanitize_name(&name, MAX_NAME_CHARS);
                // Nothing left means "use the computer name".
                let chosen = (!clean.is_empty()).then_some(clean);
                self.update_settings(|s| s.device_name = chosen);
                self.refresh_room_machine();
            }
            Command::UpdateDevicePermissions { device, perms } => {
                let key = device.to_hex();
                if !self.settings.per_device.contains_key(&key)
                    && self.settings.per_device.len() >= MAX_PER_DEVICE_ENTRIES
                {
                    tracing::warn!("per-device permissions are full; change refused");
                    self.raise(Notice::StorageUnavailable);
                    return;
                }
                let allow = perms.allow_control;
                self.update_settings(|s| {
                    s.per_device.insert(key, perms);
                });
                if !allow {
                    self.drive_control_ctx(|machine, ctx| {
                        machine.on_consent_revoked(Some(device), ctx)
                    });
                }
            }
            Command::RemoveTrustedDevice { device } => self.remove_trusted_device(&device),
            Command::SetCloseToTray(on) => self.update_settings(|s| s.close_to_tray = on),
            Command::SetSharingPaused(paused) => {
                self.update_settings(|s| s.sharing_paused = paused);
                // Pausing ends every live session leg (phase-3 §1.7).
                self.drive_control(|machine| machine.on_sharing_paused(paused));
                // The room is told: hosting writes it into the roster at
                // once, joined reports it to the host.
                let actions = self
                    .room
                    .as_mut()
                    .map(|room| room.set_sharing_paused(paused))
                    .unwrap_or_default();
                self.apply(actions);
                self.tell_host_status();
            }
            Command::SetStartWithWindows(on) => self.start_with_windows(on),
            Command::LookForUpdate => self.look_for_update(),
            Command::LoadUpdate => self.load_update(),
            Command::SetOpenAfterStart(on) => {
                if on {
                    self.allowed_by_hand();
                }
                self.update_settings(|s| s.open_after_start = on);
            }
            Command::SetAllowControl(on) => {
                self.allowed_by_hand();
                self.update_settings(|s| s.allow_control = on);
                // I9: consent is checked while a session runs, not only
                // at `Enter`.
                if !on {
                    self.drive_control_ctx(|machine, ctx| machine.on_consent_revoked(None, ctx));
                }
            }
            // The new combo applies to the live capture as well; the
            // setting is what `CaptureConfig` is built from.
            Command::SetPanicHotkey(hotkey) => self.set_hotkeys(CaptureConfig {
                panic_hotkey: hotkey,
                ..self.capture_config()
            }),
            Command::SetLockCursorHotkey(hotkey) => self.set_hotkeys(CaptureConfig {
                lock_cursor_hotkey: hotkey,
                ..self.capture_config()
            }),
            Command::SetSendWindowHotkey(hotkey) => self.set_hotkeys(CaptureConfig {
                send_window_hotkey: hotkey,
                ..self.capture_config()
            }),
            Command::SetWindowsLeave(on) => {
                self.update_settings(|s| s.windows_leave = on);
                self.windows_tick();
            }
            Command::SetMinimapPlacement(placement) => {
                self.update_settings(|s| s.minimap_placement = placement);
                // The overlay keeps it for the next show; while the map
                // is up it repositions at once (P3b-B).
                if let Some(input) = &mut self.input {
                    input.overlay.set_placement(placement);
                }
            }
            Command::CancelTransfer(id) => self.cancel_transfer(id),
            Command::ShowWindow { window, on } => self.show_window(window, on),
            Command::EndWindow(id) => {
                self.end_window_here(id);
                self.windows_tick();
            }
            Command::DismissTransfer(id) => self.dismiss_transfer(id),
            Command::SetClipboardSharing(on) => {
                self.update_settings(|s| s.clipboard_sharing = on);
            }
            // A runtime toggle: §1.10 suppresses edge crossings while
            // the cursor is locked.
            Command::TakeBackControl => self.take_back_control(),
            Command::SendActiveWindow => self.send_active_window(),
            Command::SendFiles { to, paths } => self.send_files(to, paths),
            Command::SetCursorLocked(locked) => {
                if self.view.cursor_locked != locked {
                    self.view.cursor_locked = locked;
                    self.dirty = true;
                }
            }
            Command::ConfirmResetIdentity => self.reset_identity(),
            Command::ReplaceLayout {
                base_revision,
                layout,
            } => self.replace_layout(base_revision, layout),
            #[cfg(any(test, feature = "test-hooks"))]
            Command::SimulateLinkLoss => self.simulate_link_loss(),
            #[cfg(any(test, feature = "test-hooks"))]
            Command::SimulateAdvert(room) => self.simulate_advert(&room),
            #[cfg(any(test, feature = "test-hooks"))]
            Command::TamperControl {
                to,
                fake_fp,
                persistent,
            } => {
                self.tamper = Some(Tamper {
                    to,
                    fake_fp,
                    persistent,
                });
            }
            #[cfg(any(test, feature = "test-hooks"))]
            Command::JamControlQueue { to } => self.jam_control_queue(to),
            #[cfg(any(test, feature = "test-hooks"))]
            Command::Hang(time) => thread::sleep(time),
            #[cfg(any(test, feature = "test-hooks"))]
            Command::SilenceControlTo { to } => {
                self.silenced.insert(to);
            }
            #[cfg(any(test, feature = "test-hooks"))]
            Command::SetCapabilities(caps) => self.local_caps = caps,
            #[cfg(any(test, feature = "test-hooks"))]
            Command::SimulateBlock { peer, blocked } => self.simulate_block(peer, blocked),
            #[cfg(any(test, feature = "test-hooks"))]
            Command::SimulateCrossing { target, entry, at } => {
                self.simulate_crossing(target, entry, at);
            }
            #[cfg(any(test, feature = "test-hooks"))]
            Command::DropInputChannels { peer } => self.drop_input_channels(peer),
        }
    }

    /// Applies `change` to the settings and saves them if anything
    /// changed. A failed save keeps the new values in memory and raises
    /// [`Notice::StorageUnavailable`].
    fn update_settings(&mut self, change: impl FnOnce(&mut PersistedSettings)) {
        let mut next = self.settings.clone();
        change(&mut next);
        if next == self.settings {
            return;
        }
        self.settings = next;
        self.dirty = true;
        if let Err(e) = save_settings(&self.paths, &self.settings) {
            tracing::warn!(error = %e, "settings could not be saved; keeping them in memory");
            self.raise(Notice::StorageUnavailable);
        }
    }

    /// Forgets a paired device and its permissions. It is no longer
    /// pinned (unless it is in the current room) or remembered for rooms,
    /// and a link to it outside the room is closed (see
    /// [`Engine::after_device_forgotten`]).
    fn remove_trusted_device(&mut self, device: &DeviceId) {
        let fp = self.known_fp(device);
        let removed = self.trust.as_mut().map(|trust| trust.remove(device));
        match removed {
            Some(Ok(_)) | None => self.after_device_forgotten(*device, fp),
            Some(Err(e)) => {
                // `TrustStore::remove` changes nothing when the write
                // fails, so the device stays listed as paired.
                tracing::warn!(error = %e, "paired device could not be removed");
                self.raise(Notice::StorageUnavailable);
            }
        }
        let key = device.to_hex();
        self.update_settings(|s| {
            s.per_device.remove(&key);
        });
    }

    /// Replaces a corrupted identity after the user agreed, then starts
    /// the network with it.
    fn reset_identity(&mut self) {
        if !self.identity_corrupted {
            return;
        }
        match self.identity_store.confirm_reset_corrupted() {
            Ok((identity, _moved)) => {
                self.links = LinkRegistry::new(identity.device_id());
                self.control = Some(crate::control::ControlMachine::new(identity.device_id()));
                // The fresh machine is `Local` again: drop the map
                // without waiting for the next drive to notice.
                self.sync_map();
                self.identity = Some(identity);
                self.identity_corrupted = false;
                self.dirty = true;
                self.stop_endpoint();
                self.rebuild_room_machine();
                self.start_endpoint();
            }
            Err(e) => {
                tracing::warn!(error = %e, "identity could not be reset");
                self.raise(Notice::StorageUnavailable);
            }
        }
    }

    /// Adds a notice (dropping the oldest past [`MAX_NOTICES`]) and queues
    /// it as an event.
    fn raise(&mut self, notice: Notice) {
        tracing::info!(notice = notice_kind(&notice), "notice raised");
        if matches!(
            notice,
            Notice::HostReclaimed { .. } | Notice::HostChanged { .. }
        ) {
            self.withdraw(|before| *before == Notice::NowHosting);
        }
        let notices = &mut self.view.notices;
        // A control refusal still on screen for the same device says it
        // already; repeated attempts must not stack banners.
        let control = matches!(
            notice,
            Notice::ControlRefused { .. }
                | Notice::ControlBusy { .. }
                | Notice::InputBlocked { .. }
                // An over-cap copy burst says it once per 6 s banner.
                | Notice::ClipboardTooLarge { .. }
                | Notice::ClipboardNotArrived { .. }
        );
        if control && notices.contains(&notice) {
            return;
        }
        if notices.len() >= MAX_NOTICES {
            let excess = notices.len() + 1 - MAX_NOTICES;
            notices.drain(..excess);
            self.notice_raised_ms.drain(..excess);
        }
        notices.push(notice.clone());
        self.notice_raised_ms.push(self.clock.now_ms());
        self.outbox.push(Event::Notice(notice));
        self.dirty = true;
    }

    /// Takes back what is no longer true.
    fn withdraw(&mut self, is_over: impl Fn(&Notice) -> bool) {
        let notices = std::mem::take(&mut self.view.notices);
        let times = std::mem::take(&mut self.notice_raised_ms);
        let left = notices.into_iter().zip(times);
        (self.view.notices, self.notice_raised_ms) =
            left.filter(|(notice, _)| !is_over(notice)).unzip();
        self.dirty = true;
    }

    /// Drops notices past their [`Notice::auto_dismiss_ms`], oldest
    /// indices first so `notice_raised_ms` stays index-parallel.
    /// Blocking notices (`None`) never expire — only they keep the
    /// Dismiss button.
    fn expire_notices(&mut self) {
        let now = self.clock.now_ms();
        let mut expired = Vec::new();
        for (index, notice) in self.view.notices.iter().enumerate() {
            if notice
                .auto_dismiss_ms()
                .is_some_and(|ttl| now.saturating_sub(self.notice_raised_ms[index]) >= ttl)
            {
                expired.push(index);
            }
        }
        if expired.is_empty() {
            return;
        }
        for index in expired.into_iter().rev() {
            self.view.notices.remove(index);
            self.notice_raised_ms.remove(index);
        }
        self.dirty = true;
    }

    /// Publishes if the state changed since the last publish.
    fn publish_if_dirty(&mut self) {
        if self.dirty {
            self.publish();
        }
    }

    /// Refreshes the derived snapshot fields, swaps the published snapshot
    /// and then sends `SnapshotChanged` and the queued events, so a UI
    /// reacting to an event always reads the new state.
    fn publish(&mut self) {
        self.refresh_view();
        let next = Arc::new(self.view.clone());
        match self.published.write() {
            Ok(mut guard) => *guard = next,
            Err(mut poisoned) => **poisoned.get_mut() = next,
        }
        self.dirty = false;
        let outbox = std::mem::take(&mut self.outbox);
        for event in std::iter::once(Event::SnapshotChanged).chain(outbox) {
            if let Err(async_channel::TrySendError::Full(_)) = self.events.try_send(event) {
                // The snapshot holds everything the event said.
                tracing::debug!("event queue full; event dropped");
            }
        }
    }

    /// The control chip the snapshot shows: the machine's phase as the
    /// contract's `ControlState` (`Local` without an identity) and the
    /// floor ruling the target sent our `Remote` leg (ADR 0011).
    pub(super) fn control_view(&self) -> (ControlState, FloorState) {
        let control = self.control.as_ref().map_or(
            ControlState::Local,
            crate::control::ControlMachine::control_state,
        );
        let floor = self
            .control
            .as_ref()
            .and_then(crate::control::ControlMachine::remote_floor)
            .map_or(FloorState::Holder, |f| match f {
                crate::control::RemoteFloor::Active => FloorState::Holder,
                crate::control::RemoteFloor::GuestLocal => FloorState::GuestLocal,
                crate::control::RemoteFloor::GuestPeer(peer) => FloorState::GuestPeer(peer),
            });
        (control, floor)
    }

    /// The effective, sanitised device name.
    fn device_name(&self) -> String {
        self.settings
            .device_name
            .as_deref()
            .map(|n| sanitize_name(n, MAX_NAME_CHARS))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| self.computer_name.clone())
    }

    /// Recomputes the snapshot fields that mirror engine state.
    fn refresh_view(&mut self) {
        let name = self.device_name();
        self.view.this_device = match &self.identity {
            Some(identity) => DeviceInfo {
                id: identity.device_id(),
                fp_prefix: identity.cert_fingerprint().prefix_hex(),
                name: name.clone(),
                address: self.address,
            },
            None => DeviceInfo {
                id: NO_DEVICE_ID,
                fp_prefix: String::new(),
                name: name.clone(),
                address: None,
            },
        };
        self.view.identity_corrupted = self.identity_corrupted;
        self.view.update = self.update.state.clone();
        self.view.trusted_peers = self
            .trust
            .as_ref()
            .map(TrustStore::list)
            .unwrap_or_default();
        // Keys were checked on load and are written only from `DeviceId`s.
        let per_device: BTreeMap<_, _> = self
            .settings
            .per_device
            .iter()
            .filter_map(|(key, perms)| DeviceId::from_hex(key).map(|id| (id, perms.clone())))
            .collect();
        self.view.settings = Settings {
            device_name: name,
            sharing_paused: self.settings.sharing_paused,
            close_to_tray: self.settings.close_to_tray,
            allow_control: self.lets_in(),
            start_with_windows: self.start.state,
            open_after_start: self.settings.open_after_start,
            panic_hotkey: self.settings.panic_hotkey,
            lock_cursor_hotkey: self.settings.lock_cursor_hotkey,
            send_window_hotkey: self.settings.send_window_hotkey,
            windows_leave: self.settings.windows_leave,
            minimap_placement: self.settings.minimap_placement,
            per_device,
            clipboard_sharing: self.settings.clipboard_sharing,
        };
        // Phase-3 §1.14: capture and injection are unavailable in a
        // remote session, so the flag mirrors the platform probe.
        let control = self.control.as_ref();
        self.view.visitor_has_mouse =
            control.is_some_and(|control| control.floor_holder().is_some());
        self.view.remote_session = self
            .input
            .as_ref()
            .is_some_and(|i| i.session_events.remote_session());
        // The control machine maps its phase to the contract's
        // `ControlState` (`Local` without an identity).
        (self.view.control, self.view.floor) = self.control_view();
        // Whoever only looks for his last room can do anything else meanwhile.
        self.view.room = if self.quiet_join_active() {
            RoomState::Idle
        } else {
            self.room_state()
        };
        self.view.looking_for = self.looking_for().map(|room| room.room_name.clone());
        match &self.room {
            Some(room) => {
                self.view.active_room_name = room.room_name().map(str::to_owned);
                self.view.roster = room.roster().to_vec();
                // The room machine never fills `monitors`; the display
                // map the layout machine keeps is the shared truth.
                for member in &mut self.view.roster {
                    member.monitors = self
                        .layout
                        .displays()
                        .get(&layout_device(member.device_id))
                        .map(<[yoink_layout::Monitor]>::to_vec)
                        .unwrap_or_default();
                }
                self.view.pending_joins = room.pending_joins().to_vec();
                self.view.original_host = room.original_host();
                self.view.next_host = room.next_host();
            }
            None => {
                self.view.active_room_name = None;
                self.view.roster = Vec::new();
                self.view.pending_joins = Vec::new();
                self.view.original_host = None;
                self.view.next_host = None;
            }
        }
        self.view.layout = self.layout.layout().clone();
        self.view.can_arrange =
            self.room_state() == RoomState::Hosting || self.host_to_ask().is_some();
        self.view.broken_links = self.layout.broken_links().into_iter().collect();
        self.share_code();
        self.view.host_pairing_code = self.current_code().or_else(|| self.hosts_code());
        self.view.host_address = self.host_address();
        self.view.listen_port = self.listen_port;
    }

    /// The room state the UI sees: the machine's, or `Joining` while
    /// pairing with a host.
    fn room_state(&self) -> RoomState {
        if self.pending_pairing.is_some() {
            return RoomState::Joining;
        }
        self.room
            .as_ref()
            .map_or(RoomState::Idle, RoomMachine::state)
    }
}

/// The command's name for logs; never its payload (I6).
fn command_kind(command: &Command) -> &'static str {
    match command {
        Command::CreateRoom { .. } => "CreateRoom",
        Command::JoinRoom { .. } => "JoinRoom",
        Command::AnswerJoinRequest { .. } => "AnswerJoinRequest",
        Command::LeaveRoom => "LeaveRoom",
        Command::LeaveUntilNextStart => "LeaveUntilNextStart",
        Command::CloseRoom => "CloseRoom",
        Command::RemoveMember { .. } => "RemoveMember",
        Command::DismissNotice { .. } => "DismissNotice",
        Command::UpdateDeviceName { .. } => "UpdateDeviceName",
        Command::UpdateDevicePermissions { .. } => "UpdateDevicePermissions",
        Command::RemoveTrustedDevice { .. } => "RemoveTrustedDevice",
        Command::SetCloseToTray(_) => "SetCloseToTray",
        Command::SetSharingPaused(_) => "SetSharingPaused",
        Command::SetAllowControl(_) => "SetAllowControl",
        Command::SetStartWithWindows(_) => "SetStartWithWindows",
        Command::LookForUpdate => "LookForUpdate",
        Command::LoadUpdate => "LoadUpdate",
        Command::SetOpenAfterStart(_) => "SetOpenAfterStart",
        Command::SetPanicHotkey(_) => "SetPanicHotkey",
        Command::SetLockCursorHotkey(_) => "SetLockCursorHotkey",
        Command::SetSendWindowHotkey(_) => "SetSendWindowHotkey",
        Command::SetMinimapPlacement(_) => "SetMinimapPlacement",
        Command::SetClipboardSharing(_) => "SetClipboardSharing",
        Command::CancelTransfer(_) => "CancelTransfer",
        Command::ShowWindow { .. } => "ShowWindow",
        Command::SetWindowsLeave(_) => "SetWindowsLeave",
        Command::EndWindow(_) => "EndWindow",
        Command::DismissTransfer(_) => "DismissTransfer",
        Command::SetCursorLocked(_) => "SetCursorLocked",
        Command::TakeBackControl => "TakeBackControl",
        Command::SendActiveWindow => "SendActiveWindow",
        Command::SendFiles { .. } => "SendFiles",
        Command::ConfirmResetIdentity => "ConfirmResetIdentity",
        Command::ReplaceLayout { .. } => "ReplaceLayout",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::SimulateLinkLoss => "SimulateLinkLoss",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::SimulateAdvert(_) => "SimulateAdvert",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::TamperControl { .. } => "TamperControl",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::JamControlQueue { .. } => "JamControlQueue",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::Hang(_) => "Hang",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::SilenceControlTo { .. } => "SilenceControlTo",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::SetCapabilities(_) => "SetCapabilities",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::SimulateBlock { .. } => "SimulateBlock",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::SimulateCrossing { .. } => "SimulateCrossing",
        #[cfg(any(test, feature = "test-hooks"))]
        Command::DropInputChannels { .. } => "DropInputChannels",
    }
}

/// The notice's name for logs; never its payload (I6).
fn notice_kind(notice: &Notice) -> &'static str {
    match notice {
        Notice::IdentityCorrupted => "IdentityCorrupted",
        Notice::SettingsRecoveredFromCorruption => "SettingsRecoveredFromCorruption",
        Notice::StorageUnavailable => "StorageUnavailable",
        Notice::OthersKeptOut => "OthersKeptOut",
        Notice::StartNotChanged => "StartNotChanged",
        Notice::NetworkUnavailable => "NetworkUnavailable",
        Notice::AlreadyInRoom => "AlreadyInRoom",
        Notice::DuplicateDeviceSession => "DuplicateDeviceSession",
        Notice::AuthenticationRequired => "AuthenticationRequired",
        Notice::ProtocolError => "ProtocolError",
        Notice::InvalidAddress(_) => "InvalidAddress",
        Notice::IncompatibleVersion { .. } => "IncompatibleVersion",
        Notice::PairingFailed => "PairingFailed",
        Notice::PairingLockedOut { .. } => "PairingLockedOut",
        Notice::JoinDenied => "JoinDenied",
        Notice::JoinTimedOut => "JoinTimedOut",
        Notice::RoomFull => "RoomFull",
        Notice::RemovedByHost => "RemovedByHost",
        Notice::RoomClosedByHost => "RoomClosedByHost",
        Notice::ConnectionLostReconnecting => "ConnectionLostReconnecting",
        Notice::DisconnectedTimeout => "DisconnectedTimeout",
        Notice::FirewallBlocked { .. } => "FirewallBlocked",
        Notice::LayoutUpdateRejected => "LayoutUpdateRejected",
        Notice::LayoutSynced { .. } => "LayoutSynced",
        Notice::DisplaysUnavailable => "DisplaysUnavailable",
        Notice::NowHosting => "NowHosting",
        Notice::HostingAgain => "HostingAgain",
        Notice::HostChanged { .. } => "HostChanged",
        Notice::HostReclaimed { .. } => "HostReclaimed",
        Notice::ControlRefused { .. } => "ControlRefused",
        Notice::ControlBusy { .. } => "ControlBusy",
        Notice::InputBlocked { .. } => "InputBlocked",
        Notice::RemoteSessionUnsupported => "RemoteSessionUnsupported",
        Notice::FloorChanged { .. } => "FloorChanged",
        Notice::FloorRegained { .. } => "FloorRegained",
        Notice::ClipboardTooLarge { .. } => "ClipboardTooLarge",
        Notice::ClipboardNotArrived { .. } => "ClipboardNotArrived",
        Notice::EdgeObstructed { .. } => "EdgeObstructed",
        Notice::WindowNotShown { .. } => "WindowNotShown",
        Notice::FilesNotSent { .. } => "FilesNotSent",
        Notice::FilesArrived { .. } => "FilesArrived",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::BTreeMap;
    use std::fs;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use yoink_net::identity::{IdentityStore, default_device_name};
    use yoink_net::pairing::PairingCode;
    use yoink_net::trust::{TrustStore, TrustedPeer};
    use yoink_platform::{AppPaths, ClipboardFormat, Displays};
    use yoink_proto::{
        Capabilities, CertFingerprint, ControlMessage, DeviceId, RoomId, WireDeviceInfo,
    };
    use yoink_testkit::{FakeClock, FakeDisplays, FakeInput, MemSecretStore};

    use crate::contract::{
        Command, CoreHandle, EngineConfig, Event, EventReceiver, MAX_NOTICES, Notice, RoomState,
        RoomTarget, Snapshot, TryRecvEventError,
    };
    use crate::layout_wire::layout_device;
    use crate::persistence::{DevicePermissions, PersistedSettings, load_settings, save_settings};
    use crate::room::ANY_ROOM;

    /// The wall-clock time every test clock starts at.
    const NOW: u64 = 1_700_000_000;

    /// Upper bound for anything a live engine must do; a hang guard only,
    /// never a sleep.
    const HANG_GUARD: Duration = Duration::from_secs(10);

    /// Distinguishes test directories created by one test process.
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh directory under the system temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "yoink-engine-test-{}-{n}-{label}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// Paths rooted here; the config dir does not exist yet.
        fn app_paths(&self) -> AppPaths {
            AppPaths::with_root(self.0.join("config"), self.0.join("local"))
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A headless engine config: fake clock and secret store, no mDNS.
    fn config(paths: &AppPaths) -> EngineConfig {
        EngineConfig {
            paths: paths.clone(),
            secrets: Arc::new(MemSecretStore),
            clock: Arc::new(FakeClock::new(NOW)),
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            enable_mdns: false,
            displays: None,
            rights: Arc::new(yoink_platform::OwnRights),
            autostart: None,
            by_windows: false,
            updates: None,
            input: None,
        }
    }

    /// Runs `future` to completion under the hang guard.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, future)
                .await
                .expect("the engine did not answer in time")
        })
    }

    /// Waits until the published snapshot satisfies `pred`. Every publish
    /// is followed by `SnapshotChanged`, so checking before each await
    /// never misses a change.
    fn wait_until(
        core: &CoreHandle,
        events: &EventReceiver,
        pred: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let waiting = async {
                loop {
                    let snapshot = core.snapshot();
                    if pred(&snapshot) {
                        return snapshot;
                    }
                    if events.recv().await.is_err() {
                        let snapshot = core.snapshot();
                        assert!(pred(&snapshot), "engine stopped first: {snapshot:?}");
                        return snapshot;
                    }
                }
            };
            match tokio::time::timeout(HANG_GUARD, waiting).await {
                Ok(snapshot) => snapshot,
                Err(_) => panic!("timed out waiting; last snapshot: {:?}", core.snapshot()),
            }
        })
    }

    /// The next event, waiting under the hang guard.
    fn next_event(events: &EventReceiver) -> Event {
        block_on(events.recv()).unwrap()
    }

    /// Every event already queued.
    fn drain(events: &EventReceiver) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            out.push(event);
        }
        out
    }

    /// Reads events until the engine has stopped.
    fn wait_closed(events: &EventReceiver) {
        block_on(async { while events.recv().await.is_ok() {} });
    }

    /// Writes `bytes` to `path`, creating its directory.
    fn plant(path: &std::path::Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn trusted(n: u8) -> TrustedPeer {
        TrustedPeer {
            device_id: DeviceId([n; 32]),
            cert_fp: CertFingerprint([n ^ 0xff; 32]),
            name: format!("Peer {n}"),
            paired_unix_secs: NOW,
            remember_for_rooms: true,
        }
    }

    #[test]
    fn headless_corrupted_identity_waits_for_confirm_reset_command() {
        let dir = TestDir::new("corrupt-identity");
        let paths = dir.app_paths();
        let garbage = b"definitely not an identity file";
        plant(&paths.identity_bin(), garbage);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let start = core.snapshot();
        assert!(start.identity_corrupted);
        assert_eq!(start.this_device.id, DeviceId([0; 32]));
        assert_eq!(start.this_device.fp_prefix, "");
        assert!(!start.this_device.name.is_empty());
        assert_eq!(start.notices, [Notice::IdentityCorrupted]);
        assert!(drain(&events).contains(&Event::Notice(Notice::IdentityCorrupted)));

        // Every room command is refused and nothing touches the file.
        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        core.send(Command::JoinRoom {
            target: RoomTarget::Address("192.168.1.20:47800".parse().unwrap()),
            code: Some(PairingCode::parse("123456").unwrap()),
        });
        core.send(Command::AnswerJoinRequest {
            device: DeviceId([3; 32]),
            allow: true,
            remember: true,
        });
        core.send(Command::LeaveRoom);
        core.send(Command::RemoveMember {
            device: DeviceId([3; 32]),
        });
        let refused = wait_until(&core, &events, |s| s.notices.len() == 6);
        assert!(
            refused
                .notices
                .iter()
                .all(|n| *n == Notice::IdentityCorrupted)
        );
        assert!(refused.identity_corrupted);
        assert_eq!(refused.room, RoomState::Idle);
        assert_eq!(fs::read(paths.identity_bin()).unwrap(), garbage);

        core.send(Command::ConfirmResetIdentity);
        let reset = wait_until(&core, &events, |s| !s.identity_corrupted);
        assert_ne!(reset.this_device.id, DeviceId([0; 32]));
        assert_eq!(reset.this_device.fp_prefix.len(), 8);
        let moved = paths.config_dir.join(format!("identity.bin.corrupt.{NOW}"));
        assert_eq!(fs::read(&moved).unwrap(), garbage);
        let stored = IdentityStore::new(
            paths.clone(),
            Arc::new(MemSecretStore),
            Arc::new(FakeClock::new(NOW)),
        )
        .load_or_create()
        .unwrap();
        assert_eq!(stored.device_id(), reset.this_device.id);
        assert_eq!(
            stored.cert_fingerprint().prefix_hex(),
            reset.this_device.fp_prefix
        );

        // Room commands now work: the endpoint was rebuilt for the new
        // identity.
        assert!(reset.listen_port.is_some());
        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let after = wait_until(&core, &events, |s| s.room == RoomState::Hosting);
        assert_eq!(after.notices, refused.notices);
        // A second reset is ignored: the identity stays.
        core.send(Command::ConfirmResetIdentity);
        core.send(Command::SetSharingPaused(true));
        let settled = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(settled.this_device, after.this_device);
        assert_eq!(settled.notices, after.notices);
    }

    #[test]
    fn snapshot_debug_redacts_host_pairing_code() {
        let mut snapshot = Snapshot::placeholder();
        snapshot.room = RoomState::Hosting;
        snapshot.host_pairing_code = Some(PairingCode::parse("135 791").unwrap());
        let text = format!("{snapshot:?}");
        assert!(
            text.contains("host_pairing_code: Some(<redacted>)"),
            "{text}"
        );
        assert!(text.contains("redacted"));
        assert!(
            !text.contains("135791") && !text.contains("135 791"),
            "{text}"
        );

        snapshot.host_pairing_code = None;
        assert!(format!("{snapshot:?}").contains("host_pairing_code: None"));

        // The join command carries the code too; its Debug hides it as well.
        let join = Command::JoinRoom {
            target: RoomTarget::Saved(yoink_proto::RoomId([1; 16])),
            code: Some(PairingCode::parse("135791").unwrap()),
        };
        let text = format!("{join:?}");
        assert!(
            text.contains("redacted") && !text.contains("135791"),
            "{text}"
        );
    }

    #[test]
    fn unusable_hotkeys_are_refused_and_the_panic_key_survives() {
        use yoink_platform::Hotkey;
        let dir = TestDir::new("hotkeys");
        let paths = dir.app_paths();
        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let hk = |t: &str| Hotkey::parse(t).unwrap();
        // A modifier as the key, a bare key, and a clash with the
        // lock-cursor hotkey are all refused; a usable one lands.
        core.send(Command::SetPanicHotkey(hk("ctrl+vk0xa0")));
        core.send(Command::SetPanicHotkey(hk("h")));
        core.send(Command::SetPanicHotkey(Hotkey::DEFAULT_LOCK_CURSOR));
        core.send(Command::SetLockCursorHotkey(hk("ctrl+vk0xa2")));
        core.send(Command::SetPanicHotkey(hk("ctrl+shift+f9")));
        let changed = wait_until(&core, &events, |s| {
            s.settings.panic_hotkey != Hotkey::DEFAULT_PANIC
        });
        assert_eq!(changed.settings.panic_hotkey, hk("ctrl+shift+f9"));
        assert_eq!(
            changed.settings.lock_cursor_hotkey,
            Hotkey::DEFAULT_LOCK_CURSOR
        );
        drop(core);
    }

    #[test]
    fn settings_commands_persist_and_survive_restart() {
        let dir = TestDir::new("settings");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let first = core.snapshot();
        assert!(!first.identity_corrupted);
        assert_ne!(first.this_device.id, DeviceId([0; 32]));
        assert!(first.notices.is_empty());
        assert_eq!(first.settings.device_name, default_device_name());
        assert_eq!(first.this_device.name, default_device_name());
        assert!(first.settings.close_to_tray);
        assert!(!first.settings.sharing_paused);
        assert!(first.settings.per_device.is_empty());

        let peer = DeviceId([7; 32]);
        let perms = DevicePermissions {
            allow_control: false,
            allow_clipboard: true,
            allow_files: false,
            allow_windows: true,
        };
        core.send(Command::UpdateDeviceName {
            name: "  Desk\u{202E} PC\n ".into(),
        });
        core.send(Command::UpdateDevicePermissions {
            device: peer,
            perms: perms.clone(),
        });
        core.send(Command::SetCloseToTray(false));
        core.send(Command::SetSharingPaused(true));
        // Commands run in order, so the last one landing means all did.
        let changed = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(changed.settings.device_name, "Desk PC");
        assert_eq!(changed.this_device.name, "Desk PC");
        assert!(!changed.settings.close_to_tray);
        assert_eq!(
            changed.settings.per_device,
            BTreeMap::from([(peer, perms.clone())])
        );
        assert!(changed.notices.is_empty());
        assert_eq!(
            load_settings(&paths, &clock).unwrap().value,
            PersistedSettings {
                device_name: Some("Desk PC".into()),
                sharing_paused: true,
                close_to_tray: false,
                per_device: BTreeMap::from([(peer.to_hex(), perms)]),
                ..PersistedSettings::default()
            }
        );

        drop(core);
        wait_closed(&events);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let again = core.snapshot();
        assert_eq!(again.settings, changed.settings);
        assert_eq!(again.this_device, changed.this_device);
        assert!(again.notices.is_empty());

        // Whitespace-only input goes back to the computer name.
        core.send(Command::UpdateDeviceName {
            name: " \t ".into(),
        });
        let reset = wait_until(&core, &events, |s| {
            s.settings.device_name == default_device_name()
        });
        assert_eq!(reset.this_device.name, default_device_name());
        assert_eq!(
            load_settings(&paths, &clock).unwrap().value.device_name,
            None
        );
    }

    #[test]
    fn corrupt_settings_file_raises_notice_and_uses_defaults() {
        let dir = TestDir::new("corrupt-settings");
        let paths = dir.app_paths();
        let bad = b"schema_version = 1\nclose_to_tray = [";
        plant(&paths.config_toml(), bad);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let snapshot = core.snapshot();
        assert_eq!(snapshot.notices, [Notice::SettingsRecoveredFromCorruption]);
        assert!(drain(&events).contains(&Event::Notice(Notice::SettingsRecoveredFromCorruption)));
        assert!(snapshot.settings.close_to_tray);
        assert!(!snapshot.settings.sharing_paused);
        assert!(snapshot.settings.per_device.is_empty());
        assert_eq!(snapshot.settings.device_name, default_device_name());
        assert!(!snapshot.identity_corrupted);
        let moved = paths.config_dir.join(format!("config.toml.corrupt.{NOW}"));
        assert_eq!(fs::read(moved).unwrap(), bad);

        // The next change writes a fresh, valid file.
        core.send(Command::SetCloseToTray(false));
        wait_until(&core, &events, |s| !s.settings.close_to_tray);
        let loaded = load_settings(&paths, &FakeClock::new(NOW)).unwrap();
        assert_eq!(loaded.quarantined_corrupt, None);
        assert!(!loaded.value.close_to_tray);
    }

    #[test]
    fn blocked_config_dir_engine_still_runs_with_storage_notice() {
        let dir = TestDir::new("blocked");
        let paths = dir.app_paths();
        fs::write(&paths.config_dir, b"not a directory").unwrap();

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let start = core.snapshot();
        assert_eq!(start.notices, [Notice::StorageUnavailable]);
        assert!(!start.identity_corrupted);
        assert_eq!(start.this_device.id, DeviceId([0; 32]));
        assert_eq!(start.this_device.name, default_device_name());

        core.send(Command::UpdateDeviceName {
            name: "Blocked PC".into(),
        });
        core.send(Command::SetSharingPaused(true));
        let changed = wait_until(&core, &events, |s| s.settings.sharing_paused);
        // Kept in memory although nothing could be saved.
        assert_eq!(changed.settings.device_name, "Blocked PC");
        assert_eq!(changed.this_device.name, "Blocked PC");
        assert_eq!(changed.notices, vec![Notice::StorageUnavailable; 3]);

        // Without an identity, room commands are refused.
        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let refused = wait_until(&core, &events, |s| s.notices.len() == 4);
        assert_eq!(refused.notices.last(), Some(&Notice::StorageUnavailable));
        assert_eq!(fs::read(&paths.config_dir).unwrap(), b"not a directory");
    }

    #[test]
    fn remove_trusted_device_updates_snapshot_and_trust_json() {
        let dir = TestDir::new("trust");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);
        let (mut trust, _) = TrustStore::load(&paths, &clock).unwrap();
        trust.upsert(trusted(1)).unwrap();
        trust.upsert(trusted(2)).unwrap();
        let mut settings = PersistedSettings::default();
        for n in [1, 2] {
            settings
                .per_device
                .insert(DeviceId([n; 32]).to_hex(), DevicePermissions::default());
        }
        save_settings(&paths, &settings).unwrap();

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let start = core.snapshot();
        assert_eq!(start.trusted_peers, [trusted(1), trusted(2)]);
        assert_eq!(start.settings.per_device.len(), 2);

        core.send(Command::RemoveTrustedDevice {
            device: DeviceId([1; 32]),
        });
        let removed = wait_until(&core, &events, |s| s.trusted_peers.len() == 1);
        assert_eq!(removed.trusted_peers, [trusted(2)]);
        assert_eq!(
            removed.settings.per_device.keys().collect::<Vec<_>>(),
            [&DeviceId([2; 32])]
        );
        assert_eq!(
            TrustStore::load(&paths, &clock).unwrap().0.list(),
            [trusted(2)]
        );
        let saved = load_settings(&paths, &clock).unwrap().value;
        assert_eq!(
            saved.per_device.keys().collect::<Vec<_>>(),
            [&DeviceId([2; 32]).to_hex()]
        );

        // Forgetting an unknown device changes nothing and raises nothing.
        core.send(Command::RemoveTrustedDevice {
            device: DeviceId([9; 32]),
        });
        core.send(Command::SetSharingPaused(true));
        let settled = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(settled.trusted_peers, [trusted(2)]);
        assert!(settled.notices.is_empty());
    }

    #[test]
    fn notices_are_capped_and_dismissable() {
        let dir = TestDir::new("notices");
        let paths = dir.app_paths();
        plant(&paths.config_toml(), b"not = [valid");

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        assert_eq!(
            core.snapshot().notices,
            [Notice::SettingsRecoveredFromCorruption]
        );
        drain(&events);

        // Dismissing removes exactly the given index. Joining a new room
        // without a code raises a notice and changes nothing else.
        core.send(join_without_code());
        core.send(Command::DismissNotice { index: 1 });
        core.send(Command::SetSharingPaused(true));
        let dismissed = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(dismissed.notices, [Notice::SettingsRecoveredFromCorruption]);

        // Past the cap the oldest notice goes first. Events of earlier
        // commands were all sent before the barrier's snapshot appeared.
        drain(&events);
        for _ in 0..MAX_NOTICES {
            core.send(join_without_code());
        }
        // Each notice is also raised as an event, sent after its snapshot.
        let mut raised = 0;
        while raised < MAX_NOTICES {
            if next_event(&events) == Event::Notice(Notice::AuthenticationRequired) {
                raised += 1;
            }
        }
        let capped = core.snapshot();
        assert_eq!(
            capped.notices,
            vec![Notice::AuthenticationRequired; MAX_NOTICES]
        );

        // Out of range is ignored; in range removes one.
        core.send(Command::DismissNotice { index: MAX_NOTICES });
        core.send(Command::DismissNotice { index: 99 });
        core.send(Command::DismissNotice { index: 0 });
        core.send(Command::SetSharingPaused(false));
        let settled = wait_until(&core, &events, |s| !s.settings.sharing_paused);
        assert_eq!(settled.notices.len(), MAX_NOTICES - 1);
    }

    /// Alpha finding: banners used to stay until manually dismissed.
    /// An informational notice ages out on its own — the fake clock
    /// crosses its TTL and the next tick sweeps it.
    #[test]
    fn an_informational_notice_dismisses_itself() {
        let d = Device::spawn("info-expiry");
        d.send(Command::CreateRoom { name: "a".into() });
        wait_until(&d.core, &d.events, |s| s.room == RoomState::Hosting);
        d.send(Command::CreateRoom { name: "b".into() });
        wait_until(&d.core, &d.events, |s| {
            s.notices.contains(&Notice::AlreadyInRoom)
        });

        // Just under the TTL a tick leaves it up.
        d.clock
            .advance(Duration::from_millis(crate::contract::NOTICE_INFO_MS - 1));
        std::thread::sleep(Duration::from_millis(1_300));
        assert!(d.core.snapshot().notices.contains(&Notice::AlreadyInRoom));

        // Past it, the next sweep clears it without a Dismiss.
        d.clock.advance(Duration::from_millis(2));
        wait_until(&d.core, &d.events, |s| s.notices.is_empty());
    }

    /// A warning ages out on its longer TTL while a blocking notice —
    /// the only kind still showing a Dismiss button — stays up.
    #[test]
    fn a_blocking_notice_never_dismisses_itself() {
        let dir = TestDir::new("sticky-notice");
        let paths = dir.app_paths();
        plant(&paths.identity_bin(), b"definitely not an identity file");
        plant(&paths.config_toml(), b"not = [valid");
        let d = Device::spawn_parts(dir, Arc::new(FakeClock::new(NOW)), None, None);
        let raised = wait_until(&d.core, &d.events, |s| s.notices.len() == 2);
        assert!(raised.notices.contains(&Notice::IdentityCorrupted));
        assert!(
            raised
                .notices
                .contains(&Notice::SettingsRecoveredFromCorruption)
        );

        // Past the warning's TTL only the blocking notice remains.
        d.clock.advance(Duration::from_millis(
            crate::contract::NOTICE_WARNING_MS + 1,
        ));
        let settled = wait_until(&d.core, &d.events, |s| {
            s.notices == [Notice::IdentityCorrupted]
        });
        assert_eq!(settled.notices.len(), 1);

        // And no amount of time shifts it — the user must act.
        d.clock.advance(Duration::from_secs(3_600));
        std::thread::sleep(Duration::from_millis(1_300));
        assert_eq!(d.core.snapshot().notices, [Notice::IdentityCorrupted]);
    }

    #[test]
    fn engine_thread_exits_when_all_handles_dropped() {
        let dir = TestDir::new("exit");
        let paths = dir.app_paths();
        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let clone = core.clone();
        drop(core);

        // One live handle keeps the engine running.
        clone.send(Command::SetSharingPaused(true));
        wait_until(&clone, &events, |s| s.settings.sharing_paused);

        drop(clone);
        wait_closed(&events);
        assert_eq!(events.try_recv(), Err(TryRecvEventError::Closed));
    }

    /// The end of the app: `stop` ends the engine although other handles
    /// are alive, and returns once it is gone.
    #[test]
    fn headless_stop_waits_for_the_engine_to_end() {
        let device = Device::spawn_with_input("stop", vec![monitor("m", 0, 0, 1920, 1080)]);
        let other = device.core.clone();
        assert!(device.core.stop(HANG_GUARD));
        wait_closed(&device.events);
        other.send(Command::SetSharingPaused(true));
        assert!(!other.snapshot().settings.sharing_paused);
        assert!(other.stop(Duration::ZERO), "stopping twice is fine");
    }

    // ----- headless networking (real loopback QUIC) -----

    /// One engine with its own directory and clock.
    struct Device {
        core: CoreHandle,
        events: EventReceiver,
        clock: Arc<FakeClock>,
        displays: Option<Arc<FakeDisplays>>,
        input: Option<FakeInput>,
        _dir: TestDir,
    }

    impl Device {
        fn spawn(label: &str) -> Self {
            Self::spawn_parts(
                TestDir::new(label),
                Arc::new(FakeClock::new(NOW)),
                None,
                None,
            )
        }

        /// A device advertising `caps` instead of this build's set, as an
        /// older build would. Set before any command, so every connection
        /// it makes or accepts uses them.
        fn spawn_with_caps(label: &str, caps: Capabilities) -> Self {
            let device = Self::spawn(label);
            device.send(Command::SetCapabilities(caps));
            device
        }

        /// A device whose platform reports `monitors` through a fake.
        fn spawn_with_displays(label: &str, monitors: Vec<yoink_layout::Monitor>) -> Self {
            Self::spawn_parts(
                TestDir::new(label),
                Arc::new(FakeClock::new(NOW)),
                Some(Arc::new(FakeDisplays::new(monitors))),
                None,
            )
        }

        /// A device with the full fake input stack reporting `monitors`;
        /// the kept [`FakeInput`] spies and scripts the engine's copy.
        fn spawn_with_input(label: &str, monitors: Vec<yoink_layout::Monitor>) -> Self {
            Self::spawn_parts(
                TestDir::new(label),
                Arc::new(FakeClock::new(NOW)),
                Some(Arc::new(FakeDisplays::new(monitors))),
                Some(FakeInput::new()),
            )
        }

        fn spawn_parts(
            dir: TestDir,
            clock: Arc<FakeClock>,
            displays: Option<Arc<FakeDisplays>>,
            input: Option<FakeInput>,
        ) -> Self {
            Self::spawn_as(dir, clock, displays, input, |_| {})
        }

        /// The same with something else in the configuration.
        fn spawn_as(
            dir: TestDir,
            clock: Arc<FakeClock>,
            displays: Option<Arc<FakeDisplays>>,
            input: Option<FakeInput>,
            change: impl FnOnce(&mut EngineConfig),
        ) -> Self {
            let mut cfg = config(&dir.app_paths());
            change(&mut cfg);
            cfg.clock = clock.clone();
            cfg.displays = displays.clone().map(|d| d as Arc<dyn Displays>);
            cfg.input = input.clone().map(FakeInput::bundle);
            let core = CoreHandle::spawn_with(cfg);
            let events = core.events();
            Self {
                core,
                events,
                clock,
                displays,
                input,
                _dir: dir,
            }
        }

        /// Like [`Device::spawn_with_input`] with `clipboard` in place of
        /// the fake one — the real Windows clipboard for the ignored
        /// end-to-end tests.
        #[cfg(windows)]
        fn spawn_with_clipboard(
            label: &str,
            monitors: Vec<yoink_layout::Monitor>,
            clipboard: Box<dyn yoink_platform::clipboard::Clipboard>,
        ) -> Self {
            let dir = TestDir::new(label);
            let clock = Arc::new(FakeClock::new(NOW));
            let displays = Some(Arc::new(FakeDisplays::new(monitors)));
            let input = Some(FakeInput::new());
            let mut cfg = config(&dir.app_paths());
            cfg.clock = clock.clone();
            cfg.displays = displays.clone().map(|d| d as Arc<dyn Displays>);
            cfg.input = input.clone().map(|i| {
                let mut bundle = i.bundle();
                bundle.clipboard = Some(clipboard);
                bundle
            });
            let core = CoreHandle::spawn_with(cfg);
            let events = core.events();
            Self {
                core,
                events,
                clock,
                displays,
                input,
                _dir: dir,
            }
        }

        /// Drops the engine, then starts a fresh one on the same data
        /// directory — as a process restart would.
        fn restart(self) -> Self {
            self.restart_as(|_| {})
        }

        /// The same with something else in the configuration.
        fn restart_as(self, change: impl FnOnce(&mut EngineConfig)) -> Self {
            self.off().on_as(change)
        }

        /// Its program ends, without a word to anybody.
        fn off(self) -> Off {
            let Device {
                core,
                events,
                clock,
                displays,
                input,
                _dir: dir,
            } = self;
            drop(core);
            wait_closed(&events);
            Off {
                dir,
                clock,
                displays,
                input,
            }
        }

        /// The display fake this device was spawned with.
        fn displays(&self) -> &FakeDisplays {
            self.displays
                .as_deref()
                .expect("device was spawned without displays")
        }

        /// The input fake this device was spawned with — a spy clone of
        /// the one bundled into `EngineConfig::input`.
        fn input(&self) -> &FakeInput {
            self.input
                .as_ref()
                .expect("device was spawned without an input stack")
        }

        fn snap(&self) -> Arc<Snapshot> {
            self.core.snapshot()
        }

        fn send(&self, command: Command) {
            self.core.send(command);
        }

        fn wait(&self, pred: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
            wait_until(&self.core, &self.events, pred)
        }

        /// Like [`Device::wait`], also returning every event read.
        fn wait_collect(&self, pred: impl Fn(&Snapshot) -> bool) -> (Arc<Snapshot>, Vec<Event>) {
            let mut seen = Vec::new();
            let snapshot = block_on(async {
                loop {
                    let snapshot = self.core.snapshot();
                    if pred(&snapshot) {
                        return snapshot;
                    }
                    match self.events.recv().await {
                        Ok(event) => seen.push(event),
                        Err(_) => panic!("engine stopped first: {snapshot:?}"),
                    }
                }
            });
            seen.extend(drain(&self.events));
            (snapshot, seen)
        }

        fn id(&self) -> DeviceId {
            self.snap().this_device.id
        }

        /// This device's listening address on loopback.
        fn address(&self) -> RoomTarget {
            let port = self.snap().listen_port.expect("the endpoint is bound");
            RoomTarget::Address(SocketAddr::from(([127, 0, 0, 1], port)))
        }

        /// The code this host shows.
        fn code(&self) -> PairingCode {
            self.snap()
                .host_pairing_code
                .clone()
                .expect("hosting devices show a code")
        }
    }

    /// A device whose program does not run. All that is on its disk is there.
    struct Off {
        dir: TestDir,
        clock: Arc<FakeClock>,
        displays: Option<Arc<FakeDisplays>>,
        input: Option<FakeInput>,
    }

    impl Off {
        fn on(self) -> Device {
            self.on_as(|_| {})
        }

        /// The same with something else in the configuration.
        fn on_as(self, change: impl FnOnce(&mut EngineConfig)) -> Device {
            Device::spawn_as(self.dir, self.clock, self.displays, self.input, change)
        }
    }

    /// A device hosting a room called "Desk".
    fn host() -> Device {
        let host = Device::spawn("host");
        assert!(host.snap().listen_port.is_some());
        host.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let hosting = host.wait(|s| s.room == RoomState::Hosting);
        assert_eq!(hosting.active_room_name.as_deref(), Some("Desk"));
        assert!(hosting.host_pairing_code.is_some());
        assert_eq!(hosting.roster.len(), 1);
        host
    }

    /// A code that differs from `code` in its first digit.
    fn wrong_code(code: &PairingCode) -> PairingCode {
        let digits = code.expose_display();
        let first = if digits.starts_with('0') { '1' } else { '0' };
        PairingCode::parse(&format!("{first}{}", &digits[1..])).unwrap()
    }

    /// A join that always needs a code: by address, without one.
    /// Refused at once: at a plain address it would first be looked who is there.
    fn join_without_code() -> Command {
        Command::JoinRoom {
            target: RoomTarget::Discovered {
                room_id: RoomId([7; 16]),
                host_fp_prefix: "0011223344556677".to_owned(),
            },
            code: None,
        }
    }

    fn is_join_requested(event: &Event) -> bool {
        matches!(event, Event::JoinRequested { .. })
    }

    /// Pairs `joiner` with `host` using the displayed code, approves it
    /// and waits until both see it in the room.
    fn join_and_approve(host: &Device, joiner: &Device, remember: bool) {
        let before = host.snap().roster.len();
        joiner.send(Command::JoinRoom {
            target: host.address(),
            code: Some(host.code()),
        });
        let joiner_id = joiner.id();
        // Wait on the event, not the snapshot: the engine swaps the
        // snapshot before it sends the batch's events, so a snapshot
        // wait can return before `JoinRequested` is queued. Once the
        // event is here the snapshot already holds the request.
        while !matches!(
            next_event(&host.events),
            Event::JoinRequested { device_id, .. } if device_id == joiner_id
        ) {}
        let asked = host.snap();
        let request = asked
            .pending_joins
            .iter()
            .find(|p| p.device_id == joiner_id)
            .unwrap();
        assert_eq!(
            request.cert_fp.prefix_hex(),
            joiner.snap().this_device.fp_prefix
        );
        host.send(Command::AnswerJoinRequest {
            device: joiner_id,
            allow: true,
            remember,
        });
        host.wait(|s| s.roster.len() == before + 1 && s.pending_joins.is_empty());
        joiner.wait(|s| s.room == RoomState::Joined && s.roster.len() == before + 1);
    }

    #[test]
    fn headless_create_pair_approve_roster_sync_leave_and_rejoin_without_code() {
        let host = host();
        let joiner = Device::spawn("joiner");
        let old_code = host.code();
        join_and_approve(&host, &joiner, true);

        let joined = joiner.snap();
        assert_eq!(joined.active_room_name.as_deref(), Some("Desk"));
        let hosted = host.wait(|s| s.roster.iter().all(|m| m.online));
        let ids = |s: &Snapshot| s.roster.iter().map(|m| m.device_id).collect::<Vec<_>>();
        assert_eq!(ids(&hosted), [host.id(), joiner.id()]);
        assert_eq!(ids(&joined), [host.id(), joiner.id()]);
        assert!(joined.roster[0].is_host && !joined.roster[1].is_host);
        // The code was used up by the attempt.
        assert_ne!(hosted.host_pairing_code.as_ref(), Some(&old_code));
        // Both remember each other; the host remembers the joiner for rooms.
        assert!(
            hosted
                .trusted_peers
                .iter()
                .any(|p| p.device_id == joiner.id() && p.remember_for_rooms)
        );
        assert!(
            joined
                .trusted_peers
                .iter()
                .any(|p| p.device_id == host.id())
        );
        let saved = &joined.saved_rooms[0];
        assert_eq!(joined.saved_rooms.len(), 1);
        assert_eq!(saved.room_name, "Desk");
        assert_eq!(saved.host_device_id, host.id());
        assert!(saved.auto_rejoin);
        let room_id = saved.room_id;
        assert!(joined.notices.is_empty(), "{:?}", joined.notices);

        // Leaving: both rosters shrink back.
        joiner.send(Command::LeaveRoom);
        let left = joiner.wait(|s| s.room == RoomState::Idle);
        assert!(left.roster.is_empty());
        assert_eq!(left.active_room_name, None);
        host.wait(|s| s.roster.len() == 1);

        // Rejoining the saved room needs no code and no approval.
        drain(&host.events);
        joiner.send(Command::JoinRoom {
            target: RoomTarget::Saved(room_id),
            code: None,
        });
        let again = joiner.wait(|s| s.room == RoomState::Joined && s.roster.len() == 2);
        assert_eq!(again.saved_rooms.len(), 1);
        let (hosted, events) = host.wait_collect(|s| s.roster.len() == 2);
        assert!(hosted.pending_joins.is_empty());
        assert!(!events.iter().any(is_join_requested), "{events:?}");
        assert!(joiner.snap().notices.is_empty());
    }

    #[test]
    fn headless_four_devices_sync_roster_and_sixth_is_refused() {
        let host = host();
        let members: Vec<Device> = (0..4)
            .map(|n| Device::spawn(&format!("member-{n}")))
            .collect();
        for member in &members {
            join_and_approve(&host, member, false);
        }
        let full = host.wait(|s| s.roster.len() == 5 && s.roster.iter().all(|m| m.online));
        let mut expected: Vec<DeviceId> = full.roster.iter().map(|m| m.device_id).collect();
        expected.sort();
        for member in &members {
            let seen = member.wait(|s| s.roster.len() == 5);
            let mut ids: Vec<DeviceId> = seen.roster.iter().map(|m| m.device_id).collect();
            ids.sort();
            assert_eq!(ids, expected);
            assert_eq!(seen.room, RoomState::Joined);
        }

        // A sixth device with a valid code is refused.
        let sixth = Device::spawn("sixth");
        drain(&host.events);
        sixth.send(Command::JoinRoom {
            target: host.address(),
            code: Some(host.code()),
        });
        let refused = sixth.wait(|s| s.notices.contains(&Notice::RoomFull));
        assert_eq!(refused.room, RoomState::Idle);
        assert!(refused.roster.is_empty());
        let after = host.snap();
        assert_eq!(after.roster.len(), 5);
        assert!(after.pending_joins.is_empty());
        assert!(!drain(&host.events).iter().any(is_join_requested));
    }

    #[test]
    fn headless_wrong_code_returns_joiner_to_idle_with_notice() {
        let host = host();
        let joiner = Device::spawn("joiner");
        let shown = host.code();
        joiner.send(Command::JoinRoom {
            target: host.address(),
            code: Some(wrong_code(&shown)),
        });
        let failed = joiner.wait(|s| s.notices.contains(&Notice::PairingFailed));
        assert_eq!(failed.room, RoomState::Idle);
        assert!(failed.trusted_peers.is_empty());
        // The attempt used up the code: the host shows a new one.
        let (hosted, events) = host.wait_collect(|s| s.host_pairing_code.as_ref() != Some(&shown));
        assert!(hosted.host_pairing_code.is_some());
        assert!(hosted.pending_joins.is_empty());
        assert!(hosted.trusted_peers.is_empty());
        assert!(!events.iter().any(is_join_requested));

        // The joiner can try again with the new code.
        join_and_approve(&host, &joiner, false);
    }

    #[test]
    fn headless_join_without_code_for_untrusted_host_asks_for_code() {
        let host = host();
        let joiner = Device::spawn("joiner");
        joiner.send(Command::JoinRoom {
            target: host.address(),
            code: None,
        });
        let asked = joiner.wait(|s| s.notices.contains(&Notice::AuthenticationRequired));
        assert_eq!(asked.room, RoomState::Idle);
        assert_eq!(asked.notices, [Notice::AuthenticationRequired]);
        // A discovered room whose host is not trusted needs a code too.
        joiner.send(Command::JoinRoom {
            target: RoomTarget::Discovered {
                room_id: RoomId([7; 16]),
                host_fp_prefix: host.snap().this_device.fp_prefix.clone(),
            },
            code: None,
        });
        let asked = joiner.wait(|s| s.notices.len() == 2);
        assert_eq!(asked.notices[1], Notice::AuthenticationRequired);
        assert_eq!(asked.room, RoomState::Idle);
        assert!(host.snap().pending_joins.is_empty());
    }

    #[test]
    fn headless_host_drop_transitions_member_to_reconnecting_then_idle() {
        let host = host();
        // A 1.1 member never gets a succession record, so a dropped host
        // still ends in `Idle` — phase-1 behaviour (ADR 0009 §1.6).
        let member = Device::spawn_with_caps("member", Capabilities::LAYOUT);
        join_and_approve(&host, &member, false);

        let Device { core, events, .. } = host;
        drop(core);
        wait_closed(&events);

        let lost = member.wait(|s| s.room == RoomState::Reconnecting);
        assert!(lost.notices.contains(&Notice::ConnectionLostReconnecting));
        assert_eq!(lost.roster.len(), 2);

        member.clock.advance(Duration::from_secs(31));
        let gone = member.wait(|s| s.room == RoomState::Idle);
        assert!(gone.notices.contains(&Notice::DisconnectedTimeout));
        assert!(gone.roster.is_empty());
    }

    /// This build advertises host migration: a dropped host is taken
    /// over by the first-ranked member after the grace, and the other
    /// member rejoins it without any approval (ADR 0009 §1.6, §1.7).
    #[test]
    fn headless_host_crash_successor_hosts_and_member_rejoins() {
        let host = host();
        let first = Device::spawn("first");
        let second = Device::spawn("second");
        join_and_approve(&host, &first, false);
        join_and_approve(&host, &second, false);
        drain(&host.events);

        let Device { core, events, .. } = host;
        drop(core);
        wait_closed(&events);

        first.wait(|s| s.room == RoomState::Reconnecting);
        first.clock.advance(Duration::from_secs(3));
        let hosted = first.wait(|s| s.room == RoomState::Hosting);
        assert!(hosted.notices.contains(&Notice::NowHosting));
        assert_eq!(hosted.active_room_name.as_deref(), Some("Desk"));
        // A fresh pairing gate: the successor shows its own code.
        assert!(hosted.host_pairing_code.is_some());
        let ids = |s: &Snapshot| s.roster.iter().map(|m| m.device_id).collect::<Vec<_>>();
        assert_eq!(ids(&hosted), [first.id(), second.id()]);
        assert!(hosted.roster[0].is_host && hosted.roster[0].online);
        assert!(!hosted.roster[1].online);
        // No join request ever asked for approval.
        assert!(!drain(&first.events).iter().any(is_join_requested));

        // The other member walked to the successor and was let back in.
        second.clock.advance(Duration::from_secs(3));
        let rejoined = second.wait(|s| s.room == RoomState::Joined);
        assert!(
            rejoined
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostChanged { .. }))
        );
        assert_eq!(ids(&rejoined), [first.id(), second.id()]);
        assert!(rejoined.roster[0].is_host);
        assert!(!drain(&second.events).iter().any(is_join_requested));
        first.wait(|s| s.roster.iter().all(|m| m.online));
    }

    /// The original host only blipped: it keeps hosting while the
    /// partitioned member walks and promotes over it. When the links
    /// heal, the acting host's next §1.8 probe reaches the original,
    /// its probe `JoinRequest` is approved, and it steps back down into
    /// the original host — the room converges without anyone being
    /// asked.
    #[test]
    fn headless_blipped_original_host_absorbs_acting_host() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);

        // Cut the pair both ways: the member's host link drops and its
        // redialer cannot get back, so the member walks and promotes.
        let (host_id, member_id) = (host.id(), member.id());
        host.send(Command::SimulateBlock {
            peer: member_id,
            blocked: true,
        });
        member.send(Command::SimulateBlock {
            peer: host_id,
            blocked: true,
        });
        member.wait(|s| s.room == RoomState::Reconnecting);
        member.clock.advance(Duration::from_secs(3));
        member.wait(|s| s.room == RoomState::Hosting);
        host.wait(|s| {
            s.room == RoomState::Hosting
                && s.roster
                    .iter()
                    .any(|m| m.device_id == member_id && !m.online)
        });

        // The partition heals. The acting host's probe beat dials the
        // original host, is let back in as a member and hands over to
        // nobody (the original was already hosting).
        host.send(Command::SimulateBlock {
            peer: member_id,
            blocked: false,
        });
        member.send(Command::SimulateBlock {
            peer: host_id,
            blocked: false,
        });
        member.clock.advance(Duration::from_millis(
            crate::room::RANK_PROBE_INTERVAL_MS + 1_000,
        ));
        let joined = member.wait(|s| s.room == RoomState::Joined);
        assert!(
            joined
                .roster
                .iter()
                .any(|m| m.is_host && m.device_id == host_id)
        );
        assert!(
            joined
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostReclaimed { .. }))
        );
        assert!(member.snap().pending_joins.is_empty());
        assert!(host.snap().pending_joins.is_empty());
        assert!(!drain(&host.events).iter().any(is_join_requested));
        assert!(!drain(&member.events).iter().any(is_join_requested));
        host.wait(|s| s.roster.iter().all(|m| m.online));
    }

    /// A two-device room promotes its only member: it hosts alone and
    /// shows a pairing code. (mDNS is off in headless tests; a fresh
    /// joiner reaching the room exercises the advertised endpoint —
    /// `headless_promoted_host_pairs_and_admits_new_device`.)
    #[test]
    fn headless_two_device_room_member_promoted_and_advertises() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);

        let Device { core, events, .. } = host;
        drop(core);
        wait_closed(&events);

        member.wait(|s| s.room == RoomState::Reconnecting);
        member.clock.advance(Duration::from_secs(3));
        let hosted = member.wait(|s| s.room == RoomState::Hosting);
        assert!(hosted.notices.contains(&Notice::NowHosting));
        assert_eq!(hosted.roster.len(), 1);
        assert!(hosted.roster[0].is_host && hosted.roster[0].online);
        assert!(hosted.host_pairing_code.is_some());
        assert_eq!(hosted.active_room_name.as_deref(), Some("Desk"));
    }

    /// The promoted member keeps the layout history it synced as a
    /// member — revision and links unchanged — and `on_promoted`
    /// persisted it, so a restart restores it from `layouts.json`.
    #[test]
    fn headless_successor_keeps_layout_revision_and_writes_layouts_json() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let member = Device::spawn_with_displays("member", vec![monitor("m1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &member, false);

        let converged = host.wait(|s| s.layout.positions.len() == 2);
        let mut with_link = converged.layout.clone();
        with_link.links.push(link(
            1,
            host.id(),
            "h1",
            yoink_layout::Side::Right,
            member.id(),
            "m1",
            yoink_layout::Side::Left,
        ));
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: with_link,
        });
        host.wait(|s| s.layout.links.len() == 1);
        let synced = member.wait(|s| s.layout.links.len() == 1);
        let revision = synced.layout.revision;

        let Device { core, events, .. } = host;
        drop(core);
        wait_closed(&events);

        member.wait(|s| s.room == RoomState::Reconnecting);
        member.clock.advance(Duration::from_secs(3));
        let hosted = member.wait(|s| s.room == RoomState::Hosting);
        assert_eq!(hosted.layout.revision, revision);
        assert_eq!(hosted.layout.links[0].id, yoink_layout::LinkId(1));
        assert_eq!(hosted.layout.positions.len(), 2);

        // The member never wrote `layouts.json` before promoting, so a
        // restart restoring this layout proves `on_promoted` persisted.
        // A restored layout starts over at revision 1 (decision 1.5).
        let member = member.restart();
        member.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let restored = member.wait(|s| s.room == RoomState::Hosting && !s.layout.links.is_empty());
        assert_eq!(restored.layout.revision, 1);
        assert_eq!(restored.layout.links[0].id, yoink_layout::LinkId(1));
        assert_eq!(restored.layout.positions.len(), 2);
    }

    /// A promoted successor runs the full host duties: it pairs and
    /// admits a brand-new device with its own code and approval.
    #[test]
    fn headless_promoted_host_pairs_and_admits_new_device() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);

        let Device { core, events, .. } = host;
        drop(core);
        wait_closed(&events);
        member.wait(|s| s.room == RoomState::Reconnecting);
        member.clock.advance(Duration::from_secs(3));
        member.wait(|s| s.room == RoomState::Hosting);

        let newcomer = Device::spawn("newcomer");
        join_and_approve(&member, &newcomer, false);
        let hosted = member.wait(|s| s.roster.len() == 2 && s.roster.iter().all(|m| m.online));
        assert!(hosted.roster[0].is_host);
        let joined = newcomer.snap();
        assert_eq!(joined.room, RoomState::Joined);
        assert_eq!(joined.active_room_name.as_deref(), Some("Desk"));
        assert_eq!(joined.roster.len(), 2);
    }

    /// A promoted successor removes a member the same way the old
    /// host could: the member leaves with the notice.
    #[test]
    fn headless_promoted_host_removes_member() {
        let host = host();
        let first = Device::spawn("first");
        let second = Device::spawn("second");
        join_and_approve(&host, &first, false);
        join_and_approve(&host, &second, false);

        let Device { core, events, .. } = host;
        drop(core);
        wait_closed(&events);
        first.clock.advance(Duration::from_secs(3));
        first.wait(|s| s.room == RoomState::Hosting);
        second.clock.advance(Duration::from_secs(3));
        second.wait(|s| s.room == RoomState::Joined);

        first.send(Command::RemoveMember {
            device: second.id(),
        });
        let removed = second.wait(|s| s.room == RoomState::Idle);
        assert!(removed.notices.contains(&Notice::RemovedByHost));
        assert!(removed.roster.is_empty());
        let hosted = first.wait(|s| s.roster.len() == 1);
        assert_eq!(hosted.room, RoomState::Hosting);
    }

    /// Link loss is simulated with the test-only `SimulateLinkLoss`
    /// command: the member abruptly closes its control connection, as a
    /// dropped network would. Both engines see the connection die, the
    /// member's redialer reconnects, and the host lets the member back in
    /// because it is still on the roster (not remembered for rooms).
    #[test]
    fn headless_member_reconnects_after_link_loss_without_reapproval() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);
        drain(&host.events);

        member.send(Command::SimulateLinkLoss);
        let back = member.wait(|s| {
            s.notices.contains(&Notice::ConnectionLostReconnecting) && s.room == RoomState::Joined
        });
        assert_eq!(back.roster.len(), 2);
        let member_id = member.id();
        let (hosted, events) =
            host.wait_collect(|s| s.roster.len() == 2 && s.roster.iter().all(|m| m.online));
        assert!(hosted.roster.iter().any(|m| m.device_id == member_id));
        assert!(hosted.pending_joins.is_empty());
        assert!(!events.iter().any(is_join_requested), "{events:?}");
    }

    #[test]
    fn headless_remove_member_returns_member_to_idle_with_notice() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);

        host.send(Command::RemoveMember {
            device: member.id(),
        });
        let removed = member.wait(|s| s.room == RoomState::Idle);
        assert!(removed.notices.contains(&Notice::RemovedByHost));
        assert!(removed.roster.is_empty());
        let hosted = host.wait(|s| s.roster.len() == 1);
        assert_eq!(hosted.room, RoomState::Hosting);
        assert!(hosted.notices.is_empty());
    }

    #[test]
    fn headless_room_commands_rejected_when_not_idle() {
        let host = host();
        host.send(Command::CreateRoom {
            name: "Second".into(),
        });
        let refused = host.wait(|s| s.notices.contains(&Notice::AlreadyInRoom));
        assert_eq!(refused.room, RoomState::Hosting);
        assert_eq!(refused.active_room_name.as_deref(), Some("Desk"));

        let other = host_like("other");
        host.send(Command::JoinRoom {
            target: other.address(),
            code: Some(other.code()),
        });
        let refused = host.wait(|s| s.notices.len() == 2);
        assert_eq!(
            refused.notices,
            [Notice::AlreadyInRoom, Notice::AlreadyInRoom]
        );
        assert_eq!(refused.room, RoomState::Hosting);
    }

    /// Another host, with its own label.
    fn host_like(label: &str) -> Device {
        let device = Device::spawn(label);
        device.send(Command::CreateRoom { name: label.into() });
        device.wait(|s| s.room == RoomState::Hosting);
        device
    }

    #[test]
    fn headless_bind_failure_raises_network_unavailable_and_refuses_rooms() {
        let first = Device::spawn("port-owner");
        let port = first.snap().listen_port.unwrap();
        let dir = TestDir::new("port-clash");
        let mut cfg = config(&dir.app_paths());
        cfg.bind_addr = SocketAddr::from(([127, 0, 0, 1], port));
        let core = CoreHandle::spawn_with(cfg);
        let events = core.events();
        let start = core.snapshot();
        assert_eq!(start.listen_port, None);
        assert_eq!(start.notices, [Notice::NetworkUnavailable]);

        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let refused = wait_until(&core, &events, |s| s.notices.len() == 2);
        assert_eq!(refused.notices[1], Notice::NetworkUnavailable);
        assert_eq!(refused.room, RoomState::Idle);
    }

    /// A certificate no device here has.
    const FAKE_FP: CertFingerprint = CertFingerprint([0xab; 32]);

    /// The joiner lies about its certificate in every `JoinRequest`
    /// (test-only `TamperControl`, which rewrites the room machine's own
    /// outgoing message: the first `JoinRequest` is sent by the machine as
    /// soon as the link is up, so a separately injected one would only be
    /// ignored as a duplicate). The host must not prompt, store or relay
    /// the claimed certificate; it closes the link, so the joiner gives up.
    #[test]
    fn join_request_with_spoofed_cert_fp_is_dropped() {
        let host = host();
        let joiner = Device::spawn("joiner");
        let joiner_id = joiner.id();
        let joiner_fp = joiner.snap().this_device.fp_prefix.clone();
        joiner.send(Command::TamperControl {
            to: host.id(),
            fake_fp: FAKE_FP,
            persistent: true,
        });
        joiner.send(Command::JoinRoom {
            target: host.address(),
            code: Some(host.code()),
        });
        let dropped = joiner.wait(|s| {
            s.room == RoomState::Idle && s.notices.contains(&Notice::DisconnectedTimeout)
        });
        assert!(dropped.saved_rooms.is_empty());
        assert!(dropped.roster.is_empty());

        let (hosted, events) =
            host.wait_collect(|s| s.trusted_peers.iter().any(|p| p.device_id == joiner_id));
        assert!(!events.iter().any(is_join_requested), "{events:?}");
        assert!(hosted.pending_joins.is_empty());
        assert_eq!(hosted.roster.len(), 1);
        // The trust entry holds the certificate pairing proved.
        let entry = hosted
            .trusted_peers
            .iter()
            .find(|p| p.device_id == joiner_id)
            .unwrap();
        assert_eq!(entry.cert_fp.prefix_hex(), joiner_fp);
        assert!(!entry.remember_for_rooms);
        assert!(hosted.trusted_peers.iter().all(|p| p.cert_fp != FAKE_FP));
    }

    /// The host lies about its own certificate in a roster (test-only
    /// `TamperControl`). A member drops the `RosterSync` and closes the
    /// link, then rejoins and gets a truthful roster; a joiner drops the
    /// `Approved` and never saves the room.
    #[test]
    fn roster_from_host_with_wrong_host_fp_is_dropped() {
        let host = host();
        let host_fp = host.snap().this_device.fp_prefix.clone();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);

        // The next RosterSync to the member is tampered with.
        host.send(Command::TamperControl {
            to: member.id(),
            fake_fp: FAKE_FP,
            persistent: false,
        });
        let second = Device::spawn("second");
        join_and_approve(&host, &second, false);
        let healed = member.wait(|s| {
            s.notices.contains(&Notice::ConnectionLostReconnecting)
                && s.room == RoomState::Joined
                && s.roster.len() == 3
        });
        let host_entry = healed.roster.iter().find(|m| m.is_host).unwrap();
        assert_eq!(host_entry.cert_fp.prefix_hex(), host_fp);
        assert!(healed.roster.iter().all(|m| m.cert_fp != FAKE_FP));
        assert_eq!(healed.saved_rooms[0].host_cert_fp.prefix_hex(), host_fp);

        // Every Approved to a third joiner is tampered with.
        let third = Device::spawn("third");
        host.send(Command::TamperControl {
            to: third.id(),
            fake_fp: FAKE_FP,
            persistent: true,
        });
        third.send(Command::JoinRoom {
            target: host.address(),
            code: Some(host.code()),
        });
        let third_id = third.id();
        host.wait(|s| s.pending_joins.iter().any(|p| p.device_id == third_id));
        host.send(Command::AnswerJoinRequest {
            device: third_id,
            allow: true,
            remember: false,
        });
        let refused = third.wait(|s| {
            s.room == RoomState::Idle && s.notices.contains(&Notice::DisconnectedTimeout)
        });
        assert!(refused.saved_rooms.is_empty());
        assert!(refused.roster.is_empty());
    }

    /// Forgetting a device that is not in the room closes its link: here a
    /// joiner waiting for approval, whose request then disappears.
    #[test]
    fn remove_trusted_device_disconnects_a_waiting_joiner() {
        let host = host();
        let joiner = Device::spawn("joiner");
        let joiner_id = joiner.id();
        joiner.send(Command::JoinRoom {
            target: host.address(),
            code: Some(host.code()),
        });
        host.wait(|s| s.pending_joins.iter().any(|p| p.device_id == joiner_id));

        host.send(Command::RemoveTrustedDevice { device: joiner_id });
        let forgotten = host.wait(|s| s.pending_joins.is_empty() && s.trusted_peers.is_empty());
        assert_eq!(forgotten.roster.len(), 1);
        let gone = joiner.wait(|s| s.room == RoomState::Idle);
        assert!(gone.notices.contains(&Notice::DisconnectedTimeout));
    }

    // ----- layout sync (P2-T4c) -----

    /// A monitor with a made-up stable id at a test rect.
    fn monitor(id: &str, left: i32, top: i32, right: i32, bottom: i32) -> yoink_layout::Monitor {
        yoink_layout::Monitor {
            id: yoink_layout::MonitorId(id.to_owned()),
            rect: yoink_layout::PxRect {
                left,
                top,
                right,
                bottom,
            },
            scale_percent: 100,
            primary: false,
        }
    }

    /// A device hosting a room called "Desk", reporting `monitors`.
    fn host_with(monitors: Vec<yoink_layout::Monitor>) -> Device {
        let host = Device::spawn_with_displays("host", monitors);
        host.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        host.wait(|s| s.room == RoomState::Hosting);
        host
    }

    /// A both-ways link across the whole of two edges.
    fn link(
        id: u64,
        a_device: DeviceId,
        a_monitor: &str,
        a_side: yoink_layout::Side,
        b_device: DeviceId,
        b_monitor: &str,
        b_side: yoink_layout::Side,
    ) -> yoink_layout::Link {
        let edge = |device: DeviceId, monitor: &str, side| yoink_layout::EdgeRef {
            device: layout_device(device),
            monitor: yoink_layout::MonitorId(monitor.to_owned()),
            side,
            span: yoink_layout::Span::FULL,
        };
        yoink_layout::Link {
            id: yoink_layout::LinkId(id),
            a: edge(a_device, a_monitor, a_side),
            b: edge(b_device, b_monitor, b_side),
            direction: yoink_layout::Direction::Both,
        }
    }

    /// Every device shows the layout at `revision`, byte for byte.
    fn converge(devices: &[&Device], revision: u64) {
        for device in devices {
            device.wait(|s| s.layout.revision == revision);
        }
        let layout = devices[0].snap().layout.clone();
        for device in &devices[1..] {
            assert_eq!(device.snap().layout, layout, "the layouts diverged");
        }
    }

    /// The monitor set `device`'s roster entry for `peer` shows.
    fn reported_monitors(snapshot: &Snapshot, peer: DeviceId) -> Vec<String> {
        snapshot
            .roster
            .iter()
            .find(|m| m.device_id == peer)
            .map(|m| m.monitors.iter().map(|mon| mon.id.0.clone()).collect())
            .unwrap_or_default()
    }

    /// Spec accept: three members converge to the same revision while
    /// their display reports race each other.
    #[test]
    fn layout_sync_three_members_converge_same_revision() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let members: Vec<Device> = (0..3)
            .map(|n| {
                Device::spawn_with_displays(
                    &format!("member-{n}"),
                    vec![monitor(&format!("m{n}"), 0, 0, 1920, 1080)],
                )
            })
            .collect();
        for member in &members {
            join_and_approve(&host, member, false);
        }

        // The host placed itself and auto-placed each member on its
        // first report; every device adopts the same layout.
        let hosted = host.wait(|s| s.layout.positions.len() == 4);
        let revision = hosted.layout.revision;
        let all: Vec<&Device> = std::iter::once(&host).chain(members.iter()).collect();
        converge(&all, revision);

        // Concurrent display changes still converge: every member grows
        // a monitor and every device ends up seeing the same reports.
        for (n, member) in members.iter().enumerate() {
            member.displays().set_monitors(vec![
                monitor(&format!("m{n}"), 0, 0, 1920, 1080),
                monitor(&format!("m{n}b"), 1920, 0, 3840, 1080),
            ]);
        }
        let settled = |s: &Snapshot| {
            s.roster.len() == 4
                && s.roster
                    .iter()
                    .all(|m| m.monitors.len() == if m.is_host { 1 } else { 2 })
        };
        host.wait(|s| settled(s));
        for member in &members {
            member.wait(|s| settled(s));
        }
        // Reports are not layout writes: the revision is undisturbed.
        converge(&all, revision);
    }

    /// A member's report reaches the other members through the host's
    /// relay — the roster entry carries the display map's copy.
    #[test]
    fn display_report_relayed_to_other_members() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let a = Device::spawn_with_displays("a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 2560, 1440)]);
        join_and_approve(&host, &a, false);
        join_and_approve(&host, &b, false);

        b.wait(|s| reported_monitors(s, a.id()) == ["a1"]);
        a.wait(|s| reported_monitors(s, b.id()) == ["b1"]);
        // Both see the host's monitors too.
        b.wait(|s| reported_monitors(s, host.id()) == ["h1"]);
    }

    /// A monitor change on one member is reported to the host and
    /// relayed to every peer.
    #[test]
    fn display_change_on_member_reaches_host_and_peers() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let a = Device::spawn_with_displays("a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 2560, 1440)]);
        join_and_approve(&host, &a, false);
        join_and_approve(&host, &b, false);
        b.wait(|s| reported_monitors(s, a.id()) == ["a1"]);

        a.displays()
            .set_monitors(vec![monitor("a2", 0, 0, 2560, 1440)]);
        host.wait(|s| reported_monitors(s, a.id()) == ["a2"]);
        b.wait(|s| reported_monitors(s, a.id()) == ["a2"]);
    }

    /// A `ReplaceLayout` whose base revision is behind the current one
    /// is refused with a notice (decision 1.4).
    #[test]
    fn stale_base_revision_rejected_with_notice() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let me = layout_device(host.id());
        let base = host.wait(|s| s.layout.positions.contains_key(&me));
        let revision = base.layout.revision;

        // A legitimate write lands: the revision increments.
        let mut moved = base.layout.clone();
        moved.positions.get_mut(&me).unwrap().x = 42.0;
        host.send(Command::ReplaceLayout {
            base_revision: revision,
            layout: moved,
        });
        host.wait(|s| s.layout.revision == revision + 1);

        // Replaying the same base revision is stale and refused.
        let mut replay = base.layout.clone();
        replay.positions.get_mut(&me).unwrap().x = 99.0;
        host.send(Command::ReplaceLayout {
            base_revision: revision,
            layout: replay,
        });
        let refused = host.wait(|s| s.notices.contains(&Notice::LayoutUpdateRejected));
        assert_eq!(refused.layout.revision, revision + 1);
        assert_eq!(refused.layout.positions[&me].x, 42.0);
    }

    /// The host places a device whose first report arrives with no
    /// known position (auto-placement, decision 1.8).
    #[test]
    fn new_member_auto_placed_by_host() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let member = Device::spawn_with_displays("member", vec![monitor("m1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &member, false);

        let me = layout_device(member.id());
        let hosted = host.wait(|s| s.layout.positions.contains_key(&me));
        let placed = hosted.layout.positions[&me];
        // `suggest_position` lands right of the rightmost node.
        let host_x = hosted.layout.positions[&layout_device(host.id())].x;
        assert!(placed.x > host_x, "{placed:?}");

        // The member adopted the same placement through `LayoutSync`.
        let joined = member.wait(|s| s.layout.positions.contains_key(&me));
        assert_eq!(joined.layout, hosted.layout);
    }

    /// The host's Sync result: the member's `LayoutAck` completes the
    /// watch and the banner names the full count (§P3b-A).
    #[test]
    fn layout_sync_reports_member_confirmation() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let member = Device::spawn_with_displays("member", vec![monitor("m1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &member, false);
        let converged = host.wait(|s| s.layout.positions.len() == 2);

        let mut moved = converged.layout.clone();
        moved
            .positions
            .get_mut(&layout_device(host.id()))
            .unwrap()
            .x = 42.0;
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: moved,
        });

        let synced = host.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::LayoutSynced { confirmed, .. } if *confirmed == 1))
        });
        assert_eq!(synced.layout.revision, converged.layout.revision + 1);
        assert!(
            synced.notices.contains(&Notice::LayoutSynced {
                confirmed: 1,
                total: 1,
                unconfirmed: Vec::new()
            }),
            "{:?}",
            synced.notices
        );
    }

    /// A member whose app stalled — the link is up, the roster keeps it
    /// online, but it answers nothing — is named once the Sync watch
    /// deadline passes (§P3b-A).
    #[test]
    fn layout_sync_deadline_names_unconfirmed_member() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let a = Device::spawn_with_displays("a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &a, false);
        join_and_approve(&host, &b, false);
        host.wait(|s| s.roster.len() == 3);
        let converged = host.wait(|s| s.layout.positions.len() == 3);

        // b never sees the sync (and so never acks) but keeps its link:
        // the silence lands before the ReplaceLayout — the later
        // command's effect proves the order (commands run in order).
        host.send(Command::SilenceControlTo { to: b.id() });
        host.send(Command::SetCloseToTray(false));
        host.wait(|s| !s.settings.close_to_tray);

        let mut moved = converged.layout.clone();
        moved
            .positions
            .get_mut(&layout_device(host.id()))
            .unwrap()
            .x = 7.0;
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: moved,
        });
        host.wait(|s| s.layout.revision == converged.layout.revision + 1);
        host.clock.advance(Duration::from_secs(4));

        let done = host.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::LayoutSynced { .. }))
        });
        let notice = done
            .notices
            .iter()
            .find(|n| matches!(n, Notice::LayoutSynced { .. }))
            .unwrap();
        match notice {
            Notice::LayoutSynced {
                confirmed,
                total,
                unconfirmed,
            } => {
                assert_eq!((*confirmed, *total), (1, 2));
                let b_name = converged
                    .roster
                    .iter()
                    .find(|m| m.device_id == b.id())
                    .map(|m| m.name.clone())
                    .unwrap();
                assert_eq!(unconfirmed.as_slice(), &[b_name]);
            }
            _ => unreachable!(),
        }
    }

    /// A member that leaves mid-watch drops out of the count instead of
    /// stalling the report (§P3b-A).
    #[test]
    fn layout_sync_prunes_member_that_drops_mid_watch() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let a = Device::spawn_with_displays("a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &a, false);
        join_and_approve(&host, &b, false);
        host.wait(|s| s.roster.len() == 3);
        let converged = host.wait(|s| s.layout.positions.len() == 3);

        // b leaves without seeing the sync: silenced first (ordered by
        // the probe), so no stray ack can slip in before the roster
        // change prunes it.
        host.send(Command::SilenceControlTo { to: b.id() });
        host.send(Command::SetCloseToTray(false));
        host.wait(|s| !s.settings.close_to_tray);
        b.send(Command::LeaveRoom);
        host.wait(|s| s.roster.len() == 2);

        let mut moved = converged.layout.clone();
        moved
            .positions
            .get_mut(&layout_device(host.id()))
            .unwrap()
            .x = 7.0;
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: moved,
        });

        let done = host.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::LayoutSynced { .. }))
        });
        let notice = done
            .notices
            .iter()
            .find(|n| matches!(n, Notice::LayoutSynced { .. }))
            .unwrap();
        match notice {
            Notice::LayoutSynced {
                confirmed,
                total,
                unconfirmed,
            } => {
                assert_eq!((*confirmed, *total), (1, 1));
                assert!(unconfirmed.is_empty());
            }
            _ => unreachable!(),
        }
    }

    /// A member that confirmed and then left mid-watch counts on
    /// neither side of the report (§P3b-A).
    #[test]
    fn layout_sync_counts_only_still_online_confirmations() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let a = Device::spawn_with_displays("a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 1920, 1080)]);
        let c = Device::spawn_with_displays("c", vec![monitor("c1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &a, false);
        join_and_approve(&host, &b, false);
        join_and_approve(&host, &c, false);
        host.wait(|s| s.roster.len() == 4);
        let converged = host.wait(|s| s.layout.positions.len() == 4);

        // a and c never see the sync (silenced, ordered by the probe);
        // b sees it, acks and then leaves — it must drop out of both
        // counts when the deadline names the stragglers.
        host.send(Command::SilenceControlTo { to: a.id() });
        host.send(Command::SilenceControlTo { to: c.id() });
        host.send(Command::SetCloseToTray(false));
        host.wait(|s| !s.settings.close_to_tray);

        let mut moved = converged.layout.clone();
        moved
            .positions
            .get_mut(&layout_device(host.id()))
            .unwrap()
            .x = 7.0;
        let next_revision = converged.layout.revision + 1;
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: moved,
        });
        // Adopted on b means its ack is already in flight.
        b.wait(|s| s.layout.revision == next_revision);
        b.send(Command::LeaveRoom);
        host.wait(|s| s.roster.len() == 3);
        host.clock.advance(Duration::from_secs(4));

        let done = host.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::LayoutSynced { .. }))
        });
        let notice = done
            .notices
            .iter()
            .find(|n| matches!(n, Notice::LayoutSynced { .. }))
            .unwrap();
        match notice {
            Notice::LayoutSynced {
                confirmed,
                total,
                unconfirmed,
            } => {
                assert_eq!((*confirmed, *total), (0, 2));
                let mut names = unconfirmed.clone();
                names.sort();
                let mut expected_names: Vec<String> = converged
                    .roster
                    .iter()
                    .filter(|m| m.device_id == a.id() || m.device_id == c.id())
                    .map(|m| m.name.clone())
                    .collect();
                expected_names.sort();
                assert_eq!(names, expected_names);
            }
            _ => unreachable!(),
        }
    }

    /// Leaving the room (and so the Hosting role) ends the watch: no
    /// stale "didn't confirm" report lands afterwards (§P3b-A).
    #[test]
    fn layout_sync_watch_ends_when_the_room_closes() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let member = Device::spawn_with_displays("m", vec![monitor("m1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &member, false);
        host.wait(|s| s.roster.len() == 2);
        let converged = host.wait(|s| s.layout.positions.len() == 2);

        // The member never sees the sync, so the watch can only end by
        // the deadline or by the room closing.
        host.send(Command::SilenceControlTo { to: member.id() });
        host.send(Command::SetCloseToTray(false));
        host.wait(|s| !s.settings.close_to_tray);

        let mut moved = converged.layout.clone();
        moved
            .positions
            .get_mut(&layout_device(host.id()))
            .unwrap()
            .x = 7.0;
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: moved,
        });
        host.wait(|s| s.layout.revision == converged.layout.revision + 1);

        host.send(Command::LeaveRoom);
        host.wait(|s| s.room == RoomState::Idle);
        host.clock.advance(Duration::from_secs(4));
        // Let a real tick pass; if the watch had survived it would now
        // be past deadline and fire.
        std::thread::sleep(Duration::from_millis(1200));
        assert!(
            !host
                .snap()
                .notices
                .iter()
                .any(|n| matches!(n, Notice::LayoutSynced { .. }))
        );
    }

    /// Hosting alone: the Sync applies locally and the report says so
    /// (§P3b-A).
    #[test]
    fn layout_sync_alone_reports_zero_members() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let base = host.wait(|s| !s.layout.positions.is_empty());
        let mut moved = base.layout.clone();
        moved
            .positions
            .get_mut(&layout_device(host.id()))
            .unwrap()
            .x = 3.0;
        host.send(Command::ReplaceLayout {
            base_revision: base.layout.revision,
            layout: moved,
        });
        let done = host.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::LayoutSynced { .. }))
        });
        assert!(
            done.notices.contains(&Notice::LayoutSynced {
                confirmed: 0,
                total: 0,
                unconfirmed: Vec::new()
            }),
            "{:?}",
            done.notices
        );
    }

    /// The host's layout comes back from `layouts.json` after a
    /// restart (decision 1.5).
    #[test]
    fn layout_survives_host_restart_via_layouts_json() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        // A 1.1 member gets no succession record, so a restarted host
        // means reconnect-then-Idle rather than a takeover (ADR 0009).
        let member = Device::spawn_with_displays("member", vec![monitor("m1", 0, 0, 1920, 1080)]);
        member.send(Command::SetCapabilities(Capabilities::LAYOUT));
        join_and_approve(&host, &member, false);

        // The host writes a link; the change persists.
        let converged = host.wait(|s| s.layout.positions.len() == 2);
        let mut with_link = converged.layout.clone();
        with_link.links.push(link(
            1,
            host.id(),
            "h1",
            yoink_layout::Side::Right,
            member.id(),
            "m1",
            yoink_layout::Side::Left,
        ));
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: with_link,
        });
        host.wait(|s| s.layout.links.len() == 1);
        member.wait(|s| s.layout.links.len() == 1);

        // The member loses the old host and times back out to Idle.
        let host = host.restart();
        member.wait(|s| s.room == RoomState::Reconnecting);
        member.clock.advance(Duration::from_secs(31));
        member.wait(|s| s.room == RoomState::Idle);

        // A new room on the same data restores the stored layout at
        // revision 1 (decision 1.5).
        host.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let restored = host.wait(|s| s.room == RoomState::Hosting && !s.layout.links.is_empty());
        assert_eq!(restored.layout.revision, 1);
        assert_eq!(restored.layout.links[0].id, yoink_layout::LinkId(1));
        assert_eq!(restored.layout.positions.len(), 2);

        // A rejoining member converges on the restored layout.
        join_and_approve(&host, &member, false);
        let seen = member.wait(|s| s.layout.links.len() == 1);
        assert_eq!(seen.layout.links[0].id, yoink_layout::LinkId(1));
    }

    /// A link whose monitor disappears is flagged broken and kept; it
    /// heals when the monitor returns (spec edge case).
    #[test]
    fn monitor_removed_flags_broken_restores_on_return() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let a = Device::spawn_with_displays("a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 2560, 1440)]);
        join_and_approve(&host, &a, false);
        join_and_approve(&host, &b, false);

        // The host links its right edge to a's left edge.
        let converged = host.wait(|s| s.layout.positions.len() == 3);
        let mut linked = converged.layout.clone();
        linked.links.push(link(
            1,
            host.id(),
            "h1",
            yoink_layout::Side::Right,
            a.id(),
            "a1",
            yoink_layout::Side::Left,
        ));
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: linked,
        });
        host.wait(|s| s.layout.links.len() == 1 && s.broken_links.is_empty());
        b.wait(|s| s.layout.links.len() == 1 && s.broken_links.is_empty());

        // a's monitor is unplugged: the link is kept but flagged.
        a.displays().set_monitors(Vec::new());
        let broken = host.wait(|s| s.broken_links == [yoink_layout::LinkId(1)]);
        assert_eq!(broken.layout.links.len(), 1);
        b.wait(|s| s.broken_links == [yoink_layout::LinkId(1)]);

        // The same monitor id returning heals the link.
        a.displays()
            .set_monitors(vec![monitor("a1", 0, 0, 1920, 1080)]);
        host.wait(|s| s.broken_links.is_empty());
        b.wait(|s| s.broken_links.is_empty());
        assert_eq!(host.snap().layout.links.len(), 1);
    }

    /// A member removed and re-admitted gets the catch-up again: its
    /// display map ends up level with the room's, not just with
    /// whatever reports happen to land after it rejoins.
    #[test]
    fn readmitted_member_gets_display_catchup() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let a = Device::spawn_with_displays("a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 2560, 1440)]);
        join_and_approve(&host, &a, false);
        join_and_approve(&host, &b, false);
        b.wait(|s| reported_monitors(s, a.id()) == ["a1"]);

        // Remove b; while it is gone a grows a second monitor.
        host.send(Command::RemoveMember { device: b.id() });
        host.wait(|s| s.roster.len() == 2);
        b.wait(|s| s.room == RoomState::Idle);
        a.displays().set_monitors(vec![
            monitor("a1", 0, 0, 1920, 1080),
            monitor("a2", 1920, 0, 3840, 1080),
        ]);
        host.wait(|s| reported_monitors(s, a.id()) == ["a1", "a2"]);

        // Re-admission replays the layout and every stored report.
        join_and_approve(&host, &b, false);
        b.wait(|s| {
            reported_monitors(s, a.id()) == ["a1", "a2"]
                && reported_monitors(s, host.id()) == ["h1"]
        });
        assert_eq!(b.snap().layout, host.snap().layout);
    }

    /// REPRO: a member leaves and rejoins the same room — the catch-up
    /// must restore the host's monitors in its display map so links
    /// resolve again (alpha run: DELTAX saw a broken link + refusals).
    #[test]
    fn rejoined_member_gets_display_catchup() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let b = Device::spawn_with_displays("b", vec![monitor("b1", 0, 0, 2560, 1440)]);
        join_and_approve(&host, &b, true);
        b.wait(|s| reported_monitors(s, host.id()) == ["h1"]);

        // Link the two so the refusal path needs the host's monitor.
        let converged = host.wait(|s| s.layout.positions.len() == 2);
        let mut linked = converged.layout.clone();
        linked.links.push(link(
            1,
            host.id(),
            "h1",
            yoink_layout::Side::Right,
            b.id(),
            "b1",
            yoink_layout::Side::Left,
        ));
        host.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: linked,
        });
        host.wait(|s| s.layout.links.len() == 1);
        b.wait(|s| s.layout.links.len() == 1 && s.broken_links.is_empty());

        // b leaves and rejoins: its display map must be level again.
        // (Remembered, so it is let back in without a prompt.)
        b.send(Command::LeaveRoom);
        b.wait(|s| s.room == RoomState::Idle);
        host.wait(|s| s.roster.iter().all(|m| m.device_id != b.id() || !m.online));
        drain(&b.events);
        b.send(Command::JoinRoom {
            target: host.address(),
            code: Some(host.code()),
        });
        b.wait(|s| s.room == RoomState::Joined);
        b.wait(|s| reported_monitors(s, host.id()) == ["h1"]);
        // The link returns via LayoutSync and re-validates once the host's
        // display report lands — both arrive after the roster update.
        b.wait(|s| s.layout.links.len() == 1 && s.broken_links.is_empty());
    }

    // ----- engine handlers driven directly -----

    /// An engine loaded on the calling thread instead of its own, so a
    /// test can feed it network events in an exact order. Must be called
    /// (and the engine dropped) inside a Tokio runtime context.
    fn local_engine(dir: &TestDir) -> super::Engine {
        let (events, _) = async_channel::bounded(crate::contract::EVENT_QUEUE_CAPACITY);
        let published = Arc::new(std::sync::RwLock::new(Arc::new(Snapshot::placeholder())));
        super::Engine::load(config(&dir.app_paths()), events, published)
    }

    /// The room the engine hosts.
    fn hosted_room(engine: &super::Engine) -> RoomId {
        assert_eq!(engine.room_state(), RoomState::Hosting);
        engine
            .room
            .as_ref()
            .and_then(crate::room::RoomMachine::room_id)
            .unwrap()
    }

    /// What `host_pairing` does when a joiner proves the code: it pins
    /// the joiner at once and reports `Paired` for the room it served.
    fn finish_pairing(engine: &mut super::Engine, room_id: RoomId, joiner: &TrustedPeer) {
        engine.pairings_in_flight += 1;
        engine.pins.insert(joiner.cert_fp);
        engine.on_net(super::NetEvent::Paired {
            room_id,
            device_id: joiner.device_id,
            cert_fp: joiner.cert_fp,
            name: joiner.name.clone(),
        });
    }

    fn is_trusted(engine: &super::Engine, joiner: &TrustedPeer) -> bool {
        engine
            .trust
            .as_ref()
            .and_then(|trust| trust.get(&joiner.device_id))
            .is_some()
    }

    fn local_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn pairing_finished_while_hosting_trusts_and_pins_the_joiner() {
        let dir = TestDir::new("paired-hosting");
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut engine = local_engine(&dir);
        engine.create_room("Desk");
        let room_id = hosted_room(&engine);
        let joiner = trusted(7);

        finish_pairing(&mut engine, room_id, &joiner);

        assert!(is_trusted(&engine, &joiner));
        assert!(engine.pins.contains(&joiner.cert_fp));
        assert_eq!(engine.pairings_in_flight, 0);
    }

    /// The host left while a joiner was still pairing: the joiner was
    /// never admitted, so it must not end up trusted or pinned.
    #[test]
    fn pairing_finished_after_host_left_does_not_trust_the_joiner() {
        let dir = TestDir::new("paired-after-leave");
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut engine = local_engine(&dir);
        engine.create_room("Desk");
        let room_id = hosted_room(&engine);
        engine.leave_room();
        assert_eq!(engine.room_state(), RoomState::Idle);
        let joiner = trusted(7);

        finish_pairing(&mut engine, room_id, &joiner);

        assert!(!is_trusted(&engine, &joiner));
        assert!(!engine.pins.contains(&joiner.cert_fp));
        assert!(!engine.unsaved_pins.contains(&joiner.cert_fp));
        assert_eq!(engine.pairings_in_flight, 0);
    }

    /// The host closed the room and opened a new one while a joiner was
    /// pairing with the old one's code.
    #[test]
    fn pairing_for_a_previous_room_does_not_trust_the_joiner() {
        let dir = TestDir::new("paired-old-room");
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut engine = local_engine(&dir);
        engine.create_room("Desk");
        let old_room = hosted_room(&engine);
        engine.leave_room();
        engine.create_room("Desk");
        assert_ne!(hosted_room(&engine), old_room);
        let joiner = trusted(7);

        finish_pairing(&mut engine, old_room, &joiner);

        assert!(!is_trusted(&engine, &joiner));
        assert!(!engine.pins.contains(&joiner.cert_fp));
    }

    /// The host's writer queue to a member is full when the next roster
    /// change is sent: the link is closed instead of the message being
    /// dropped, and the member reconnects and catches up on the roster
    /// it would otherwise never have seen.
    #[test]
    fn control_queue_overflow_closes_the_link_and_member_catches_up() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);

        host.send(Command::JamControlQueue { to: member.id() });
        // Commands run in order: once this lands the queue is jammed.
        host.send(Command::SetCloseToTray(false));
        host.wait(|s| !s.settings.close_to_tray);

        let late = Device::spawn("late");
        join_and_approve(&host, &late, false);

        let caught_up = member.wait(|s| {
            s.notices.contains(&Notice::ConnectionLostReconnecting)
                && s.room == RoomState::Joined
                && s.roster.len() == 3
        });
        assert!(caught_up.roster.iter().any(|m| m.device_id == late.id()));
        host.wait(|s| s.roster.len() == 3 && s.roster.iter().all(|m| m.online));
    }

    /// A 1.1 member (layout only) in a room with 1.2 members never gets a
    /// host migration message: a real 1.1 build would fail to decode it
    /// and drop the link, which the stand-in mimics (see
    /// `Command::SetCapabilities`), so any such message would show up as
    /// a lost connection.
    #[test]
    fn headless_old_member_never_receives_migration_variants() {
        let host = host();
        let old = Device::spawn_with_caps("old", Capabilities::LAYOUT);
        join_and_approve(&host, &old, false);
        let newer = Device::spawn("newer");
        join_and_approve(&host, &newer, false);
        // A member leaves and another joins: two more roster changes,
        // each followed by a record for the 1.2 members.
        newer.send(Command::LeaveRoom);
        newer.wait(|s| s.room == RoomState::Idle);
        old.wait(|s| s.roster.len() == 2);
        // The host may tell its members before its own snapshot says so.
        host.wait(|s| s.roster.len() == 2);
        let late = Device::spawn("late");
        join_and_approve(&host, &late, false);
        let late_id = late.id();
        let seen = old.wait(|s| s.roster.iter().any(|m| m.device_id == late_id));
        assert_eq!(seen.room, RoomState::Joined);
        assert!(
            !seen.notices.contains(&Notice::ConnectionLostReconnecting),
            "{:?}",
            seen.notices
        );
        assert!(
            !late
                .snap()
                .notices
                .contains(&Notice::ConnectionLostReconnecting)
        );
        let hosted = host.wait(|s| s.roster.len() == 3 && s.roster.iter().all(|m| m.online));
        assert!(hosted.roster.iter().any(|m| m.device_id == old.id()));
    }

    /// Opens a real control session from `a` to `b` on loopback and
    /// returns the capabilities each side's `ControlUp` reports.
    async fn control_up_caps(
        a: &super::Engine,
        b: &super::Engine,
        b_events: &mut tokio::sync::mpsc::Receiver<super::NetEvent>,
    ) -> (Capabilities, Capabilities) {
        use tokio::sync::mpsc;
        use yoink_net::Alpn;
        use yoink_net::connector::Direction;

        let b_fp = b.identity.as_ref().unwrap().cert_fingerprint();
        let b_addr = SocketAddr::from(([127, 0, 0, 1], b.listen_port.unwrap()));
        let endpoint = a.endpoint.clone().unwrap();
        let conn = endpoint
            .dial(b_addr, Alpn::Yoink, Some(b_fp))
            .await
            .unwrap();
        let incoming = loop {
            if let Some(super::NetEvent::Incoming(conn)) = b_events.recv().await {
                break conn;
            }
        };
        let (a_tx, mut a_rx) = mpsc::channel(8);
        let (b_tx, mut b_rx) = mpsc::channel(8);
        let (_a_writer, a_outbox) = mpsc::channel(1);
        let (_b_writer, b_outbox) = mpsc::channel(1);
        let a_hello = a.local_hello().unwrap();
        let b_hello = b.local_hello().unwrap();
        tokio::spawn(super::net::control_session(
            conn,
            Direction::Outgoing,
            a_hello,
            a_tx,
            a_outbox,
        ));
        tokio::spawn(super::net::control_session(
            incoming,
            Direction::Incoming,
            b_hello,
            b_tx,
            b_outbox,
        ));
        let up = |event: Option<super::NetEvent>| match event {
            Some(super::NetEvent::ControlUp { capabilities, .. }) => capabilities,
            Some(_) => panic!("expected ControlUp"),
            None => panic!("session ended first"),
        };
        (up(a_rx.recv().await), up(b_rx.recv().await))
    }

    /// The capabilities a `ControlUp` carries are the ones both `Hello`s
    /// advertised, whichever side dialed.
    #[test]
    fn control_up_carries_negotiated_capabilities() {
        let (dir_a, dir_b) = (TestDir::new("caps-a"), TestDir::new("caps-b"));
        let runtime = local_runtime();
        let _context = runtime.enter();
        let a = local_engine(&dir_a);
        let mut b = local_engine(&dir_b);
        let mut b_events = b.net_rx.take().unwrap();
        a.pins
            .insert(b.identity.as_ref().unwrap().cert_fingerprint());
        b.pins
            .insert(a.identity.as_ref().unwrap().cert_fingerprint());

        // This build advertises both flags.
        let full = super::LOCAL_CAPABILITIES;
        assert_eq!(a.local_caps, full);
        assert!(full.contains(Capabilities::LAYOUT));
        assert!(full.contains(Capabilities::MIGRATION));
        for (b_caps, shared) in [
            (full, full),
            (Capabilities::LAYOUT, Capabilities::LAYOUT),
            (Capabilities(u64::MAX), full),
            (Capabilities::default(), Capabilities::default()),
        ] {
            b.local_caps = b_caps;
            let got = runtime.block_on(async {
                tokio::time::timeout(HANG_GUARD, control_up_caps(&a, &b, &mut b_events))
                    .await
                    .expect("no ControlUp in time")
            });
            assert_eq!(got, (shared, shared), "peer advertising {b_caps:?}");
        }
    }

    // ----- input channel plumbing (phase-3 §1.1, §1.7) -----

    use yoink_proto::{EnterAnswer, InputMessage, MotionDatagram};

    /// Makes `engine` advertise `Capabilities::INPUT`: until the control
    /// machine lands (T4b), `LOCAL_CAPABILITIES` does not, and the
    /// transport refuses to open or accept input channels without it.
    fn with_input_caps(engine: &mut super::Engine) {
        engine.local_caps = Capabilities(engine.local_caps.0 | Capabilities::INPUT.0);
    }

    /// Dials `b` from `a` over real loopback QUIC and brings up both
    /// sides' input plumbing — `input_opener` on `a`'s connection,
    /// `input_acceptor` and `motion_reader` on `b`'s, as the engine's
    /// `ControlUp` wiring spawns them. Returns both sides' event
    /// receivers and connections; each side's first event is `InputUp`.
    /// `b_events` is `b`'s engine `net_rx`, drained here only for the
    /// `Incoming` the accept loop reports.
    async fn input_channel_pair(
        a: &super::Engine,
        b: &super::Engine,
        session: u32,
        b_events: &mut tokio::sync::mpsc::Receiver<super::NetEvent>,
    ) -> (
        tokio::sync::mpsc::Receiver<super::NetEvent>,
        tokio::sync::mpsc::Receiver<super::NetEvent>,
        yoink_net::endpoint::PeerConnection,
        yoink_net::endpoint::PeerConnection,
    ) {
        use tokio::sync::mpsc;
        use yoink_net::Alpn;

        let b_fp = b.identity.as_ref().unwrap().cert_fingerprint();
        let b_addr = SocketAddr::from(([127, 0, 0, 1], b.listen_port.unwrap()));
        let conn = a
            .endpoint
            .clone()
            .unwrap()
            .dial(b_addr, Alpn::Yoink, Some(b_fp))
            .await
            .unwrap();
        let incoming = loop {
            match b_events.recv().await {
                Some(super::NetEvent::Incoming(conn)) => break conn,
                Some(_) => continue,
                None => panic!("b's engine stopped"),
            }
        };
        let (a_tx, a_rx) = mpsc::channel(16);
        let (b_tx, b_rx) = mpsc::channel(16);
        tokio::spawn(super::net::input_opener(
            conn.clone(),
            a.local_hello().unwrap(),
            session,
            Arc::clone(&a.clock),
            a_tx,
        ));
        tokio::spawn(super::net::channel_acceptor(
            incoming.clone(),
            b.local_hello().unwrap(),
            b_tx.clone(),
        ));
        tokio::spawn(super::net::motion_reader(incoming.clone(), b_tx));
        (a_rx, b_rx, conn, incoming)
    }

    /// The next [`NetEvent::InputUp`]'s peer, `stable_id` and handles;
    /// other events (a `ControlUp` sharing the channel, say) are
    /// skipped. The returned [`InputSession`] must be held: dropping
    /// it ends the session.
    async fn input_up(
        rx: &mut tokio::sync::mpsc::Receiver<super::NetEvent>,
    ) -> (DeviceId, usize, super::net::InputSession) {
        loop {
            match rx.recv().await {
                Some(super::NetEvent::InputUp {
                    peer,
                    stable_id,
                    input,
                }) => return (peer, stable_id, input),
                Some(_) => continue,
                None => panic!("channel closed without InputUp"),
            }
        }
    }

    /// The next [`NetEvent::Input`]'s peer, `stable_id` and message;
    /// other events are skipped.
    async fn input_msg(
        rx: &mut tokio::sync::mpsc::Receiver<super::NetEvent>,
    ) -> (DeviceId, usize, InputMessage) {
        loop {
            match rx.recv().await {
                Some(super::NetEvent::Input {
                    peer,
                    stable_id,
                    msg,
                    ..
                }) => return (peer, stable_id, msg),
                Some(_) => continue,
                None => panic!("channel closed without Input"),
            }
        }
    }

    /// Skips non-matching events until a [`NetEvent::InputDown`]
    /// arrives; returns the `stable_id` and session tag it carried.
    async fn input_down(
        rx: &mut tokio::sync::mpsc::Receiver<super::NetEvent>,
    ) -> (usize, Option<u32>) {
        loop {
            match rx.recv().await {
                Some(super::NetEvent::InputDown { conn, session, .. }) => {
                    return (conn.stable_id(), session);
                }
                Some(_) => continue,
                None => panic!("channel closed without InputDown"),
            }
        }
    }

    /// Skips non-matching events until a [`NetEvent::Motion`] arrives.
    async fn motion_msg(
        rx: &mut tokio::sync::mpsc::Receiver<super::NetEvent>,
    ) -> (DeviceId, usize, MotionDatagram) {
        loop {
            match rx.recv().await {
                Some(super::NetEvent::Motion {
                    peer,
                    stable_id,
                    datagram,
                }) => return (peer, stable_id, datagram),
                Some(_) => continue,
                None => panic!("channel ended before a Motion arrived"),
            }
        }
    }

    /// Both sides of a fresh input channel report `InputUp` naming the
    /// peer and the connection's `stable_id` (phase-3 §1.7: the engine
    /// matches them to the canonical link).
    #[test]
    fn input_up_carries_peer_and_stable_id() {
        let (dir_a, dir_b) = (TestDir::new("inup-a"), TestDir::new("inup-b"));
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut a = local_engine(&dir_a);
        let mut b = local_engine(&dir_b);
        with_input_caps(&mut a);
        with_input_caps(&mut b);
        let mut b_events = b.net_rx.take().unwrap();
        a.pins
            .insert(b.identity.as_ref().unwrap().cert_fingerprint());
        b.pins
            .insert(a.identity.as_ref().unwrap().cert_fingerprint());
        let a_id = a.identity.as_ref().unwrap().device_id();
        let b_id = b.identity.as_ref().unwrap().device_id();

        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, async {
                let (mut a_rx, mut b_rx, a_conn, b_conn) =
                    input_channel_pair(&a, &b, 7, &mut b_events).await;
                let (a_peer, a_stable, _a_input) = input_up(&mut a_rx).await;
                let (b_peer, b_stable, _b_input) = input_up(&mut b_rx).await;
                assert_eq!(a_peer, b_id);
                assert_eq!(b_peer, a_id);
                assert_eq!(a_stable, a_conn.stable_id());
                assert_eq!(b_stable, b_conn.stable_id());
            })
            .await
            .expect("no InputUp in time")
        });
    }

    /// An `InputMessage` queued on one side's session handle arrives as
    /// `NetEvent::Input` on the other, tagged with peer and `stable_id`,
    /// in both directions.
    #[test]
    fn input_message_roundtrips_both_directions() {
        let (dir_a, dir_b) = (TestDir::new("inmsg-a"), TestDir::new("inmsg-b"));
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut a = local_engine(&dir_a);
        let mut b = local_engine(&dir_b);
        with_input_caps(&mut a);
        with_input_caps(&mut b);
        let mut b_events = b.net_rx.take().unwrap();
        a.pins
            .insert(b.identity.as_ref().unwrap().cert_fingerprint());
        b.pins
            .insert(a.identity.as_ref().unwrap().cert_fingerprint());
        let a_id = a.identity.as_ref().unwrap().device_id();
        let b_id = b.identity.as_ref().unwrap().device_id();

        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, async {
                let (mut a_rx, mut b_rx, _a_conn, b_conn) =
                    input_channel_pair(&a, &b, 7, &mut b_events).await;
                let (_, _, a_input) = input_up(&mut a_rx).await;
                let (_, _, b_input) = input_up(&mut b_rx).await;

                a_input
                    .writer
                    .try_send(InputMessage::Leave { session: 7 })
                    .unwrap();
                let (peer, stable_id, msg) = input_msg(&mut b_rx).await;
                assert_eq!((peer, stable_id), (a_id, b_conn.stable_id()));
                assert_eq!(msg, InputMessage::Leave { session: 7 });

                b_input
                    .writer
                    .try_send(InputMessage::EnterAnswer {
                        session: 7,
                        answer: EnterAnswer::Granted,
                    })
                    .unwrap();
                let (peer, _stable_id, msg) = input_msg(&mut a_rx).await;
                assert_eq!(peer, b_id);
                assert_eq!(
                    msg,
                    InputMessage::EnterAnswer {
                        session: 7,
                        answer: EnterAnswer::Granted
                    }
                );
            })
            .await
            .expect("no Input in time")
        });
    }

    /// The controller side's writer pings on the `SESSION_PING` cadence
    /// (phase-3 §1.7), each tagged with the session's u32 and an
    /// increasing `seq`; the acceptor's writer does not ping.
    #[test]
    fn input_pings_carry_the_session_tag() {
        let (dir_a, dir_b) = (TestDir::new("inping-a"), TestDir::new("inping-b"));
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut a = local_engine(&dir_a);
        let mut b = local_engine(&dir_b);
        with_input_caps(&mut a);
        with_input_caps(&mut b);
        let mut b_events = b.net_rx.take().unwrap();
        a.pins
            .insert(b.identity.as_ref().unwrap().cert_fingerprint());
        b.pins
            .insert(a.identity.as_ref().unwrap().cert_fingerprint());

        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, async {
                let (mut a_rx, mut b_rx, _a_conn, _b_conn) =
                    input_channel_pair(&a, &b, 7, &mut b_events).await;
                // The handles keep the session alive: dropping an
                // `InputSession` ends it (the writer finishes the
                // stream and the peer sees `InputDown`).
                let (_peer, _sid, _a_input) = input_up(&mut a_rx).await;
                let (_peer, _sid, _b_input) = input_up(&mut b_rx).await;

                let mut seqs = Vec::new();
                while seqs.len() < 2 {
                    match b_rx.recv().await {
                        Some(super::NetEvent::Input {
                            msg: InputMessage::Ping { session, seq, .. },
                            ..
                        }) => {
                            assert_eq!(session, 7);
                            seqs.push(seq);
                        }
                        Some(_) => continue,
                        None => panic!("channel ended before the pings"),
                    }
                }
                assert!(seqs[0] < seqs[1], "ping seqs should increase: {seqs:?}");

                // The acceptor side never pings: nothing arrives on a's
                // channel within a full ping interval.
                let quiet = tokio::time::timeout(Duration::from_millis(700), a_rx.recv()).await;
                assert!(quiet.is_err(), "unexpected acceptor traffic");
            })
            .await
            .expect("no Pings in time")
        });
    }

    /// The control machine owns the `Ping`/`Pong` liveness exchange
    /// (phase-3 §1.7): a `Ping` fed through `on_net` that names no live
    /// session — b never granted an `Enter`, so session 7 is not the
    /// live leg — is dropped untouched (I8): no `Pong` rides back.
    #[test]
    fn input_ping_for_a_dead_session_is_dropped() {
        use yoink_net::Alpn;

        let (dir_a, dir_b) = (TestDir::new("inpong-a"), TestDir::new("inpong-b"));
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut a = local_engine(&dir_a);
        let mut b = local_engine(&dir_b);
        with_input_caps(&mut a);
        with_input_caps(&mut b);
        let mut b_events = b.net_rx.take().unwrap();
        a.pins
            .insert(b.identity.as_ref().unwrap().cert_fingerprint());
        b.pins
            .insert(a.identity.as_ref().unwrap().cert_fingerprint());

        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, async {
                // A real canonical link + control channel on both ends:
                // the control stream is consumed before any input
                // accept runs, so no accept_bi can cross-wire it.
                let b_fp = b.identity.as_ref().unwrap().cert_fingerprint();
                let b_addr = SocketAddr::from(([127, 0, 0, 1], b.listen_port.unwrap()));
                let conn = a
                    .endpoint
                    .clone()
                    .unwrap()
                    .dial(b_addr, Alpn::Yoink, Some(b_fp))
                    .await
                    .unwrap();
                let incoming = loop {
                    match b_events.recv().await {
                        Some(super::NetEvent::Incoming(conn)) => break conn,
                        Some(_) => continue,
                        None => panic!("b's engine stopped"),
                    }
                };
                let (a_tx, mut a_rx) = tokio::sync::mpsc::channel(16);
                let (b_tx, mut b_rx) = tokio::sync::mpsc::channel(16);
                let (_a_writer, a_outbox) = tokio::sync::mpsc::channel(1);
                use yoink_net::connector::Direction;
                tokio::spawn(super::net::control_session(
                    conn.clone(),
                    Direction::Outgoing,
                    a.local_hello().unwrap(),
                    a_tx.clone(),
                    a_outbox,
                ));
                // Adopting the link spawns b's control session, which
                // accepts the stream a just opened.
                b.on_net(super::NetEvent::Incoming(incoming.clone()));
                tokio::spawn(super::net::input_opener(
                    conn,
                    a.local_hello().unwrap(),
                    7,
                    Arc::clone(&a.clock),
                    a_tx,
                ));
                tokio::spawn(super::net::channel_acceptor(
                    incoming,
                    b.local_hello().unwrap(),
                    b_tx,
                ));

                // The opener's InputUp is only a signal here, but its
                // handle must live — dropping it ends a's session
                // before its writer can ping. The accepted handle is
                // what b's engine stores.
                let (_peer, _sid, _a_input) = input_up(&mut a_rx).await;
                let (peer, stable_id, input) = input_up(&mut b_rx).await;
                b.on_net(super::NetEvent::InputUp {
                    peer,
                    stable_id,
                    input,
                });

                // A Ping arrives from the writer's cadence; feeding it
                // through `on_net` must not echo: 7 is not the live leg.
                let ping = loop {
                    match b_rx.recv().await {
                        Some(
                            event @ super::NetEvent::Input {
                                msg: InputMessage::Ping { .. },
                                ..
                            },
                        ) => break event,
                        Some(_) => continue,
                        None => panic!("channel ended before a Ping"),
                    }
                };
                b.on_net(ping);

                // No `Pong` — a full ping interval stays quiet.
                let quiet = tokio::time::timeout(Duration::from_millis(700), a_rx.recv()).await;
                assert!(quiet.is_err(), "a dead session's Ping was echoed");
            })
            .await
            .expect("no Ping in time")
        });
    }

    /// A cursor position queued on the session's motion slot reaches
    /// the peer's `motion_reader` as `NetEvent::Motion`; the `watch`
    /// slot coalesces a burst to the newest position (phase-3 §1.7).
    #[test]
    fn motion_datagram_latest_wins_reaches_peer() {
        let (dir_a, dir_b) = (TestDir::new("inmot-a"), TestDir::new("inmot-b"));
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut a = local_engine(&dir_a);
        let mut b = local_engine(&dir_b);
        with_input_caps(&mut a);
        with_input_caps(&mut b);
        let mut b_events = b.net_rx.take().unwrap();
        a.pins
            .insert(b.identity.as_ref().unwrap().cert_fingerprint());
        b.pins
            .insert(a.identity.as_ref().unwrap().cert_fingerprint());
        let a_id = a.identity.as_ref().unwrap().device_id();

        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, async {
                let (mut a_rx, mut b_rx, _a_conn, b_conn) =
                    input_channel_pair(&a, &b, 7, &mut b_events).await;
                let (_, _, a_input) = input_up(&mut a_rx).await;
                let (_, _, _b_input) = input_up(&mut b_rx).await;

                // A burst of five writes coalesces to the last one
                // before the flusher's first paced send.
                for seq in 1..=5 {
                    a_input.motion.send_replace(MotionDatagram::new(
                        7,
                        seq,
                        seq as i32 * 10,
                        -(seq as i32),
                    ));
                }
                let (peer, stable_id, datagram) = motion_msg(&mut b_rx).await;
                assert_eq!((peer, stable_id), (a_id, b_conn.stable_id()));
                assert_eq!(datagram.session, 7);
                // Whatever the flush cut, the tail of the burst is the
                // newest position and reaches the peer.
                let mut last = datagram;
                while let Ok(super::NetEvent::Motion { datagram, .. }) = b_rx.try_recv() {
                    last = datagram;
                }
                assert_eq!(last.seq, 5);
                assert_eq!((last.x, last.y), (50, -5));

                // A single write then arrives on its own.
                a_input
                    .motion
                    .send_replace(MotionDatagram::new(7, 6, 60, -6));
                let (_, _, single) = motion_msg(&mut b_rx).await;
                assert_eq!(single.seq, 6);
                assert_eq!((single.x, single.y), (60, -6));
            })
            .await
            .expect("no Motion in time")
        });
    }

    /// Closing the connection reports `InputDown` exactly once on each
    /// side — the acceptor's copy carries the last session the channel
    /// saw (the writer's pings tagged it).
    #[test]
    fn input_down_fires_once_on_connection_close() {
        let (dir_a, dir_b) = (TestDir::new("indown-a"), TestDir::new("indown-b"));
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut a = local_engine(&dir_a);
        let mut b = local_engine(&dir_b);
        with_input_caps(&mut a);
        with_input_caps(&mut b);
        let mut b_events = b.net_rx.take().unwrap();
        a.pins
            .insert(b.identity.as_ref().unwrap().cert_fingerprint());
        b.pins
            .insert(a.identity.as_ref().unwrap().cert_fingerprint());

        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, async {
                let (mut a_rx, mut b_rx, a_conn, b_conn) =
                    input_channel_pair(&a, &b, 7, &mut b_events).await;
                // Held so the session outlives the close below.
                let (_peer, _sid, _a_input) = input_up(&mut a_rx).await;
                let (_peer, _sid, _b_input) = input_up(&mut b_rx).await;

                // Let a ping land so the acceptor learns the session tag.
                loop {
                    match b_rx.recv().await {
                        Some(super::NetEvent::Input {
                            msg: InputMessage::Ping { .. },
                            ..
                        }) => break,
                        Some(_) => continue,
                        None => panic!("channel ended before a Ping"),
                    }
                }
                a_conn.close(yoink_net::endpoint::ERR_NORMAL, b"bye");

                let (a_stable, a_session) = input_down(&mut a_rx).await;
                let (b_stable, b_session) = input_down(&mut b_rx).await;
                assert_eq!(a_stable, a_conn.stable_id());
                assert_eq!(b_stable, b_conn.stable_id());
                assert_eq!(a_session, Some(7));
                assert_eq!(b_session, Some(7));

                // Once means once: a quiet window delivers no second one.
                let a_again = tokio::time::timeout(Duration::from_millis(300), a_rx.recv()).await;
                let b_again = tokio::time::timeout(Duration::from_millis(300), b_rx.recv()).await;
                let down_again = |e: &Result<_, tokio::time::error::Elapsed>| {
                    matches!(e, Ok(Some(super::NetEvent::InputDown { .. })))
                };
                assert!(!down_again(&a_again) && !down_again(&b_again));
            })
            .await
            .expect("no InputDown in time")
        });
    }

    /// `forward_capture` drops stale motion but never drops a key or a
    /// control event: a queued burst coalesces to the newest `MouseMove`
    /// and the summed `MouseDelta`, in order (phase-3 §1.4).
    #[test]
    fn forward_capture_coalesces_motion_keeps_events() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let runtime = local_runtime();
        let _context = runtime.enter();
        runtime.block_on(async {
            let (sink, events) = async_channel::bounded::<CaptureEvent>(16);
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            tokio::spawn(super::net::forward_capture(events, tx));

            // try_send fills the queue before the task gets a turn on
            // the single-threaded runtime, so the whole burst is one
            // coalesced batch.
            let key = |down: bool| {
                CaptureEvent::Input(InputEvent::Key {
                    scan_code: 30,
                    vk: 0x41,
                    extended: false,
                    down,
                })
            };
            for event in [
                CaptureEvent::Input(InputEvent::MouseMove { x: 1, y: 1 }),
                key(true),
                CaptureEvent::Input(InputEvent::MouseMove { x: 2, y: 2 }),
                CaptureEvent::Input(InputEvent::MouseDelta { dx: 3, dy: 4 }),
                CaptureEvent::Input(InputEvent::MouseDelta { dx: 1, dy: 1 }),
                CaptureEvent::PanicHotkey,
                key(false),
            ] {
                sink.try_send(event).unwrap();
            }
            let mut got = Vec::new();
            while got.len() < 5 {
                match rx.recv().await {
                    Some(super::NetEvent::LocalInput(event)) => got.push(event),
                    _ => panic!("expected LocalInput"),
                }
            }
            assert_eq!(
                got,
                vec![
                    key(true),
                    CaptureEvent::Input(InputEvent::MouseMove { x: 2, y: 2 }),
                    CaptureEvent::Input(InputEvent::MouseDelta { dx: 4, dy: 5 }),
                    CaptureEvent::PanicHotkey,
                    key(false),
                ]
            );
        });
    }

    /// `forward_session_events` forwards every notification unchanged:
    /// each one ends input sessions fail-open (phase-3 §1.14).
    #[test]
    fn forward_session_events_passes_every_event() {
        use yoink_platform::SessionEvent;

        let runtime = local_runtime();
        let _context = runtime.enter();
        runtime.block_on(async {
            let (tx_events, events) = async_channel::bounded::<SessionEvent>(4);
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            tokio::spawn(super::net::forward_session_events(events, tx));
            for event in [SessionEvent::Locked, SessionEvent::Suspended] {
                tx_events.try_send(event).unwrap();
            }
            for expected in [SessionEvent::Locked, SessionEvent::Suspended] {
                match rx.recv().await {
                    Some(super::NetEvent::SystemEvent(event)) => assert_eq!(event, expected),
                    _ => panic!("expected SystemEvent"),
                }
            }
        });
    }

    // ----- control session end to end (phase-3 §1.6–§1.9) -----

    use crate::contract::ControlState;
    use yoink_layout::PxPoint;
    use yoink_platform::CaptureMode;
    use yoink_testkit::CursorCall;

    /// Polls `f` until it yields — for fake-platform state that engine
    /// tasks write asynchronously (no event or snapshot mirrors it).
    #[track_caller]
    fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
        for _ in 0..400 {
            if let Some(v) = f() {
                return v;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the fake never observed the condition");
    }

    /// Two input-capable devices in a room — `a` hosts, `b` joined —
    /// with a `Both` link `a1 ↔ b1` so `link_admits` passes on both
    /// sides, and both display maps converged.
    fn input_room() -> (Device, Device) {
        let a = Device::spawn_with_input("ctl-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        a.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        a.wait(|s| s.room == RoomState::Hosting);
        let b = Device::spawn_with_input("ctl-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
        linked_room(&a, &b);
        (a, b)
    }

    /// Joins `b` into `a`'s room, waits for the display maps to carry
    /// both monitors, then gives the room a `Both` link `a1 ↔ b1`.
    fn linked_room(a: &Device, b: &Device) {
        join_and_approve(a, b, false);
        // The link needs both ends' monitors in both display maps.
        a.wait(|s| reported_monitors(s, b.id()) == ["b1"]);
        b.wait(|s| reported_monitors(s, a.id()) == ["a1"]);
        add_link(
            a,
            link(
                1,
                a.id(),
                "a1",
                yoink_layout::Side::Right,
                b.id(),
                "b1",
                yoink_layout::Side::Left,
            ),
        );
        a.wait(|s| s.layout.links.len() == 1 && s.broken_links.is_empty());
        b.wait(|s| s.layout.links.len() == 1 && s.broken_links.is_empty());
    }

    /// Adds `new` to the room's layout. The host may just be giving a
    /// newcomer its place, which makes a change based on the layout before
    /// that too old: then it is sent again.
    fn add_link(host: &Device, new: yoink_layout::Link) {
        wait_for(|| {
            let snap = host.snap();
            if snap.layout.links.contains(&new) {
                return Some(());
            }
            let mut layout = snap.layout.clone();
            layout.links.push(new.clone());
            host.send(Command::ReplaceLayout {
                base_revision: snap.layout.revision,
                layout,
            });
            std::thread::sleep(Duration::from_millis(50));
            None
        });
    }

    /// `a` crosses into `b` and both machines settle: `a` controlling,
    /// `b` controlled. The cursor's `at` at fire time is (1900, 100) —
    /// `home` for a return that carries no mapped re-entry.
    fn start_session(a: &Device, b: &Device) {
        a.send(Command::SimulateCrossing {
            target: b.id(),
            entry: PxPoint { x: 2000, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });
        a.wait(|s| s.control == ControlState::Controlling(b.id()));
        b.wait(|s| s.control == ControlState::ControlledBy(a.id()));
    }

    /// The offering half on the real Windows clipboard: what the user
    /// copied on `a` is offered on crossing and arrives on `b` — a plain
    /// bitmap (as PNG) and an image file (as the file).
    #[cfg(windows)]
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn real_clipboard_image_reaches_the_peer() {
        let copy = |script: &str| {
            let out = std::process::Command::new("powershell")
                .args(["-NoProfile", "-STA", "-Command", script])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        let dir = TestDir::new("real-clip");
        let cache = |name: &str| dir.0.join(name);
        copy(
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
             [System.Windows.Forms.Clipboard]::SetImage((New-Object System.Drawing.Bitmap 2560,1600))",
        );
        let a = Device::spawn_with_clipboard(
            "real-a",
            vec![monitor("a1", 0, 0, 1920, 1080)],
            Box::new(yoink_platform_windows::WinClipboard::new(cache("a")).unwrap()),
        );
        a.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        a.wait(|s| s.room == RoomState::Hosting);
        let b = Device::spawn_with_input("real-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
        linked_room(&a, &b);
        start_session(&a, &b);

        // The carry-over offers the picture already on `a`'s clipboard.
        let png = wait_for(|| b.input().clipboard.paste(ClipboardFormat::Png));
        let side = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        assert_eq!((side(16), side(20)), (2560, 1600));

        // Copied in File Explorer, during the session.
        fs::create_dir_all(&dir.0).unwrap();
        let file = dir.0.join("holiday.png");
        fs::write(&file, &png).unwrap();
        copy(&format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $l = New-Object System.Collections.Specialized.StringCollection; \
             [void]$l.Add('{}'); [System.Windows.Forms.Clipboard]::SetFileDropList($l)",
            file.display()
        ));
        let files = wait_for(|| match b.input().clipboard.paste_files()? {
            yoink_platform::ClipboardFiles::Fetched(paths) => Some(paths),
            _ => None,
        });
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "holiday.png");
        assert_eq!(fs::read(&files[0]).unwrap(), png);
    }

    /// Motion is the hot path: a burst of cursor motion through a live
    /// session must not republish the snapshot per datagram on either
    /// side — every publish clones the view and re-renders the window,
    /// which stole frames from the cursor (alpha build 18: 20–30 fps).
    #[test]
    fn motion_does_not_republish_the_snapshot() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        start_session(&a, &b);
        std::thread::sleep(Duration::from_millis(300));
        drain(&a.events);
        drain(&b.events);
        let before = b.input().injector.injected().len();
        for _ in 0..60 {
            a.input()
                .capture
                .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 1, dy: 0 }));
            std::thread::sleep(Duration::from_millis(2));
        }
        wait_for(|| (b.input().injector.injected().len() > before + 5).then_some(()));
        std::thread::sleep(Duration::from_millis(200));
        let published = |events: &EventReceiver| {
            drain(events)
                .iter()
                .filter(|e| matches!(e, Event::SnapshotChanged))
                .count()
        };
        let (on_a, on_b) = (published(&a.events), published(&b.events));
        assert!(
            on_a < 10 && on_b < 10,
            "snapshots republished per motion: a={on_a} b={on_b}"
        );
        assert_eq!(a.snap().control, ControlState::Controlling(b.id()));
    }

    /// §1.7 end to end: a crossing opens the input channel on the
    /// canonical link, the target grants, capture swallows and the shim
    /// hides the cursor, and a pushed delta rides the
    /// motion lane to an injected `MouseMove` — the whole
    /// `ControlAction` drain exercised against real loopback QUIC.
    #[test]
    fn crossing_starts_control_session_and_motion_flows() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        let (a_id, b_id) = (a.id(), b.id());
        // The hooks were installed at load and already observe.
        assert_eq!(a.input().capture.modes(), [CaptureMode::Observe]);

        start_session(&a, &b);

        // The grant's actions landed: capture swallows, the cursor is
        // under the shim.
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Swallow)
        );
        assert!(a.input().cursor.calls().contains(&CursorCall::Hidden));
        assert_eq!(b.snap().control, ControlState::ControlledBy(a_id));
        assert_eq!(a.snap().control, ControlState::Controlling(b_id));

        // A pushed delta becomes a motion datagram the target injects
        // at the anchored position.
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2005, y: 100 })
                .then_some(())
        });
    }

    /// ADR 0014 end to end: after the first leg ends the channel stays
    /// warm, so a second crossing's `Enter` rides it straight to the
    /// grant — no fresh open, motion landing as before.
    #[test]
    fn second_crossing_rides_the_warm_channel() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        start_session(&a, &b);

        // Home: inward to re-arm, then back over b1's left edge. a's
        // leg ends but the channel stays (ADR 0014).
        let push = |event| a.input().capture.push_event(CaptureEvent::Input(event));
        push(InputEvent::MouseDelta { dx: 30, dy: 0 });
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2030, y: 100 })
                .then_some(())
        });
        push(InputEvent::MouseDelta { dx: -200, dy: 0 });
        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);

        // Second crossing on the warm channel: grant, swallow, motion.
        start_session(&a, &b);
        push(InputEvent::MouseDelta { dx: 5, dy: 0 });
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2005, y: 100 })
                .then_some(())
        });

        // The warm-channel regression this guards: the writer's pings
        // must carry THIS leg's tag or b drops them and a's 3s lease
        // snaps the leg home. Step a's clock in sub-lease increments —
        // each real pong refreshes `last_rx` to the stepped clock, so a
        // healthy leg survives every step; a stale-tag leg gets no
        // pongs and dies on the second step.
        for _ in 0..6 {
            a.clock.advance(Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(350));
        }
        assert!(!matches!(a.snap().control, ControlState::Local));
    }

    /// ADR 0013 end to end: `a` controls `b` while `b` controls `a` —
    /// two independent sessions, each side's delta landing on the
    /// other's screen.
    #[test]
    fn mutual_sessions_run_both_directions() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        start_session(&a, &b);

        // `b` crosses back into `a`: both directions settle `Mutual`.
        b.send(Command::SimulateCrossing {
            target: a.id(),
            entry: PxPoint { x: 100, y: 100 },
            at: PxPoint { x: 2000, y: 100 },
        });
        a.wait(|s| matches!(s.control, ControlState::Mutual { .. }));
        b.wait(|s| matches!(s.control, ControlState::Mutual { .. }));

        // Each side's delta lands on the other: a's cursor on b moves
        // right of its entry anchor, b's on a moves left of its own.
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        b.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta {
                dx: -5,
                dy: 0,
            }));
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2005, y: 100 })
                .then_some(())
        });
        // b's input channel to a may still be opening after the grant;
        // motion is latest-wins, so a stillborn first datagram is lost.
        // Zero deltas keep landing vpos at 95 until the channel is up.
        wait_for(|| {
            b.input()
                .capture
                .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 0, dy: 0 }));
            a.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 95, y: 100 })
                .then_some(())
        });

        // Each map shows its own PC's cursor on the other one.
        let at = |e: &Device| {
            let screens = e.input().overlay.map()?.screens;
            screens.iter().find(|s| s.has_cursor).map(|s| s.device)
        };
        assert_eq!(at(&a), Some(layout_device(b.id())));
        assert_eq!(at(&b), Some(layout_device(a.id())));
    }

    /// An external monitor connected on the linked side: the PC it
    /// belongs to is told once, by name, and again only if it comes back.
    #[test]
    fn an_obstructed_edge_is_reported_once() {
        let (a, b) = input_room();
        let main = monitor("a1", 0, 0, 1920, 1080);
        let external = monitor("a2", 1920, 0, 3840, 1080);
        let told = |device: &Device| {
            let_it_settle();
            let notices = drain(&device.events).into_iter().filter_map(|e| match e {
                Event::Notice(Notice::EdgeObstructed { side, peer_name }) => {
                    Some((side, !peer_name.is_empty()))
                }
                _ => None,
            });
            notices.collect::<Vec<_>>()
        };
        assert_eq!(told(&a), []);
        for _ in 0..2 {
            a.displays()
                .set_monitors(vec![main.clone(), external.clone()]);
            a.wait(|s| reported_monitors(s, a.id()).len() == 2);
            assert_eq!(told(&a), [(yoink_layout::Side::Right, true)]);
            // Another report with the same problem repeats nothing.
            b.displays()
                .set_monitors(vec![monitor("b1", 1920, 0, 4480, 1440)]);
            assert_eq!(told(&a), []);
            assert_eq!(told(&b), [], "its own edge is free");
            a.displays().set_monitors(vec![main.clone()]);
            b.displays()
                .set_monitors(vec![monitor("b1", 1920, 0, 3840, 1080)]);
            a.wait(|s| reported_monitors(s, a.id()).len() == 1);
            assert_eq!(told(&a), []);
        }
    }

    // ----- phase-4 clipboard sync -----

    /// Puts `bytes` on `device`'s clipboard as its user's copy.
    fn copies(device: &Device, format: ClipboardFormat, bytes: &[u8]) {
        let formats = vec![(format, bytes.to_vec())];
        device.input().clipboard.copy(formats);
    }

    /// Waits until pasting `format` on `device` gives `bytes`.
    #[track_caller]
    fn wait_paste(device: &Device, format: ClipboardFormat, bytes: &[u8]) {
        wait_for(|| {
            (device.input().clipboard.paste(format).as_deref() == Some(bytes)).then_some(())
        });
    }

    /// `a`'s cursor leaves `b` the way users do it, back over the edge.
    fn go_home(a: &Device, b: &Device) {
        use yoink_platform::{CaptureEvent, InputEvent};
        // Inward first: the edge only opens again after that. Apart, or
        // the capture queue merges the two into one push; on a busy PC it
        // may do so all the same, and the push is repeated.
        wait_for(|| {
            for dx in [30, -230] {
                a.input()
                    .capture
                    .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx, dy: 0 }));
                std::thread::sleep(Duration::from_millis(40));
            }
            (a.snap().control == ControlState::Local).then_some(())
        });
        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
    }

    /// `b`'s cursor crosses into `a`.
    fn cross_back(b: &Device, a: &Device) {
        b.send(Command::SimulateCrossing {
            target: a.id(),
            entry: PxPoint { x: 100, y: 100 },
            at: PxPoint { x: 2000, y: 100 },
        });
    }

    mod autostart;
    mod away;
    mod back;
    mod desk;
    mod drag;
    mod drag_windows;
    mod files;
    mod onward;
    mod pull;
    mod scale;
    mod sent;
    mod two_hands;
    mod update;
    mod windows;
    mod yoink_itself;

    /// How many shares went `direction` on `device`.
    fn shares(device: &Device, direction: crate::contract::ShareDirection) -> usize {
        let activity = &device.snap().activity;
        activity.iter().filter(|r| r.direction == direction).count()
    }

    /// Long enough for anything still on its way to have arrived.
    fn let_it_settle() {
        std::thread::sleep(Duration::from_millis(700));
    }

    /// A picture is fetched and written as real data without any paste
    /// asking for it, and outlives the session (alpha build 19).
    #[test]
    fn a_picture_lands_as_real_data_and_comes_along_again() {
        let (a, b) = input_room();
        start_session(&a, &b);
        copies(&a, ClipboardFormat::Png, &[0xCC; 200_000]);
        wait_paste(&b, ClipboardFormat::Png, &[0xCC; 200_000]);
        go_home(&a, &b);
        // It was the visitor's; `b`'s user had nothing.
        wait_for(|| b.input().clipboard.formats().is_empty().then_some(()));
        start_session(&a, &b);
        wait_paste(&b, ClipboardFormat::Png, &[0xCC; 200_000]);
    }

    /// Copy something on the other PC and go straight home: the session
    /// is over before a screenshot is even read. It arrives all the same
    /// (ADR 0015; every picture copied this way was lost before).
    #[test]
    fn a_picture_copied_just_before_going_home_arrives() {
        let (a, b) = input_room();
        start_session(&a, &b);
        let picture = vec![0xC1; 4 << 20];
        b.input()
            .clipboard
            .set_read_delay(Duration::from_millis(400));
        copies(&b, ClipboardFormat::Png, &picture);
        go_home(&a, &b);
        assert_eq!(a.input().clipboard.paste(ClipboardFormat::Png), None);
        wait_paste(&a, ClipboardFormat::Png, &picture);
    }

    /// The screenshot tool fills the clipboard a moment after the click.
    /// A copy that lands just after the visitor left is still its copy;
    /// one made later is the local user's own business.
    #[test]
    fn a_copy_lands_with_the_visitor_only_shortly_after_it_left() {
        let (a, b) = input_room();
        start_session(&a, &b);
        go_home(&a, &b);
        copies(&b, ClipboardFormat::Png, &[1; 64]);
        wait_paste(&a, ClipboardFormat::Png, &[1; 64]);

        b.clock.advance(Duration::from_secs(4));
        copies(&b, ClipboardFormat::Png, &[2; 64]);
        let_it_settle();
        wait_paste(&a, ClipboardFormat::Png, &[1; 64]);
        // And the visitor's own copies at home stay at home.
        copies(&a, ClipboardFormat::Text, b"at home");
        let_it_settle();
        wait_paste(&b, ClipboardFormat::Png, &[2; 64]);
    }

    /// With each cursor in the other's PC every copy still goes home to
    /// whoever made it, and only there (ADR 0017).
    #[test]
    fn copies_go_home_while_both_cursors_have_crossed() {
        use yoink_platform::CaptureEvent;

        let (a, b) = input_room();
        // `b` has been to `a` before, so the two tags differ.
        for _ in 0..2 {
            cross_back(&b, &a);
            a.wait(|s| s.control == ControlState::ControlledBy(b.id()));
            b.input().capture.push_event(CaptureEvent::PanicHotkey);
            b.wait(|s| s.control == ControlState::Local);
            a.wait(|s| s.control == ControlState::Local);
        }
        start_session(&a, &b);
        cross_back(&b, &a);
        a.wait(|s| matches!(s.control, ControlState::Mutual { .. }));
        b.wait(|s| matches!(s.control, ControlState::Mutual { .. }));
        let_it_settle();

        // Each is made by the visitor.
        copies(&a, ClipboardFormat::Png, &[0xB1; 5000]);
        copies(&b, ClipboardFormat::Text, b"by a");
        let_it_settle();
        wait_paste(&a, ClipboardFormat::Png, &[0xB1; 5000]);
        wait_paste(&b, ClipboardFormat::Text, b"by a");
        a.input().capture.push_event(CaptureEvent::PanicHotkey);
        b.input().capture.push_event(CaptureEvent::PanicHotkey);
        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        wait_paste(&a, ClipboardFormat::Text, b"by a");
        wait_paste(&b, ClipboardFormat::Png, &[0xB1; 5000]);
    }

    /// Crossing starts reading the clipboard, which takes a moment for a
    /// big picture. What the cursor copies over there meanwhile is newer:
    /// the old content must not come back over it, on either PC.
    #[test]
    fn a_copy_made_right_after_crossing_beats_the_one_brought_along() {
        for old in [Some(b"old".as_slice()), None] {
            let (a, b) = input_room();
            if let Some(old) = old {
                copies(&a, ClipboardFormat::Png, old);
            }
            a.input()
                .clipboard
                .set_read_delay(Duration::from_millis(700));
            start_session(&a, &b);
            // `b`'s own clipboard is put away first.
            wait_for(|| (b.input().clipboard.seq() > 0).then_some(()));
            copies(&b, ClipboardFormat::Text, b"new");
            wait_paste(&a, ClipboardFormat::Text, b"new");
            std::thread::sleep(Duration::from_millis(1_200));
            wait_paste(&a, ClipboardFormat::Text, b"new");
            wait_paste(&b, ClipboardFormat::Text, b"new");
        }
    }

    /// What the user copies while a peer's picture is still arriving is
    /// newer, so it stays (ADR 0015; the picture used to overwrite it).
    #[test]
    fn a_copy_made_while_a_picture_arrives_wins() {
        let (a, b) = input_room();
        start_session(&a, &b);
        copies(&a, ClipboardFormat::Png, &[0xC3; 24 << 20]);
        // Announced over there, the bytes perhaps still on their way.
        a.wait(|s| !s.activity.is_empty());
        let_it_settle();
        copies(&b, ClipboardFormat::Text, b"newer, made over there");
        std::thread::sleep(Duration::from_secs(3));
        wait_paste(&b, ClipboardFormat::Text, b"newer, made over there");
        wait_paste(&a, ClipboardFormat::Text, b"newer, made over there");
    }

    /// From the moment a picture is announced a paste gives nothing —
    /// never the picture that was there before (the owner's report on
    /// builds 20 and 21). If it never arrives, the user is told.
    #[test]
    fn the_old_picture_is_gone_while_the_new_one_arrives() {
        let (a, b) = input_room();
        copies(&b, ClipboardFormat::Png, b"b's old picture");
        // A copy is known long before a visitor gets the PC: people rest
        // in between.
        let_it_settle();
        start_session(&a, &b);
        // `b`'s fetch never reaches `a`.
        b.send(Command::SilenceControlTo { to: a.id() });
        copies(&a, ClipboardFormat::Png, b"a's new picture");
        a.wait(|s| !s.activity.is_empty());
        let_it_settle();
        assert!(b.input().clipboard.formats().is_empty());

        b.clock.advance(Duration::from_secs(12));
        let notice = wait_for(|| {
            drain(&b.events).into_iter().find_map(|e| match e {
                Event::Notice(n @ Notice::ClipboardNotArrived { .. }) => Some(n),
                _ => None,
            })
        });
        assert!(
            matches!(notice, Notice::ClipboardNotArrived { peer_name } if !peer_name.is_empty())
        );
    }

    /// Text that came along with the offer is there at once and stays
    /// when the rest of the copy never arrives.
    #[test]
    fn inline_text_pastes_even_if_the_rest_never_arrives() {
        let (a, b) = input_room();
        start_session(&a, &b);
        b.send(Command::SilenceControlTo { to: a.id() });
        a.input().clipboard.copy(vec![
            (ClipboardFormat::Html, vec![b'<'; 300]),
            (ClipboardFormat::Text, b"keep me".to_vec()),
        ]);
        wait_paste(&b, ClipboardFormat::Text, b"keep me");
        b.clock.advance(Duration::from_secs(12));
        let kept = b.wait(|s| !s.activity.is_empty());
        assert_eq!(kept.activity[0].total_bytes, 7);
    }

    /// The offered snapshot is what gets served, never what the
    /// clipboard holds by then (I7): here a password copied right after.
    #[test]
    fn a_fetch_gets_the_offered_copy_not_the_current_one() {
        let (a, b) = input_room();
        start_session(&a, &b);
        let picture = vec![0x77; 8 << 20];
        copies(&a, ClipboardFormat::Png, &picture);
        a.wait(|s| !s.activity.is_empty());
        a.input()
            .clipboard
            .copy_excluded(vec![(ClipboardFormat::Text, b"password".to_vec())]);
        wait_paste(&b, ClipboardFormat::Png, &picture);
        let_it_settle();
        assert_eq!(b.input().clipboard.paste(ClipboardFormat::Text), None);
    }

    /// Rapid copies: the newest one ends up on the other PC.
    #[test]
    fn the_latest_copy_wins() {
        let (a, b) = input_room();
        start_session(&a, &b);
        for n in 1..=5u8 {
            copies(&a, ClipboardFormat::Png, &[n; 300_000]);
            std::thread::sleep(Duration::from_millis(u64::from(n) * 25));
        }
        wait_paste(&b, ClipboardFormat::Png, &[5; 300_000]);
        let_it_settle();
        wait_paste(&b, ClipboardFormat::Png, &[5; 300_000]);
    }

    /// Crossing again with the same copy moves no data.
    #[test]
    fn crossing_again_with_the_same_copy_sends_nothing() {
        use crate::contract::ShareDirection;

        let (a, b) = input_room();
        copies(&a, ClipboardFormat::Png, &[9; 9_000]);
        start_session(&a, &b);
        wait_paste(&b, ClipboardFormat::Png, &[9; 9_000]);
        for _ in 0..2 {
            go_home(&a, &b);
            wait_for(|| b.input().clipboard.formats().is_empty().then_some(()));
            start_session(&a, &b);
            wait_paste(&b, ClipboardFormat::Png, &[9; 9_000]);
        }
        assert_eq!(shares(&a, ShareDirection::Out), 1);
        assert_eq!(shares(&b, ShareDirection::In), 1);
        assert_eq!(a.input().clipboard.reads(), 1);
    }

    /// Programs announce one copy several times (Word: six). It is one
    /// offer all the same.
    #[test]
    fn one_copy_announced_several_times_is_one_offer() {
        use crate::contract::ShareDirection;

        let (a, b) = input_room();
        start_session(&a, &b);
        for pause in [2, 2, 300, 2, 0] {
            copies(&a, ClipboardFormat::Png, &[4; 4_000]);
            std::thread::sleep(Duration::from_millis(pause));
        }
        wait_paste(&b, ClipboardFormat::Png, &[4; 4_000]);
        let_it_settle();
        assert_eq!(shares(&a, ShareDirection::Out), 1);
        assert_eq!(shares(&b, ShareDirection::In), 1);
    }

    /// Neither our own write nor a clipboard manager putting a received
    /// copy back, stripped to plain text, is offered again (alpha build
    /// 18: 441 offers bounced between two PCs in five seconds).
    #[test]
    fn a_received_copy_starts_no_loop() {
        use crate::contract::ShareDirection;

        let (a, b) = input_room();
        start_session(&a, &b);
        a.input().clipboard.copy(vec![
            (ClipboardFormat::Html, b"<b>hi</b>".to_vec()),
            (ClipboardFormat::Text, b"hi".to_vec()),
        ]);
        wait_paste(&b, ClipboardFormat::Html, b"<b>hi</b>");
        let_it_settle();
        copies(&b, ClipboardFormat::Text, b"hi");
        let_it_settle();
        assert_eq!(shares(&b, ShareDirection::Out), 0);
        assert_eq!(a.input().clipboard.seq(), 1);
        // A real new copy still goes out.
        copies(&b, ClipboardFormat::Text, b"new");
        wait_paste(&a, ClipboardFormat::Text, b"new");
    }

    /// The owner's report on build 22: one clipboard per PC mixed up
    /// everybody's copies. Now each person pastes their own on `b`,
    /// whoever's turn it is, and a copy goes to its maker only.
    #[test]
    fn everyone_has_their_own_clipboard() {
        use crate::contract::ShareDirection;
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        let own = |text: &[u8]| {
            vec![
                (ClipboardFormat::Html, b"<i>b</i>".to_vec()),
                (ClipboardFormat::Text, text.to_vec()),
            ]
        };
        copies(&a, ClipboardFormat::Text, b"a's");
        b.input().clipboard.copy(own(b"b's"));
        // A copy is known long before a visitor gets the PC: people rest
        // in between.
        let_it_settle();
        start_session(&a, &b);
        wait_paste(&b, ClipboardFormat::Text, b"a's");

        // `b`'s user takes over the keyboard and copies something.
        let press = || {
            b.input()
                .capture
                .push_event(CaptureEvent::Input(InputEvent::Key {
                    vk: 0x41,
                    scan_code: 0x1E,
                    extended: false,
                    down: true,
                }));
        };
        press();
        wait_paste(&b, ClipboardFormat::Text, b"b's");
        b.input().clipboard.copy(own(b"b's second"));
        let_it_settle();
        wait_paste(&a, ClipboardFormat::Text, b"a's");
        assert_eq!(shares(&b, ShareDirection::Out), 0);

        // `a` again: nothing of that is in its way, and its copy leaves
        // `b`'s alone.
        let move_a = || {
            a.input()
                .capture
                .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        };
        // Its turn comes when `b`'s user has rested for three seconds. In
        // steps, moving all the while: after one long jump of the clock
        // the session can look dead.
        for _ in 0..10 {
            b.clock.advance(Duration::from_millis(350));
            move_a();
            std::thread::sleep(Duration::from_millis(60));
        }
        wait_for(|| {
            move_a();
            let there = b.input().clipboard.paste(ClipboardFormat::Text);
            (there.as_deref() == Some(b"a's")).then_some(())
        });
        copies(&b, ClipboardFormat::Text, b"a's second");
        wait_paste(&a, ClipboardFormat::Text, b"a's second");
        press();
        wait_paste(&b, ClipboardFormat::Text, b"b's second");
        wait_paste(&b, ClipboardFormat::Html, b"<i>b</i>");
    }

    /// A visitor's copy that Windows reports only after the local user
    /// has taken over is still the visitor's, and the local clipboard
    /// comes back all the same.
    #[test]
    fn a_late_copy_belongs_to_the_visitor_who_made_it() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        copies(&b, ClipboardFormat::Text, b"b's");
        start_session(&a, &b);
        wait_for(|| b.input().clipboard.formats().is_empty().then_some(()));
        // Moving the mouse takes the floor but copies nothing.
        b.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 1, dy: 0 }));
        wait_paste(&b, ClipboardFormat::Text, b"b's");
        copies(&b, ClipboardFormat::Png, &[7; 5_000]);
        wait_paste(&a, ClipboardFormat::Png, &[7; 5_000]);
        wait_paste(&b, ClipboardFormat::Text, b"b's");
    }

    /// Private content is not held on to: it is gone afterwards, and it
    /// is never what a visitor pastes.
    #[test]
    fn a_visitor_never_pastes_the_local_users_password() {
        let (a, b) = input_room();
        b.input()
            .clipboard
            .copy_excluded(vec![(ClipboardFormat::Text, b"password".to_vec())]);
        // A copy is known long before a visitor gets the PC: people rest
        // in between.
        let_it_settle();
        start_session(&a, &b);
        wait_for(|| b.input().clipboard.formats().is_empty().then_some(()));
        go_home(&a, &b);
        let_it_settle();
        assert!(b.input().clipboard.formats().is_empty());
    }

    /// Quitting while a visitor's content is shown puts the user's own
    /// back.
    #[test]
    fn stopping_gives_the_user_their_clipboard_back() {
        let (a, b) = input_room();
        copies(&a, ClipboardFormat::Text, b"a's");
        copies(&b, ClipboardFormat::Text, b"b's");
        start_session(&a, &b);
        wait_paste(&b, ClipboardFormat::Text, b"a's");
        assert!(b.core.stop(HANG_GUARD));
        assert_eq!(
            b.input().clipboard.paste(ClipboardFormat::Text),
            Some(b"b's".to_vec())
        );
    }

    /// Three PCs in a row, all linked.
    fn three_in_a_row() -> (Device, Device, Device) {
        let (a, b) = input_room();
        let c = Device::spawn_with_input("ctl-c", vec![monitor("c1", 3840, 0, 5760, 1080)]);
        join_and_approve(&a, &c, false);
        a.wait(|s| reported_monitors(s, c.id()) == ["c1"]);
        add_link(
            &a,
            link(
                2,
                b.id(),
                "b1",
                yoink_layout::Side::Right,
                c.id(),
                "c1",
                yoink_layout::Side::Left,
            ),
        );
        for device in [&a, &b, &c] {
            device.wait(|s| s.layout.links.len() == 2 && s.broken_links.is_empty());
            device.wait(|s| s.roster.iter().filter(|m| m.online).count() == 3);
        }
        (a, b, c)
    }

    /// Three PCs in a row: `a`'s cursor copies on `b`, moves on into `c`
    /// and pastes there, even when it got to `c` before the copy had
    /// reached `a`. Later copies on `a` skip nobody either.
    #[test]
    fn a_copy_picked_up_on_one_pc_travels_to_the_next() {
        let (a, b, c) = three_in_a_row();
        start_session(&a, &b);
        b.input()
            .clipboard
            .set_read_delay(Duration::from_millis(400));
        copies(&b, ClipboardFormat::Png, &[0xBB; 70_000]);
        a.send(Command::SimulateCrossing {
            target: c.id(),
            entry: PxPoint { x: 3900, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });
        a.wait(|s| s.control == ControlState::Controlling(c.id()));
        wait_paste(&c, ClipboardFormat::Png, &[0xBB; 70_000]);
        wait_paste(&a, ClipboardFormat::Png, &[0xBB; 70_000]);

        copies(&c, ClipboardFormat::Text, b"made on c");
        wait_paste(&a, ClipboardFormat::Text, b"made on c");
        // `b`'s own user never had anything.
        wait_for(|| b.input().clipboard.formats().is_empty().then_some(()));
    }

    /// A copy on the controller is offered to the target, which applies
    /// it — the activity feed records both directions' ends (I6: ids
    /// and sizes, never content).
    #[test]
    fn clipboard_offer_flows_during_session() {
        let (a, b) = input_room();

        // No session yet: a copy stays local (A3 — clipboard follows
        // the cursor, not the room).
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"too early".to_vec())]);
        std::thread::sleep(Duration::from_millis(400));
        assert!(b.snap().activity.is_empty());
        assert_eq!(b.input().clipboard.seq(), 0);

        start_session(&a, &b);
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"hello across".to_vec())]);
        // The pre-session copy is carried over on session start, so
        // wait on the paste itself: the newer offer lands after it.
        wait_for(|| {
            (b.input().clipboard.paste(ClipboardFormat::Text) == Some(b"hello across".to_vec()))
                .then_some(())
        });
        assert!(
            b.snap()
                .activity
                .iter()
                .any(|r| r.direction == crate::contract::ShareDirection::In)
        );
        assert!(
            a.snap()
                .activity
                .iter()
                .any(|r| r.direction == crate::contract::ShareDirection::Out && r.peer == b.id())
        );
    }

    /// A3 end to end: a copy made before crossing rides the cursor —
    /// when the session goes live the current clipboard is offered
    /// without a new copy (build-11 finding: the pre-cross copy used
    /// to stay behind).
    #[test]
    fn copy_made_before_crossing_arrives_on_session_start() {
        let (a, b) = input_room();
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"packed".to_vec())]);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(b.input().clipboard.seq(), 0);

        start_session(&a, &b);
        wait_for(|| {
            (b.input().clipboard.paste(ClipboardFormat::Text) == Some(b"packed".to_vec()))
                .then_some(())
        });
    }

    /// The field sequence of alpha build 20: sessions both ways, then
    /// a copy on `a` carried into `b` on the next crossing.
    #[test]
    fn carry_over_after_sessions_both_ways() {
        use yoink_platform::CaptureEvent;
        let (a, b) = input_room();
        // `b` crosses first, so `a`'s first outgoing tag equals the tag
        // `b`'s leg into `a` carried (both counters start at 1).
        b.send(Command::SimulateCrossing {
            target: a.id(),
            entry: PxPoint { x: 100, y: 100 },
            at: PxPoint { x: 2000, y: 100 },
        });
        a.wait(|s| s.control == ControlState::ControlledBy(b.id()));
        std::thread::sleep(Duration::from_millis(400));
        b.input().capture.push_event(CaptureEvent::PanicHotkey);
        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        std::thread::sleep(Duration::from_millis(400));

        // The visit is long over: this is `a`'s user's copy.
        a.clock.advance(Duration::from_secs(4));
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Image, vec![0xEE; 256])]);
        std::thread::sleep(Duration::from_millis(300));
        start_session(&a, &b);
        wait_for(|| {
            (b.input().clipboard.paste(ClipboardFormat::Image) == Some(vec![0xEE; 256]))
                .then_some(())
        });
    }

    /// Both PCs holding contents at session start: the cursor carries
    /// the CONTROLLER's clipboard — the target's contents never ride
    /// the other way. The target's grant lands before the controller
    /// knows the session started, so a target-side carry-over would
    /// always win the race and echo-skip the controller's own offer
    /// (alpha build 15: "pc1's copy into pc2 wasn't working").
    #[test]
    fn the_controllers_clipboard_wins_at_session_start() {
        let (a, b) = input_room();
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"a's".to_vec())]);
        b.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"b's".to_vec())]);
        // A copy is known long before a visitor gets the PC: people rest
        // in between.
        let_it_settle();
        start_session(&a, &b);
        wait_for(|| {
            (b.input().clipboard.paste(ClipboardFormat::Text) == Some(b"a's".to_vec()))
                .then_some(())
        });
        // a's clipboard is never clobbered by b's carry-over — b never
        // offers at session start.
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            a.input().clipboard.paste(ClipboardFormat::Text),
            Some(b"a's".to_vec())
        );
    }

    /// Clipboard sharing is on by default at the 32 MiB cap; either
    /// side switching it off stops the sync both ways until it's
    /// back on — the flag alone gates it, no size entry required.
    #[test]
    fn sharing_toggles_off_on_either_side() {
        // Default settings: sharing on. `input_room` devices start
        // with the default, so a copy crosses without any setup.
        let (a, b) = input_room();
        start_session(&a, &b);
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"on by default".to_vec())]);
        wait_for(|| {
            (b.input().clipboard.paste(ClipboardFormat::Text) == Some(b"on by default".to_vec()))
                .then_some(())
        });

        // The receiver switching off drops further shares, and its user
        // has their own (empty) clipboard back.
        b.send(Command::SetClipboardSharing(false));
        b.wait(|s| !s.settings.clipboard_sharing);
        wait_for(|| b.input().clipboard.formats().is_empty().then_some(()));
        copies(&a, ClipboardFormat::Text, b"receiver off");
        let_it_settle();
        assert!(b.input().clipboard.formats().is_empty());
        b.send(Command::SetClipboardSharing(true));
        b.wait(|s| s.settings.clipboard_sharing);

        // The sender switching off stops its offers too.
        a.send(Command::SetClipboardSharing(false));
        a.wait(|s| !s.settings.clipboard_sharing);
        copies(&a, ClipboardFormat::Text, b"sender off");
        let_it_settle();
        let got = b.input().clipboard.paste(ClipboardFormat::Text);
        assert_ne!(got, Some(b"sender off".to_vec()));
        assert_ne!(got, Some(b"receiver off".to_vec()));
    }

    /// The target's own copy while it is controlled follows the cursor
    /// back: once the controller's input takes the floor, `b`'s copy
    /// offers to `a` and lands on `a`'s clipboard — without re-offering
    /// `a`'s applied write back (echo).
    #[test]
    fn clipboard_flows_back_from_the_target() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        start_session(&a, &b);

        // `a`'s first motion on `b` takes the floor, making `a` `b`'s
        // clipboard peer.
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .iter()
                .any(|e| matches!(e, InputEvent::MouseMove { .. }))
                .then_some(())
        });
        b.wait(|s| matches!(s.control, ControlState::ControlledBy(peer) if peer == a.id()));

        b.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"back to a".to_vec())]);
        wait_paste(&a, ClipboardFormat::Text, b"back to a");

        // Echo suppression: `a`'s applied write fired a change marked
        // ours — it must never return to `b` as a new offer. Give the
        // pump a beat, then assert `b` applied nothing further.
        let b_seq = b.input().clipboard.seq();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(b.input().clipboard.seq(), b_seq);
    }

    /// The per-device "share the clipboard" toggle gates offers:
    /// sessions stay up but nothing is offered while it is off.
    #[test]
    fn clipboard_offer_respects_the_peer_toggle() {
        let (a, b) = input_room();
        a.send(Command::UpdateDevicePermissions {
            device: b.id(),
            perms: crate::persistence::DevicePermissions {
                allow_clipboard: false,
                ..Default::default()
            },
        });
        a.wait(|s| {
            s.settings
                .per_device
                .get(&b.id())
                .is_some_and(|p| !p.allow_clipboard)
        });
        start_session(&a, &b);

        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"blocked".to_vec())]);
        std::thread::sleep(Duration::from_millis(500));
        assert!(b.snap().activity.is_empty());
        assert!(b.input().clipboard.formats().is_empty());
    }

    /// A peer whose negotiated caps lack CLIPBOARD gets nothing: offers
    /// are gated on the bit, not just the toggle.
    #[test]
    fn clipboard_offer_needs_the_capability() {
        let a = Device::spawn_with_input("cap-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        a.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        a.wait(|s| s.room == RoomState::Hosting);
        // An older-build `b`: input sharing but no clipboard bit.
        let b = Device::spawn_with_input("cap-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
        b.send(Command::SetCapabilities(Capabilities(
            Capabilities::LAYOUT.0
                | Capabilities::MIGRATION.0
                | Capabilities::INPUT.0
                | Capabilities::FLOOR.0,
        )));
        linked_room(&a, &b);
        start_session(&a, &b);

        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"no cap".to_vec())]);
        std::thread::sleep(Duration::from_millis(500));
        assert!(b.snap().activity.is_empty());
        assert!(b.input().clipboard.formats().is_empty());
    }

    /// A privacy-flagged copy (password managers mark these) is never
    /// offered, even mid-session.
    #[test]
    fn excluded_copy_is_never_offered() {
        let (a, b) = input_room();
        start_session(&a, &b);
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Text, b"hunter2".to_vec())]);
        wait_paste(&b, ClipboardFormat::Text, b"hunter2");
        // A flagged copy afterwards is never offered — the flag is a
        // property of the content, so the next copy cannot carry it.
        a.input()
            .clipboard
            .copy_excluded(vec![(ClipboardFormat::Text, b"sekrit".to_vec())]);
        std::thread::sleep(Duration::from_millis(500));
        // b keeps the unflagged copy; the flagged one never landed and
        // never produced a share record — "hunter2" is 7 bytes, the
        // excluded payload 6, so a leaked share would stand out even
        // if a leg blip re-applied the good copy on top.
        let applied = b.input().clipboard.paste(ClipboardFormat::Text);
        assert_eq!(applied, Some(b"hunter2".to_vec()));
        let activity = b.snap().activity.clone();
        assert!(!activity.is_empty());
        assert!(activity.iter().all(|r| r.total_bytes == 7));
    }

    /// P4-T5: a picture over the wire's limit is never offered — the
    /// controller hears `ClipboardTooLarge` once while that banner is up,
    /// and the target's clipboard never moves.
    #[test]
    fn over_cap_copy_notifies_once_per_burst() {
        let (a, b) = input_room();
        start_session(&a, &b);
        let_it_settle();

        let limit = yoink_proto::CLIPBOARD_FETCH_MAX;
        let big = vec![0x55; limit + 8];
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Image, big.clone())]);
        let notice = wait_for(|| {
            drain(&a.events).into_iter().find_map(|e| match e {
                Event::Notice(n @ Notice::ClipboardTooLarge { .. }) => Some(n),
                _ => None,
            })
        });
        match notice {
            Notice::ClipboardTooLarge { peer_name, cap } => {
                assert_eq!(cap, limit as u64);
                assert!(!peer_name.is_empty());
            }
            _ => unreachable!("find_map only yields ClipboardTooLarge"),
        }

        // Never offered — b's clipboard stays empty and no share was
        // recorded on either end.
        std::thread::sleep(Duration::from_millis(500));
        assert!(b.input().clipboard.formats().is_empty());
        assert!(b.snap().activity.is_empty());
        assert!(a.snap().activity.is_empty());

        // An identical copy while that banner is still up raises
        // nothing new — a burst never stacks toasts.
        a.input()
            .clipboard
            .copy(vec![(ClipboardFormat::Image, big)]);
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            drain(&a.events)
                .iter()
                .all(|e| !matches!(e, Event::Notice(Notice::ClipboardTooLarge { .. })))
        );
    }

    /// ADR 0011 end to end: a second controller joins the same target
    /// as a guest — its `Enter` is granted under the leg cap, its
    /// motion draws a labelled sprite instead of injecting, its keys
    /// drop at the target, and its Leave frees only its own leg while
    /// the floor holder keeps steering.
    #[test]
    fn two_controllers_share_one_target() {
        use crate::contract::FloorState;
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        let (a_id, b_id) = (a.id(), b.id());
        start_session(&a, &b);
        // `a` moves first and takes the floor from the long-idle local
        // holder.
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2005, y: 100 })
                .then_some(())
        });

        // `c` joins the room and crosses into `b`: the second leg is
        // admitted as a guest and `c` hears `a` holds the floor.
        let c = Device::spawn_with_input("ctl-c", vec![monitor("c1", 0, 0, 1000, 800)]);
        join_and_approve(&a, &c, false);
        // `b` must see `c` online — its I9 check 2 gates the `Enter` —
        // and `c` needs both link ends' displays in its map or a late
        // `LayoutSync` kills the `Entering` attempt on the in-use-link
        // check. `a`'s link into `b` satisfies check 3 (ADR 0010).
        b.wait(|s| s.roster.iter().any(|m| m.device_id == c.id() && m.online));
        c.wait(|s| reported_monitors(s, a_id) == ["a1"]);
        c.wait(|s| reported_monitors(s, b_id) == ["b1"]);
        c.send(Command::SimulateCrossing {
            target: b_id,
            entry: PxPoint { x: 2500, y: 300 },
            at: PxPoint { x: 500, y: 300 },
        });
        c.wait(|s| s.control == ControlState::Controlling(b_id));
        c.wait(|s| s.floor == FloorState::GuestPeer(a_id));
        // `b`'s snapshot still names the earliest leg.
        assert_eq!(b.snap().control, ControlState::ControlledBy(a_id));

        // `c` sees its cursor on `b`; `b` sees both visitors.
        wait_for(|| {
            let screens = c.input().overlay.map()?.screens;
            screens
                .iter()
                .any(|s| s.has_cursor && s.device == layout_device(b_id))
                .then_some(())
        });
        wait_for(|| {
            let visitors = b.input().overlay.map()?.visitors;
            (visitors.len() == 2).then_some(())
        });

        // `c`'s motion injects nothing: it lands as a labelled sprite
        // at its position on `b`'s overlay, beside the holder `a`'s
        // floor sprite riding the real cursor.
        let before = b.input().injector.injected().len();
        c.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta {
                dx: 10,
                dy: 0,
            }));
        wait_for(|| {
            b.input()
                .overlay
                .guests()
                .last()
                .is_some_and(|set| {
                    let guest = set.iter().find(|g| g.device == layout_device(c.id()));
                    let holder = set.iter().find(|g| g.device == layout_device(a_id));
                    set.len() == 2
                        && guest.is_some_and(|g| {
                            !g.floor && g.x == 2510 && g.y == 300 && !g.name.is_empty()
                        })
                        && holder.is_some_and(|g| g.floor && !g.name.is_empty())
                })
                .then_some(())
        });
        // A guest's key never reaches the injector either.
        c.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::Key {
                scan_code: 30,
                vk: 0x41,
                extended: false,
                down: true,
            }));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(b.input().injector.injected().len(), before);

        // The floor holder's input still lands meanwhile.
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 1, dy: 0 }));
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2006, y: 100 })
                .then_some(())
        });

        // `c` backs out: its leg and sprite end; `a`'s floor sprite
        // stays on the real cursor.
        c.input().capture.push_event(CaptureEvent::PanicHotkey);
        c.wait(|s| s.control == ControlState::Local);
        wait_for(|| {
            b.input()
                .overlay
                .guests()
                .last()
                .is_some_and(|set| {
                    set.len() == 1 && set[0].device == layout_device(a_id) && set[0].floor
                })
                .then_some(())
        });
        assert_eq!(b.snap().control, ControlState::ControlledBy(a_id));
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 1, dy: 0 }));
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2007, y: 100 })
                .then_some(())
        });
    }

    /// ADR 0011 wire gate: a controller that never advertised
    /// `Capabilities::FLOOR` cannot decode `Floor` rulings — one frame
    /// would end its input channel at the decode. The target filters
    /// rulings for such peers, so a pre-floor build keeps a plain
    /// single-leg session.
    #[test]
    fn floor_rulings_skipped_for_peer_without_floor_support() {
        use crate::engine::LOCAL_CAPABILITIES;
        use yoink_platform::{CaptureEvent, InputEvent};

        // `a` advertises a pre-floor hello: every capability but FLOOR.
        let a = Device::spawn_with_input("ctl-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        a.send(Command::SetCapabilities(Capabilities(
            LOCAL_CAPABILITIES.0 | Capabilities::INPUT.0,
        )));
        a.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        a.wait(|s| s.room == RoomState::Hosting);
        let b = Device::spawn_with_input("ctl-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
        linked_room(&a, &b);
        start_session(&a, &b);

        // An unfiltered `Floor` would have failed `a`'s decode and
        // ended the leg; the session stays healthy and its motion
        // still injects.
        a.clock.advance(Duration::from_millis(300));
        b.clock.advance(Duration::from_millis(300));
        assert_eq!(a.snap().control, ControlState::Controlling(b.id()));
        assert_eq!(b.snap().control, ControlState::ControlledBy(a.id()));
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2005, y: 100 })
                .then_some(())
        });
    }

    /// §1.10 end to end: real motion over the linked edge — the hook's
    /// position then a raw outward delta — fires the trigger, and the
    /// session starts on both sides. Pushing the virtual cursor back
    /// over the target's linked edge is the homeward crossing.
    #[test]
    fn headless_edge_push_starts_and_ends_a_control_session() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        let (a_id, b_id) = (a.id(), b.id());
        let push = |event| a.input().capture.push_event(CaptureEvent::Input(event));

        push(InputEvent::MouseMove { x: 1919, y: 540 });
        push(InputEvent::MouseDelta { dx: 4, dy: 0 });

        a.wait(|s| s.control == ControlState::Controlling(b_id));
        b.wait(|s| s.control == ControlState::ControlledBy(a_id));
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Swallow)
        );
        // `vpos` anchored at the mapped entry, 2 px inside b1's left edge.
        push(InputEvent::MouseDelta { dx: 1, dy: 0 });
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 1923, y: 540 })
                .then_some(())
        });

        // Inward past the re-arm distance, then back over b1's left
        // edge: home, at the mapped re-entry.
        push(InputEvent::MouseDelta { dx: 30, dy: 0 });
        // Queued deltas coalesce: let the inward move land first.
        wait_for(|| {
            b.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 1953, y: 540 })
                .then_some(())
        });
        push(InputEvent::MouseDelta { dx: -60, dy: 0 });
        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        assert!(
            a.input()
                .cursor
                .calls()
                .contains(&CursorCall::ShownAt(PxPoint { x: 1918, y: 540 }))
        );
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Observe)
        );
    }

    /// The lock-cursor hotkey suppresses crossings (§1.10). The toggle
    /// rides the same capture queue as the motion, so once the unlock is
    /// visible the locked push has been processed.
    #[test]
    fn headless_locked_cursor_does_not_cross() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        let b_id = b.id();
        let capture = &a.input().capture;

        capture.push_event(CaptureEvent::LockCursorToggled);
        a.wait(|s| s.cursor_locked);
        capture.push_event(CaptureEvent::Input(InputEvent::MouseMove {
            x: 1919,
            y: 540,
        }));
        capture.push_event(CaptureEvent::Input(InputEvent::MouseDelta {
            dx: 30,
            dy: 0,
        }));
        capture.push_event(CaptureEvent::LockCursorToggled);
        let unlocked = a.wait(|s| !s.cursor_locked);

        assert_eq!(unlocked.control, ControlState::Local);
        assert_eq!(capture.modes(), [CaptureMode::Observe]);
        assert_eq!(b.snap().control, ControlState::Local);

        // Unlocked, the very same push crosses.
        capture.push_event(CaptureEvent::Input(InputEvent::MouseDelta {
            dx: 30,
            dy: 0,
        }));
        a.wait(|s| s.control == ControlState::Controlling(b_id));
    }

    /// The target advertises no INPUT capability (no input stack), so
    /// it runs no acceptor: the controller's `OpenInput` ends the
    /// attempt at once — `Local` with `ControlRefused` — instead of
    /// hanging for `CHANNEL_OPEN_TIMEOUT`, and the canonical link it
    /// would have ridden is untouched (phase-3 §1.1, §1.7).
    #[test]
    fn input_refused_without_capability_keeps_the_link() {
        let a = Device::spawn_with_input("ref-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        a.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        a.wait(|s| s.room == RoomState::Hosting);
        // b has no input stack: its `Hello` never advertises INPUT. The
        // link is laid so `link_admits` can't end the attempt first —
        // the refusal must come from the channel open itself.
        let b = Device::spawn_with_displays("ref-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
        linked_room(&a, &b);
        let b_id = b.id();

        a.send(Command::SimulateCrossing {
            target: b_id,
            entry: PxPoint { x: 2000, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });

        let refused = a.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::ControlRefused { .. }))
        });
        // The attempt ended on `Local`; the link — and the room — is
        // untouched: b is still online.
        assert_eq!(refused.control, ControlState::Local);
        assert!(
            refused
                .roster
                .iter()
                .any(|m| m.device_id == b_id && m.online)
        );
        assert_eq!(a.input().capture.modes(), [CaptureMode::Observe]);
    }

    /// The target refuses over a live input channel (I9 check 4: its
    /// `allow_control` is off): the `EnterAnswer::Refused` rides back,
    /// the controller lands on `Local` with `ControlRefused`, never
    /// swallowed, and the canonical link stays up.
    #[test]
    fn peer_refusal_over_the_channel_keeps_the_link() {
        let (a, b) = input_room();
        let b_id = b.id();
        b.send(Command::SetAllowControl(false));
        b.wait(|s| !s.settings.allow_control);

        a.send(Command::SimulateCrossing {
            target: b_id,
            entry: PxPoint { x: 2000, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });

        let refused = a.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::ControlRefused { .. }))
        });
        assert_eq!(refused.control, ControlState::Local);
        assert!(
            refused
                .roster
                .iter()
                .any(|m| m.device_id == b_id && m.online)
        );
        assert_eq!(a.input().capture.modes(), [CaptureMode::Observe]);
        assert_eq!(b.snap().control, ControlState::Local);
    }

    /// The panic hotkey mid-session (I2): both ends land on `Local` —
    /// capture restores, the cursor comes back at the recorded `home`,
    /// the target's held input is released.
    #[test]
    fn panic_hotkey_ends_the_session_on_both_sides() {
        use yoink_platform::CaptureEvent;

        let (a, b) = input_room();
        start_session(&a, &b);

        a.input().capture.push_event(CaptureEvent::PanicHotkey);

        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        // `end_all`'s restore ran on the controller; `end_controlled`
        // released on the target.
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Observe)
        );
        assert!(
            a.input()
                .cursor
                .calls()
                .contains(&CursorCall::ShownAt(PxPoint { x: 1900, y: 100 }))
        );
        assert!(b.input().injector.releases() > 0);
    }

    /// The owner's map: the PC whose cursor is away sees the room with a
    /// dot that moves with it, its own screen marked; the visited one
    /// sees only who is there; at home there is nothing.
    #[test]
    fn the_map_follows_the_cursor_and_goes_with_the_session() {
        use yoink_platform::{CaptureEvent, InputEvent, MapPlacement};

        let (a, b) = input_room();
        assert_eq!(a.input().overlay.map(), None);
        start_session(&a, &b);
        let on_a = wait_for(|| a.input().overlay.map());
        assert_eq!(a.input().overlay.placements(), [MapPlacement::TopCentre]);
        let screens: Vec<_> = on_a
            .screens
            .iter()
            .map(|s| (s.device, s.own, s.has_cursor))
            .collect();
        assert_eq!(
            screens,
            [
                (layout_device(a.id()), true, false),
                (layout_device(b.id()), false, true)
            ]
        );
        assert!(on_a.visitors.is_empty());

        let on_b = wait_for(|| b.input().overlay.map());
        assert!(on_b.screens.is_empty() && on_b.cursor.is_none());
        assert_eq!(on_b.visitors.len(), 1);
        assert_eq!(on_b.visitors[0].device, layout_device(a.id()));
        assert_eq!(on_b.visitors[0].color, on_a.color);

        // From x 2000 to 2880: the middle of `b1` (1920 to 3840).
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta {
                dx: 880,
                dy: 440,
            }));
        wait_for(|| {
            let (x, y) = a.input().overlay.map()?.cursor?;
            ((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01).then_some(())
        });

        // `b`'s cursor crosses too: each sees both.
        cross_back(&b, &a);
        let both = wait_for(|| b.input().overlay.map().filter(|m| !m.screens.is_empty()));
        assert_eq!(both.visitors.len(), 1);
        wait_for(|| a.input().overlay.map().filter(|m| m.visitors.len() == 1));

        a.input().capture.push_event(CaptureEvent::PanicHotkey);
        b.input().capture.push_event(CaptureEvent::PanicHotkey);
        wait_for(|| {
            let gone = a.input().overlay.map().is_none() && b.input().overlay.map().is_none();
            gone.then_some(())
        });
    }

    /// Rearranging the room under a live session rearranges the map.
    #[test]
    fn the_map_follows_the_layout() {
        let (a, b) = input_room();
        start_session(&a, &b);
        let first = || Some(a.input().overlay.map()?.screens.first()?.device);
        assert_eq!(wait_for(first), layout_device(a.id()));
        let converged = a.snap();
        let mut moved = converged.layout.clone();
        moved.positions.get_mut(&layout_device(a.id())).unwrap().x += 2000.0;
        a.send(Command::ReplaceLayout {
            base_revision: converged.layout.revision,
            layout: moved,
        });
        wait_for(|| first().filter(|d| *d == layout_device(b.id())));
    }

    /// §1.6: the grant hides the cursor under the shim and parks it; a
    /// homeward crossing brings it back at the mapped exit point — in
    /// that order, with nothing left hidden.
    #[test]
    fn headless_return_restores_cursor_at_exit_point() {
        let (a, b) = input_room();
        start_session(&a, &b);
        let exit = PxPoint { x: 1910, y: 500 };

        a.send(Command::SimulateCrossing {
            target: a.id(),
            entry: exit,
            at: PxPoint { x: 2000, y: 500 },
        });

        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        assert_eq!(
            a.input().cursor.calls(),
            [
                CursorCall::Hidden,
                CursorCall::Parked,
                CursorCall::Hidden,
                CursorCall::Parked,
                CursorCall::ShownAt(exit)
            ]
        );
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Observe)
        );
    }

    /// §1.11 end to end: a key and a button held across the crossing
    /// and released while `Remote`: the local OS never saw their ups, so
    /// the return injects both locally, the button at the exit point rather
    /// than dragging the restored cursor back. The key's release reaches the
    /// target; the button's does not, since nobody pressed it there.
    #[test]
    fn headless_return_releases_keys_and_buttons_held_across_the_crossing() {
        use yoink_platform::{CaptureEvent, InputEvent, MouseButton};

        let (a, b) = input_room();
        let key = |down| InputEvent::Key {
            scan_code: 0x2a,
            vk: 0xa0,
            extended: false,
            down,
        };
        let button = |down| InputEvent::MouseButton {
            button: MouseButton::Left,
            down,
            x: 1919,
            y: 100,
        };
        let push = |event| a.input().capture.push_event(CaptureEvent::Input(event));
        push(key(true));
        push(button(true));
        // The capture queue is FIFO: once the toggle behind the downs
        // shows, the machine has mirrored both.
        a.input()
            .capture
            .push_event(CaptureEvent::LockCursorToggled);
        a.wait(|s| s.cursor_locked);
        a.send(Command::SetCursorLocked(false));
        a.wait(|s| !s.cursor_locked);
        start_session(&a, &b);

        push(key(false));
        push(button(false));
        wait_for(|| {
            let injected = b.input().injector.injected();
            injected.contains(&key(false)).then_some(())
        });
        let exit = PxPoint { x: 1910, y: 500 };
        a.send(Command::SimulateCrossing {
            target: a.id(),
            entry: exit,
            at: PxPoint { x: 2000, y: 500 },
        });

        a.wait(|s| s.control == ControlState::Local);
        let on_b = b.input().injector.injected();
        assert!(
            !on_b
                .iter()
                .any(|e| matches!(e, InputEvent::MouseButton { .. }))
        );
        assert_eq!(
            a.input().injector.injected(),
            [
                key(false),
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: false,
                    x: exit.x,
                    y: exit.y,
                },
            ]
        );
    }

    /// I10: an engine shut down mid-session leaves no hidden cursor —
    /// shutdown ends the leg, which shows the cursor at `home` before
    /// the input stack is dropped.
    #[test]
    fn headless_shutdown_mid_session_shows_the_cursor() {
        let (a, b) = input_room();
        start_session(&a, &b);
        let Device {
            core,
            events,
            input,
            ..
        } = a;

        drop(core);
        wait_closed(&events);

        let input = input.expect("spawned with input");
        assert_eq!(
            input.cursor.calls().last(),
            Some(&CursorCall::ShownAt(PxPoint { x: 1900, y: 100 }))
        );
        assert_eq!(input.capture.modes().last(), Some(&CaptureMode::Observe));
        drop(b);
    }

    /// A session notification on the target (§1.14) ends its
    /// `ControlledBy` leg and sends `Leave` on the channel the
    /// controller opened — the controller's `on_leave` runs the same
    /// restore path.
    #[test]
    fn session_event_on_the_target_ends_the_session() {
        use yoink_platform::SessionEvent;

        let (a, b) = input_room();
        start_session(&a, &b);

        b.input().session_events.push_event(SessionEvent::Locked);

        b.wait(|s| s.control == ControlState::Local);
        a.wait(|s| s.control == ControlState::Local);
        assert!(b.input().injector.releases() > 0);
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Observe)
        );
    }

    /// A session notification on the controller (§1.14, I1): `Locked`
    /// while `Remote` ends the leg fail-open — capture back to
    /// `Observe`, the cursor shown at `home` — and the `Leave` it sends
    /// releases the target's held input.
    #[test]
    fn headless_session_event_ends_control_fail_open() {
        use yoink_platform::SessionEvent;

        let (a, b) = input_room();
        start_session(&a, &b);

        a.input().session_events.push_event(SessionEvent::Locked);

        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Observe)
        );
        assert_eq!(
            a.input().cursor.calls().last(),
            Some(&CursorCall::ShownAt(PxPoint { x: 1900, y: 100 }))
        );
        assert!(b.input().injector.releases() > 0);
    }

    /// Alpha finding: Win+L's Win key-up happens on the secure desktop,
    /// invisible to the hooks. The phantom Win must not ride the next
    /// crossing's `held_mods` into the target, and the hooks' own held
    /// set (the panic hotkey's exact match, I2) is reset too.
    #[test]
    fn win_released_on_the_lock_screen_does_not_reach_the_next_target() {
        use yoink_platform::{CaptureEvent, InputEvent, SessionEvent};

        let (a, b) = input_room();
        let b_id = b.id();
        let capture = &a.input().capture;
        let win = InputEvent::Key {
            scan_code: 0x5b,
            vk: 0x5b,
            extended: true,
            down: true,
        };
        capture.push_event(CaptureEvent::Input(win));
        // Same queue as the key: once the lock shows, the key landed.
        capture.push_event(CaptureEvent::LockCursorToggled);
        a.wait(|s| s.cursor_locked);
        capture.push_event(CaptureEvent::LockCursorToggled);
        a.wait(|s| !s.cursor_locked);
        a.input().session_events.push_event(SessionEvent::Locked);
        a.input().session_events.push_event(SessionEvent::Unlocked);
        wait_for(|| (capture.forgets() >= 2).then_some(()));

        capture.push_event(CaptureEvent::Input(InputEvent::MouseMove {
            x: 1919,
            y: 540,
        }));
        capture.push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 4, dy: 0 }));
        b.wait(|s| s.control == ControlState::ControlledBy(a.id()));
        a.wait(|s| s.control == ControlState::Controlling(b_id));
        assert!(
            !b.input().injector.injected().iter().any(|e| matches!(
                e,
                InputEvent::Key {
                    vk: 0x5b,
                    down: true,
                    ..
                }
            )),
            "a phantom Win was injected on the target"
        );
    }

    /// Alpha finding: a device that left the room keeps its layout nodes
    /// and links; pushing at that edge must not try to enter it (the
    /// alpha raised a refusal naming a raw device id on every push).
    #[test]
    fn edge_toward_a_device_that_left_does_not_cross() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        b.send(Command::LeaveRoom);
        a.wait(|s| s.roster.iter().all(|m| m.device_id != b.id() || !m.online));
        let capture = &a.input().capture;
        capture.push_event(CaptureEvent::Input(InputEvent::MouseMove {
            x: 1919,
            y: 540,
        }));
        capture.push_event(CaptureEvent::Input(InputEvent::MouseDelta {
            dx: 30,
            dy: 0,
        }));
        // Barrier on the same queue: the push has been handled.
        capture.push_event(CaptureEvent::LockCursorToggled);
        let after = a.wait(|s| s.cursor_locked);
        assert_eq!(after.control, ControlState::Local);
        assert!(
            !after
                .notices
                .iter()
                .any(|n| matches!(n, Notice::ControlRefused { .. })),
            "{:?}",
            after.notices
        );
        assert_eq!(capture.modes(), [CaptureMode::Observe]);
    }

    /// Alpha finding: a refusing target was re-asked on every outward
    /// delta, stacking a banner per push. One refusal, one banner; the
    /// cooldown keeps further pushes from asking again.
    #[test]
    fn refused_crossing_raises_one_banner_and_cools_down() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (a, b) = input_room();
        b.send(Command::SetAllowControl(false));
        b.wait(|s| !s.settings.allow_control);
        let capture = &a.input().capture;
        capture.push_event(CaptureEvent::Input(InputEvent::MouseMove {
            x: 1919,
            y: 540,
        }));
        capture.push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 4, dy: 0 }));
        a.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::ControlRefused { .. }))
        });
        for _ in 0..10 {
            // Inward then outward again: the trigger re-arms each time.
            capture.push_event(CaptureEvent::Input(InputEvent::MouseDelta {
                dx: -1,
                dy: 0,
            }));
            capture.push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 4, dy: 0 }));
        }
        capture.push_event(CaptureEvent::LockCursorToggled);
        let after = a.wait(|s| s.cursor_locked);
        let refusals = after
            .notices
            .iter()
            .filter(|n| matches!(n, Notice::ControlRefused { .. }))
            .count();
        assert_eq!(refusals, 1, "{:?}", after.notices);
        assert_eq!(after.control, ControlState::Local);
    }

    /// Started inside a remote (RDP) session (§1.14 edge case): the
    /// snapshot says so, the user is told once, the hooks are never
    /// installed and nothing is ever injected — a crossing into it is
    /// refused because it advertises no INPUT capability.
    #[test]
    fn remote_session_at_startup_keeps_input_off() {
        use yoink_testkit::FakeSessionEvents;

        let a = Device::spawn_with_input("rdp-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        a.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        a.wait(|s| s.room == RoomState::Hosting);
        let rdp = FakeInput {
            session_events: FakeSessionEvents::new(true),
            ..FakeInput::new()
        };
        let b = Device::spawn_parts(
            TestDir::new("rdp-b"),
            Arc::new(FakeClock::new(NOW)),
            Some(Arc::new(FakeDisplays::new(vec![monitor(
                "b1", 1920, 0, 3840, 1080,
            )]))),
            Some(rdp),
        );
        let started = b.wait(|s| s.remote_session);
        assert!(started.notices.contains(&Notice::RemoteSessionUnsupported));
        assert_eq!(b.input().capture.starts(), 0);
        assert!(b.input().capture.modes().is_empty());
        assert!(!a.snap().remote_session);

        linked_room(&a, &b);
        a.send(Command::SimulateCrossing {
            target: b.id(),
            entry: PxPoint { x: 2000, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });
        let refused = a.wait(|s| {
            s.notices
                .iter()
                .any(|n| matches!(n, Notice::ControlRefused { .. }))
        });
        assert_eq!(refused.control, ControlState::Local);
        assert_eq!(b.snap().control, ControlState::Local);
        assert!(b.input().injector.injected().is_empty());
        assert_eq!(b.input().capture.starts(), 0);
    }

    /// A link that dies mid-session needs no `Leave`: `ControlDown`
    /// (and the dead channel's `InputDown`) drive `on_link_down` and
    /// both ends land on `Local` fail-open (§1.12).
    #[test]
    fn link_loss_mid_session_ends_both_legs() {
        let (a, b) = input_room();
        start_session(&a, &b);

        a.send(Command::SimulateLinkLoss);

        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Observe)
        );
        assert!(b.input().injector.releases() > 0);
    }

    /// The input channel dies mid-session while the canonical link
    /// lives (T4b review: `InputDown` reaches the machine): the
    /// controller's handles drop, both sides see `InputDown` for the
    /// channel that carried the leg, and both land on `Local`
    /// fail-open — the room and the link are untouched.
    #[test]
    fn input_channel_down_mid_session_returns_both_to_local() {
        let (a, b) = input_room();
        start_session(&a, &b);
        let (a_id, b_id) = (a.id(), b.id());

        a.send(Command::DropInputChannels { peer: b_id });

        a.wait(|s| s.control == ControlState::Local);
        b.wait(|s| s.control == ControlState::Local);
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Observe)
        );
        assert!(b.input().injector.releases() > 0);
        // Only the channel ended: both still see each other online.
        let online =
            |s: &Snapshot, peer: DeviceId| s.roster.iter().any(|m| m.device_id == peer && m.online);
        assert!(online(&a.snap(), b_id) && online(&b.snap(), a_id));
        assert_eq!(a.snap().room, RoomState::Hosting);
        assert_eq!(b.snap().room, RoomState::Joined);
    }

    /// Per-channel identity (T4b review): an `InputDown` naming a
    /// channel that a newer one already replaced — same conn, same
    /// direction — leaves the newer handle in place; only the matching
    /// id tears its handle down.
    #[test]
    fn stale_input_down_leaves_the_newer_channel_alone() {
        let dir = TestDir::new("stale-indown");
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut engine = local_engine(&dir);
        let peer = trusted(9).device_id;
        let stable_id = 42;
        let channel = |channel_id: u64, opened: bool| test_input_session(channel_id, opened);
        let (writer, _outbox) = tokio::sync::mpsc::channel(1);
        engine.sessions.insert(
            peer,
            super::Session {
                stable_id,
                writer,
                capabilities: Capabilities::default(),
                told_code: None,
                input_in: Some(channel(20, false)),
                input_out: Some(channel(11, true)),
                input_pending: std::collections::VecDeque::new(),
                in_session: Some(3),
                out_session: Some(4),
                motion_seq: 0,
                out_meter: None,
            },
        );
        let ids = |engine: &super::Engine| {
            let s = &engine.sessions[&peer];
            (
                s.input_out.as_ref().map(|i| i.channel_id),
                s.input_in.as_ref().map(|i| i.channel_id),
            )
        };

        // Channel 10 was ours before 11 replaced it: stale.
        engine.input_channel_down(peer, stable_id, 10, true, Some(4));
        assert_eq!(ids(&engine), (Some(11), Some(20)));
        // The same id on the other conn (a replaced link): ignored.
        engine.input_channel_down(peer, stable_id + 1, 11, true, Some(4));
        assert_eq!(ids(&engine), (Some(11), Some(20)));
        // An id matching the other direction's handle only: ignored.
        engine.input_channel_down(peer, stable_id, 20, true, Some(3));
        assert_eq!(ids(&engine), (Some(11), Some(20)));
        // The live ids end exactly their own handles.
        engine.input_channel_down(peer, stable_id, 11, true, Some(4));
        assert_eq!(ids(&engine), (None, Some(20)));
        assert_eq!(engine.sessions[&peer].out_session, None);
        engine.input_channel_down(peer, stable_id, 20, false, Some(3));
        assert_eq!(ids(&engine), (None, None));
        assert_eq!(engine.sessions[&peer].in_session, None);
    }

    fn test_input_session(channel_id: u64, opened: bool) -> super::net::InputSession {
        let (writer, _outbox) = tokio::sync::mpsc::channel(1);
        let (motion, _rx) = tokio::sync::watch::channel(MotionDatagram::new(0, 0, 0, 0));
        super::net::InputSession {
            channel_id,
            opened,
            writer,
            motion,
            meter: Default::default(),
            ping_tag: opened.then(|| Arc::new(std::sync::atomic::AtomicU32::new(0))),
        }
    }

    /// ADR 0014: a leg's end does not reap the channel — the stored
    /// `input_out` survives `reap_input_channels` so the next `Enter`
    /// rides the live channel instead of paying a fresh open; a dead
    /// channel still clears on `InputDown`.
    #[test]
    fn warm_input_channel_survives_leg_end() {
        let dir = TestDir::new("warm-channel");
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut engine = local_engine(&dir);
        engine.control = Some(crate::control::ControlMachine::new(trusted(1).device_id));
        let peer = trusted(9).device_id;
        let stable_id = 42;
        let (writer, _outbox) = tokio::sync::mpsc::channel(1);
        engine.sessions.insert(
            peer,
            super::Session {
                stable_id,
                writer,
                capabilities: Capabilities::default(),
                told_code: None,
                input_in: Some(test_input_session(20, false)),
                input_out: Some(test_input_session(11, true)),
                input_pending: std::collections::VecDeque::new(),
                in_session: Some(3),
                out_session: Some(4),
                motion_seq: 0,
                out_meter: None,
            },
        );

        // No legs (the machine is `Local`): before ADR 0014 this pass
        // dropped `input_out`.
        engine.reap_input_channels();
        let s = &engine.sessions[&peer];
        assert_eq!(s.input_out.as_ref().map(|i| i.channel_id), Some(11));
        assert_eq!(s.input_in.as_ref().map(|i| i.channel_id), Some(20));
        assert_eq!(s.out_session, Some(4));

        // And the kept channel still tears down on its own InputDown.
        engine.input_channel_down(peer, stable_id, 11, true, Some(4));
        assert!(engine.sessions[&peer].input_out.is_none());
    }

    // ----- member-to-member links (phase-3 §1.13) -----

    /// Joins every member into `host`'s room, then waits until every
    /// device's display map carries every member's monitor — what a
    /// layout link needs on both ends.
    fn join_all(host: &Device, members: &[&Device]) {
        for member in members {
            join_and_approve(host, member, false);
        }
        for device in members.iter().copied().chain([host]) {
            for member in members {
                if member.id() != device.id() {
                    device.wait(|s| !reported_monitors(s, member.id()).is_empty());
                }
            }
        }
    }

    /// The host lays `links` and every device adopts them unbroken.
    fn lay_links(host: &Device, members: &[&Device], links: Vec<yoink_layout::Link>) {
        let count = links.len();
        let current = host.snap();
        let mut layout = current.layout.clone();
        layout.links = links;
        host.send(Command::ReplaceLayout {
            base_revision: current.layout.revision,
            layout,
        });
        for device in members.iter().copied().chain([host]) {
            device.wait(|s| s.layout.links.len() == count && s.broken_links.is_empty());
        }
    }

    /// A displays-only host with two input-capable members, `a` on the
    /// left and `c` on the right, linked `m0 ↔ m1` — a crossing between
    /// them needs a link neither has with the host.
    fn member_pair(label: &str) -> (Device, Device, Device) {
        use yoink_layout::Side;

        let host = host_with(vec![monitor("h1", 0, 2000, 1920, 3080)]);
        let a =
            Device::spawn_with_input(&format!("{label}-a"), vec![monitor("m0", 0, 0, 1920, 1080)]);
        let c = Device::spawn_with_input(
            &format!("{label}-c"),
            vec![monitor("m1", 1920, 0, 3840, 1080)],
        );
        join_all(&host, &[&a, &c]);
        let ac = link(1, a.id(), "m0", Side::Right, c.id(), "m1", Side::Left);
        lay_links(&host, &[&a, &c], vec![ac]);
        (host, a, c)
    }

    /// Roster-scoped lifetime (§1.13, §1.12): every room change runs the
    /// prune, and a device that is not a joined member — here it starts
    /// hosting, as a promotion would make it — keeps no member link.
    #[test]
    fn peer_links_dropped_when_no_longer_a_joined_member() {
        let dir = TestDir::new("mesh-prune");
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut engine = local_engine(&dir);
        let peer = trusted(5);
        engine
            .peer_links
            .insert(peer.device_id, super::mesh::PeerLink::new(peer.cert_fp));

        engine.create_room("Desk");

        assert_eq!(engine.room_state(), RoomState::Hosting);
        assert!(engine.peer_links.is_empty());
    }

    /// §1.13: two members share no connection until a crossing between
    /// them dials one from the roster's addresses; the session then
    /// runs over it like any other — grant, swallow, motion injected.
    #[test]
    fn headless_member_to_member_enter_dials_peer() {
        use yoink_platform::{CaptureEvent, InputEvent};

        let (_host, a, c) = member_pair("m2m");

        start_session(&a, &c);

        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Swallow)
        );
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        wait_for(|| {
            c.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 2005, y: 100 })
                .then_some(())
        });
    }

    /// Spec accept for T7: A → B → C keeps A the controller and A
    /// reaches C over its own link, not through B; B is released only
    /// once C granted (§1.7 hop ordering). B hosts, so A → B rides the
    /// host link and A → C needs a member-to-member link.
    #[test]
    fn headless_hop_a_to_b_to_c_keeps_single_controller() {
        use yoink_layout::Side;
        use yoink_platform::{CaptureEvent, InputEvent};

        let b = Device::spawn_with_input("hop-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
        b.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        b.wait(|s| s.room == RoomState::Hosting);
        let a = Device::spawn_with_input("hop-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
        let c = Device::spawn_with_input("hop-c", vec![monitor("c1", 3840, 0, 5760, 1080)]);
        join_all(&b, &[&a, &c]);
        let (a_id, b_id, c_id) = (a.id(), b.id(), c.id());
        // A pure A–B–C chain: C grants A over B's link alone (ADR 0010).
        lay_links(
            &b,
            &[&a, &c],
            vec![
                link(1, a_id, "a1", Side::Right, b_id, "b1", Side::Left),
                link(2, b_id, "b1", Side::Right, c_id, "c1", Side::Left),
            ],
        );
        start_session(&a, &b);

        a.send(Command::SimulateCrossing {
            target: c_id,
            entry: PxPoint { x: 3842, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });

        a.wait(|s| s.control == ControlState::Controlling(c_id));
        c.wait(|s| s.control == ControlState::ControlledBy(a_id));
        b.wait(|s| s.control == ControlState::Local);
        assert!(b.input().injector.releases() > 0);
        // A never gave control up: still swallowing, cursor still hidden.
        assert_eq!(
            a.input().capture.modes().last(),
            Some(&CaptureMode::Swallow)
        );
        assert!(
            !a.input()
                .cursor
                .calls()
                .iter()
                .any(|call| matches!(call, CursorCall::ShownAt(_)))
        );
        // A's motion reaches C directly: B is out of the session.
        a.input()
            .capture
            .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 0 }));
        wait_for(|| {
            c.input()
                .injector
                .injected()
                .contains(&InputEvent::MouseMove { x: 3847, y: 100 })
                .then_some(())
        });
        assert_eq!(b.snap().control, ControlState::Local);
    }

    /// Both members cross toward each other at once, so both dial: the
    /// two connections resolve to one canonical link both sides agree
    /// on — a session then works in each direction, which needs the
    /// controller's channel on the very conn the target holds. ADR
    /// 0013: when both `Enter`s are granted the race now settles as
    /// `Mutual` — each device controls the other.
    #[test]
    fn headless_peer_link_dual_dial_single_canonical() {
        let (_host, a, c) = member_pair("dual");
        let (a_id, c_id) = (a.id(), c.id());
        let settled = |s: &Snapshot| {
            matches!(
                s.control,
                ControlState::Controlling(_)
                    | ControlState::ControlledBy(_)
                    | ControlState::Mutual { .. }
            ) || s.notices.iter().any(|n| {
                matches!(
                    n,
                    Notice::ControlRefused { .. } | Notice::ControlBusy { .. }
                )
            })
        };

        a.send(Command::SimulateCrossing {
            target: c_id,
            entry: PxPoint { x: 2000, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });
        c.send(Command::SimulateCrossing {
            target: a_id,
            entry: PxPoint { x: 1800, y: 100 },
            at: PxPoint { x: 2000, y: 100 },
        });
        a.wait(settled);
        c.wait(settled);
        // Whatever the race left — refusals, one session, a mutual
        // pair or an `Enter` still in flight — ends: a homeward
        // crossing tears down the outgoing side (an in-flight `Enter`
        // included), and the peer's own homeward ends the remaining
        // leg on this side.
        for (device, id) in [(&a, a_id), (&c, c_id)] {
            if matches!(
                device.snap().control,
                ControlState::Controlling(_)
                    | ControlState::Entering(_)
                    | ControlState::Mutual { .. }
            ) {
                device.send(Command::SimulateCrossing {
                    target: id,
                    entry: PxPoint { x: 100, y: 100 },
                    at: PxPoint { x: 100, y: 100 },
                });
            }
        }
        a.wait(|s| s.control == ControlState::Local);
        c.wait(|s| s.control == ControlState::Local);

        start_session(&a, &c);
        a.send(Command::SimulateCrossing {
            target: a_id,
            entry: PxPoint { x: 1900, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });
        a.wait(|s| s.control == ControlState::Local);
        c.wait(|s| s.control == ControlState::Local);
        c.send(Command::SimulateCrossing {
            target: a_id,
            entry: PxPoint { x: 1800, y: 100 },
            at: PxPoint { x: 2000, y: 100 },
        });
        c.wait(|s| s.control == ControlState::Controlling(a_id));
        a.wait(|s| s.control == ControlState::ControlledBy(c_id));
    }

    /// A member that cannot be reached: the dial never lands, and the
    /// `ENTER_DEADLINE_MS` budget ends the attempt on `Local` with a
    /// notice — capture observed throughout, the cursor never hidden.
    #[test]
    fn headless_unreachable_peer_enter_times_out() {
        let (_host, a, c) = member_pair("unreach");
        let c_id = c.id();
        // a refuses every link to c, so its dials never stand up while
        // the host still lists c online.
        a.send(Command::SimulateBlock {
            peer: c_id,
            blocked: true,
        });

        a.send(Command::SimulateCrossing {
            target: c_id,
            entry: PxPoint { x: 2000, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });
        a.wait(|s| s.control == ControlState::Entering(c_id));
        // Short of the deadline the attempt still waits, unswallowed.
        a.clock
            .advance(Duration::from_millis(crate::control::ENTER_DEADLINE_MS - 1));
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(a.snap().control, ControlState::Entering(c_id));

        a.clock.advance(Duration::from_millis(1));
        let ended = a.wait(|s| {
            s.control == ControlState::Local
                && s.notices
                    .iter()
                    .any(|n| matches!(n, Notice::ControlRefused { .. }))
        });
        assert_eq!(ended.control, ControlState::Local);
        assert_eq!(a.input().capture.modes(), [CaptureMode::Observe]);
        // Hidden for the attempt, restored where the hand left it.
        assert_eq!(
            a.input().cursor.calls(),
            [
                CursorCall::Hidden,
                CursorCall::Parked,
                CursorCall::ShownAt(PxPoint { x: 1900, y: 100 })
            ]
        );
        assert_eq!(c.snap().control, ControlState::Local);
    }

    // ----- graceful handover (host migration, HM-T3; ADR 0009 §1.11) -----

    /// The host leaves and the first migration member hosts at once —
    /// well inside the 2 s the members get to find it (§1.11).
    #[test]
    fn headless_host_leave_hands_over_within_two_seconds() {
        let host = host();
        let first = Device::spawn("first");
        let second = Device::spawn("second");
        join_and_approve(&host, &first, false);
        join_and_approve(&host, &second, false);
        // The reclaim marker sits in the host's saved rooms.
        assert!(
            host.snap()
                .saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id())
        );

        host.send(Command::LeaveRoom);
        host.wait(|s| s.room == RoomState::Idle);
        let now_hosting = first.wait(|s| s.room == RoomState::Hosting);
        assert!(now_hosting.notices.contains(&Notice::NowHosting));
        let moved = second.wait(|s| {
            s.room == RoomState::Joined
                && s.roster
                    .iter()
                    .any(|m| m.is_host && m.device_id == first.id())
        });
        assert!(
            moved
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostChanged { .. }))
        );
        // Nobody was asked to approve anything and the marker survived
        // the leave for the original host's reclaim.
        assert!(first.snap().pending_joins.is_empty());
        assert!(second.snap().pending_joins.is_empty());
        assert!(
            host.snap()
                .saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id())
        );
    }

    /// `CloseRoom` keeps today's behaviour: every member is closed out
    /// and goes Idle, nobody falls over, and the marker is gone.
    #[test]
    fn headless_close_room_returns_everyone_to_idle() {
        let host = host();
        let first = Device::spawn("first");
        let second = Device::spawn("second");
        join_and_approve(&host, &first, false);
        join_and_approve(&host, &second, false);

        host.send(Command::CloseRoom);
        host.wait(|s| s.room == RoomState::Idle);
        for member in [&first, &second] {
            let closed = member.wait(|s| s.room == RoomState::Idle);
            assert!(closed.notices.contains(&Notice::RoomClosedByHost));
            assert!(closed.roster.is_empty());
            // Nobody promoted: the room is closed, not handed over.
            assert!(!closed.notices.contains(&Notice::NowHosting));
        }
        assert!(
            !host
                .snap()
                .saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id())
        );
    }

    /// A device the original host remembered is admitted by the
    /// successor without a prompt (ADR 0009 §1.10).
    #[test]
    fn headless_inherited_remembered_device_admitted_without_prompt() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);
        let remembered = Device::spawn("remembered");
        join_and_approve(&host, &remembered, true);
        remembered.send(Command::LeaveRoom);
        remembered.wait(|s| s.room == RoomState::Idle);

        host.send(Command::LeaveRoom);
        member.wait(|s| s.room == RoomState::Hosting);
        host.wait(|s| s.room == RoomState::Idle);

        // The successor inherits the remembered set; the remembered
        // device pairs with it once and is let in without asking.
        drain(&member.events);
        remembered.send(Command::JoinRoom {
            target: member.address(),
            code: Some(member.code()),
        });
        remembered.wait(|s| s.room == RoomState::Joined);
        member.wait(|s| s.roster.len() == 2);
        assert!(member.snap().pending_joins.is_empty());
        assert!(!drain(&member.events).iter().any(is_join_requested));
    }

    /// The host stepped down — handed the room over — while a joiner
    /// was still pairing: the joiner must not end up trusted or pinned.
    #[test]
    fn headless_pairing_finishing_after_step_down_not_trusted() {
        let dir = TestDir::new("paired-after-step-down");
        let runtime = local_runtime();
        let _context = runtime.enter();
        let mut engine = local_engine(&dir);
        engine.create_room("Desk");
        let room_id = hosted_room(&engine);
        // A migration member is admitted straight into the machine so
        // the leave is a real handover, not an empty-room close.
        let member = trusted(8);
        let peer = member.device_id;
        {
            let room = engine.room.as_mut().unwrap();
            let _ = room.on_control_connected(
                peer,
                vec!["10.0.0.8:1".parse().unwrap()],
                Capabilities::MIGRATION,
            );
            let _ = room.on_control_message(
                peer,
                ControlMessage::JoinRequest {
                    room_id: ANY_ROOM,
                    device: WireDeviceInfo {
                        id: peer,
                        cert_fp: member.cert_fp,
                        name: member.name.clone(),
                    },
                },
            );
            let _ = room.answer_join(peer, true, false).unwrap();
        }
        assert_eq!(engine.room.as_ref().unwrap().roster().len(), 2);
        // A joiner's pairing is still in flight when the host steps down.
        engine.pairings_in_flight += 1;
        engine.leave_room();
        assert_eq!(engine.room_state(), RoomState::Idle);
        // The pairing task pinned the joiner before reporting `Paired`;
        // finishing now must not trust it (§1.7 H2).
        let joiner = trusted(7);
        engine.pins.insert(joiner.cert_fp);
        engine.on_net(super::NetEvent::Paired {
            room_id,
            device_id: joiner.device_id,
            cert_fp: joiner.cert_fp,
            name: joiner.name.clone(),
        });
        assert!(!is_trusted(&engine, &joiner));
        assert!(!engine.pins.contains(&joiner.cert_fp));
        assert_eq!(engine.pairings_in_flight, 0);
    }

    // ----- saved-room join walk and startup reclaim (ADR 0009 §1.9) -----

    /// A member rejoining through its saved room walks the host chain:
    /// the dead recorded host costs one candidate window, then the
    /// acting host lets it back in — no code, no approval (ADR 0009
    /// §1.9).
    #[test]
    fn headless_saved_room_rejoin_walks_fallback_hosts() {
        let host = host();
        let successor = Device::spawn("successor");
        let walker = Device::spawn("walker");
        join_and_approve(&host, &successor, false);
        // Remembered, so the acting host lets it back in without asking.
        join_and_approve(&host, &walker, true);
        // The saved entry carries the chain once the record arrives.
        let snap = walker.wait(|s| {
            s.saved_rooms.iter().any(|r| {
                r.fallback_hosts
                    .iter()
                    .any(|f| f.device_id == successor.id())
            })
        });
        let saved = snap.saved_rooms[0].clone();
        let room_id = saved.room_id;
        assert_eq!(saved.host_device_id, host.id());

        // The walker leaves; the host dies; the successor promotes.
        walker.send(Command::LeaveRoom);
        walker.wait(|s| s.room == RoomState::Idle);
        let Device { core, events, .. } = host;
        drop(core);
        wait_closed(&events);
        successor.wait(|s| s.room == RoomState::Reconnecting);
        successor.clock.advance(Duration::from_secs(3));
        successor.wait(|s| s.room == RoomState::Hosting);
        drain(&walker.events);

        walker.send(Command::JoinRoom {
            target: RoomTarget::Saved(room_id),
            code: None,
        });
        walker.wait(|s| s.room == RoomState::Joining);
        // The recorded host is dead: its candidate window runs out and
        // the walk lands on the successor.
        walker.clock.advance(Duration::from_secs(9));
        let joined = walker.wait(|s| s.room == RoomState::Joined);
        assert_eq!(joined.roster[0].device_id, successor.id());
        assert!(joined.roster[0].is_host);
        assert!(
            joined
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostChanged { .. }))
        );
        // Nobody was ever asked to approve anything.
        assert!(!drain(&successor.events).iter().any(is_join_requested));
        successor.wait(|s| s.roster.iter().all(|m| m.online));
    }

    /// A `create_room` while the quiet startup reclaim still walks the
    /// chain cancels the attempt instead of raising `AlreadyInRoom`
    /// (ADR 0009 §1.9). The new room's marker ends the old claim.
    #[test]
    fn headless_startup_reclaim_cancelled_by_user_create_room() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);
        // Wait until the marker on disk names this device with a chain.
        host.wait(|s| {
            s.saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id() && !r.fallback_hosts.is_empty())
        });
        // Everyone is gone when the device comes back up.
        let Device { core, events, .. } = member;
        drop(core);
        wait_closed(&events);

        let host = host.restart();
        // It looks for its room quietly: it is in none meanwhile.
        host.wait(|s| s.room == RoomState::Idle && s.looking_for.is_some());
        host.send(Command::CreateRoom {
            name: "Other".into(),
        });
        let created = host.wait(|s| s.room == RoomState::Hosting);
        assert_eq!(created.active_room_name.as_deref(), Some("Other"));
        // The cancelled attempt left no notice, and the new room's
        // marker replaced the old room's claim.
        assert!(created.notices.is_empty());
        assert_eq!(created.saved_rooms.len(), 1);
        assert_eq!(created.saved_rooms[0].room_name, "Other");
        assert_eq!(created.saved_rooms[0].host_device_id, host.id());
    }

    /// Nobody else has the room any more: the one that made it opens it again,
    /// without a word (ADR 0025).
    #[test]
    fn headless_a_room_that_nobody_has_is_opened_again() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);
        host.wait(|s| {
            s.saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id() && !r.fallback_hosts.is_empty())
        });
        let _off = member.off();
        let host = host.restart();
        host.wait(|s| s.looking_for.is_some());
        // Every target's window ends; the chain had no other host.
        host.clock.advance(Duration::from_secs(30));
        let hosting = host.wait(|s| s.room == RoomState::Hosting);
        assert!(hosting.notices.is_empty());
        assert_eq!(hosting.active_room_name.as_deref(), Some("Desk"));
        assert_eq!(hosting.roster.len(), 1);
    }

    /// The headline reclaim (ADR 0009 §1.9): the original host restarts
    /// on the same data directory — no command is sent — and quietly
    /// walks its saved host chain back to the room; the acting host
    /// admits it prompt-free and hands the room back. The reclaim walk,
    /// marker and quiet attempt are this task's half; the acting host's
    /// prompt-free reclaim admit and `HostHandover` are T4a's
    /// (`original_host_join_triggers_immediate_handover_back`), so this
    /// runs only once the branches merge.
    #[test]
    fn headless_original_host_reclaims_automatically_on_startup() {
        let host = host();
        let b = Device::spawn("b");
        let c = Device::spawn("c");
        join_and_approve(&host, &b, false);
        join_and_approve(&host, &c, false);
        // The reclaim marker on disk names this device with the chain.
        host.wait(|s| {
            s.saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id() && r.fallback_hosts.len() == 2)
        });

        // The host leaves: `b` takes over by graceful handover.
        host.send(Command::LeaveUntilNextStart);
        b.wait(|s| s.room == RoomState::Hosting);
        c.wait(|s| s.room == RoomState::Joined && s.roster[0].device_id == b.id());

        // A restart on the same data dir sends no command: the marker's
        // quiet walk reaches `b`, which hands the room back.
        let host = host.restart();
        // Members come back online one by one as their links land —
        // wait for the whole roster to be up, not just the promotion.
        let hosting =
            host.wait(|s| s.room == RoomState::Hosting && s.roster.iter().all(|m| m.online));
        assert_eq!(hosting.active_room_name.as_deref(), Some("Desk"));
        assert!(hosting.notices.contains(&Notice::HostingAgain));
        // The acting host is a member again; the other member sees the
        // original host hosting again (the roster is append-only, so it
        // sits at the tail).
        let b_now = b.wait(|s| s.room == RoomState::Joined);
        // It was the host for a moment only, and says so in one sentence.
        assert!(!b_now.notices.contains(&Notice::NowHosting));
        c.wait(|s| {
            s.roster
                .iter()
                .any(|m| m.device_id == host.id() && m.is_host)
        });
    }

    /// The host's program dies and is started again at once, before the
    /// member has given up on it: the room goes on under the same host
    /// without a click on either PC (found on two real PCs, where the
    /// host stayed on its start page).
    #[test]
    fn headless_a_crashed_host_started_again_at_once_keeps_its_room() {
        let host = host();
        let member = Device::spawn("member");
        join_and_approve(&host, &member, false);
        host.wait(|s| {
            s.saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id() && !r.fallback_hosts.is_empty())
        });

        let host = host.restart();
        let hosting = host.wait(|s| {
            s.room == RoomState::Hosting && s.roster.len() == 2 && s.roster.iter().all(|m| m.online)
        });
        assert_eq!(hosting.active_room_name.as_deref(), Some("Desk"));
        assert!(hosting.notices.contains(&Notice::HostingAgain));
        member.wait(|s| s.room == RoomState::Joined && s.roster.iter().all(|m| m.online));
        assert!(member.snap().pending_joins.is_empty());
    }

    /// The layout the acting host committed before handing the room
    /// back reaches the reclaiming original host — revision ≥ the
    /// acting host's last — and is persisted to its `layouts.json`
    /// (ADR 0009 §1.9). Ignored until the T4a hand-back lands, as above.
    #[test]
    fn headless_layout_committed_before_handover_reaches_original_host() {
        let host = host_with(vec![monitor("h1", 0, 0, 1920, 1080)]);
        let member = Device::spawn_with_displays("member", vec![monitor("m1", 0, 0, 1920, 1080)]);
        join_and_approve(&host, &member, false);
        host.wait(|s| s.layout.positions.len() == 2);
        host.wait(|s| {
            s.saved_rooms
                .iter()
                .any(|r| r.host_device_id == host.id() && !r.fallback_hosts.is_empty())
        });
        let paths = host._dir.app_paths();

        // The host leaves; `member` hosts and commits a layout edit.
        host.send(Command::LeaveUntilNextStart);
        member.wait(|s| s.room == RoomState::Hosting);
        let mut edited = member.snap().layout.clone();
        let member_layout = layout_device(member.id());
        let moved = {
            let point = edited.positions.get_mut(&member_layout).unwrap();
            point.x += 50.0;
            *point
        };
        member.send(Command::ReplaceLayout {
            base_revision: member.snap().layout.revision,
            layout: edited,
        });
        let committed = member.wait(|s| {
            s.layout
                .positions
                .get(&member_layout)
                .is_some_and(|p| *p == moved)
        });
        let committed_revision = committed.layout.revision;

        // The original host restarts and reclaims: the committed edit
        // and its revision land on it, and `layouts.json` holds them.
        let host = host.restart();
        let hosting =
            host.wait(|s| s.room == RoomState::Hosting && s.layout.revision >= committed_revision);
        assert_eq!(hosting.layout.positions.get(&member_layout), Some(&moved));
        let stored = crate::persistence::load_layout(&paths, host.clock.as_ref())
            .unwrap()
            .value
            .expect("the reclaimed host persisted the layout");
        assert!(stored.revision >= committed_revision);
        assert_eq!(
            stored
                .positions
                .iter()
                .find(|p| p.device == member.id())
                .map(|p| (p.x, p.y)),
            Some((moved.x, moved.y))
        );
    }
}
