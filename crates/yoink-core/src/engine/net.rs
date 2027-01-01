//! The network tasks the engine spawns (spec 3.3, 3.6).
//!
//! Every task owns its connection and reports to the engine only through
//! [`NetEvent`]s on one channel; no task touches engine state. The engine
//! decides what each event means (for example whether a control message
//! still belongs to the peer's current connection).
//!
//! Tasks keep a clone of their [`PeerConnection`] until their last event
//! is queued, and [`NetEvent::ControlDown`] carries one, so a connection's
//! `stable_id` cannot be reused by a new connection before the engine has
//! handled every event that names it (see
//! [`LinkRegistry::remove_if_current`](yoink_net::LinkRegistry::remove_if_current)).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;
use yoink_net::Alpn;
use yoink_net::connector::Direction;
use yoink_net::endpoint::{
    AcceptedChannel, ControlSender, ERR_NORMAL, ERR_PROTOCOL, InputReceiver, InputSender,
    PeerConnection, PinSet, TransportEndpoint, TransportError,
};
use yoink_net::liveness::dial_candidates_parallel;
use yoink_net::pairing::{
    HostPairingGate, PairingCode, PairingError, run_host_pairing, run_joiner_pairing,
};
use yoink_platform::clipboard::ClipboardChange;
use yoink_platform::{
    CaptureEvent, Clock, Displays, DisplaysError, DragEvent, InputEvent, InputHeartbeat,
    SessionEvent, StartState,
};
use yoink_proto::{
    Capabilities, CertFingerprint, ClipboardMessage, ControlMessage, DeviceId, Hello, InputMessage,
    MotionDatagram, RoomId, WireErrorCode, decode_motion, encode_motion,
};

use crate::update::UpdateState;

/// Pairing connections the host serves at once; more are closed at once.
/// Two lets a second device pair while a first is slow, and bounds how
/// many attempts (each using up a code) a flood of connections can hold.
pub(super) const MAX_CONCURRENT_PAIRINGS: usize = 2;

/// Network events waiting for the engine. Tasks wait when it is full,
/// which slows a peer that floods control messages down to the engine's
/// pace instead of buffering without bound.
pub(super) const NET_QUEUE: usize = 256;

/// Control messages waiting to be written to one peer. The room sends a
/// handful per change; a peer that stops reading has its link closed when
/// this overflows rather than growing the queue, and catches up when it
/// reconnects.
pub(super) const WRITER_QUEUE: usize = 64;

/// Connections a redialer may hand over before the engine takes them.
pub(super) const REDIAL_QUEUE: usize = 4;

/// Bound on opening or accepting a channel and exchanging `Hello`s. Keep-
/// alives hold a connection open forever, so a peer that connects and
/// never opens its channel would otherwise sit there indefinitely.
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound on each pairing dial attempt to one candidate address.
const PAIR_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a finished pairing or a closing control connection waits for
/// the peer to close first, so the last messages it sent arrive (closing
/// a QUIC connection discards unsent stream data). A peer that does not
/// close cannot hold the connection longer.
const CLOSE_LINGER: Duration = Duration::from_secs(2);

/// Ordered input messages waiting for one session's writer. Input is
/// high-rate but small; a peer that stops reading has its writer fail
/// and the session ends, rather than queueing without bound.
pub(super) const INPUT_QUEUE: usize = 64;

/// The capture sink the input thread try-sends into (phase-3 §1.4).
/// Hook bursts can outrun the engine for a moment; past this the
/// callback trips its watchdog instead of blocking (I4) or growing.
pub(super) const CAPTURE_QUEUE: usize = 256;

/// The session liveness probe cadence (phase-3 §1.7): the controller's
/// input writer sends a session-tagged `Ping` this often while the
/// session lives; the peer answers `Pong`, so a dead session goes
/// silent well inside `SESSION_LEASE_MS`.
const SESSION_PING: Duration = Duration::from_millis(250);

/// The engine's heartbeat cadence to the hook (I1, phase-3 §1.2):
/// ~10 Hz, well inside the 2 s window the watchdog allows `Swallow` to
/// go without a beat.
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);

/// The fastest the motion flusher sends cursor positions on the
/// datagram lane (phase-3 §1.7): the machine's updates collect in a
/// `watch` slot and the newest wins — at most one datagram per tick.
const MOTION_FLUSH: Duration = Duration::from_millis(1);

/// When the cursor rests, its position goes out again after these pauses:
/// a datagram can get lost, and nothing newer would make up for it. The
/// receiver drops what it has already.
const MOTION_AGAIN: [Duration; 2] = [Duration::from_millis(12), Duration::from_millis(40)];

/// The window [`MotionMeter`] measures the datagram rate over: the
/// budget is at most 1000 motion messages per second (phase-3 edge
/// cases), so one second, sliding.
const MOTION_RATE_WINDOW: Duration = Duration::from_secs(1);

/// What one input channel's motion flusher sent (P3-T10), shared with
/// the engine for the session-end log. Only the flusher task writes it,
/// once per datagram — never the capture thread.
#[derive(Debug, Default)]
pub(super) struct MotionMeter {
    /// Datagrams sent.
    sent: AtomicU64,
    /// Most datagrams sent within any [`MOTION_RATE_WINDOW`].
    max_per_sec: AtomicU64,
}

impl MotionMeter {
    /// Datagrams sent so far.
    pub(super) fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// The highest rate seen over any one-second window, datagrams/s.
    pub(super) fn max_per_sec(&self) -> u64 {
        self.max_per_sec.load(Ordering::Relaxed)
    }

    /// Zeroes the counters — a new out-leg on a warm channel starts
    /// with a fresh tally so its session-end log is this session's
    /// numbers, not the channel's lifetime totals (ADR 0014).
    pub(super) fn reset(&self) {
        self.sent.store(0, Ordering::Relaxed);
        self.max_per_sec.store(0, Ordering::Relaxed);
    }

    /// Counts one datagram sent at `now`. `recent` holds the send times
    /// inside the trailing window; the flusher's pacing bounds it to
    /// about 1000 entries.
    fn note_sent(&self, recent: &mut VecDeque<tokio::time::Instant>, now: tokio::time::Instant) {
        while recent
            .front()
            .is_some_and(|&t| now.duration_since(t) >= MOTION_RATE_WINDOW)
        {
            recent.pop_front();
        }
        recent.push_back(now);
        self.sent.fetch_add(1, Ordering::Relaxed);
        self.max_per_sec
            .fetch_max(recent.len() as u64, Ordering::Relaxed);
    }
}

/// The engine's handle on one peer's input channel (phase-3 §1.1):
/// the write halves of the channel's two queues. The ordered stream
/// takes [`InputMessage`]s; the datagram lane takes the newest cursor
/// position. Dropping this ends the session: the writer's queue drains,
/// its stream finishes, and the motion flusher stops with its sender.
pub(super) struct InputSession {
    /// The channel's unique id — the same one [`NetEvent::InputDown`]
    /// reports, so a `down` only tears down the channel it belongs to:
    /// two channels can share a conn (ours and the peer's cross-attempt,
    /// or a re-opened one) and `stable_id` alone cannot tell them apart.
    pub(super) channel_id: u64,
    /// `true` when this side opened the channel (`input_opener`), so
    /// the engine can keep ours and the peer's apart.
    pub(super) opened: bool,
    /// Ordered input messages for the session's writer task.
    pub(super) writer: mpsc::Sender<InputMessage>,
    /// The latest cursor position for the motion flusher; the machine
    /// replaces it (latest-wins) and the flusher sends at `MOTION_FLUSH`.
    pub(super) motion: watch::Sender<MotionDatagram>,
    /// The flusher's counters for this channel's datagrams (P3-T10).
    pub(super) meter: Arc<MotionMeter>,
    /// The session tag the writer's `Ping` cadence stamps — live, not
    /// baked: on a warm channel each new out-leg re-tags it (ADR 0014).
    /// `None` on the peer-opened channel, which never pings.
    pub(super) ping_tag: Option<Arc<AtomicU32>>,
}

/// Ids for input channels, handed out at open time — see
/// [`InputSession::channel_id`].
static NEXT_CHANNEL_ID: AtomicU64 = AtomicU64::new(1);

/// The next input-channel id.
fn next_channel_id() -> u64 {
    NEXT_CHANNEL_ID.fetch_add(1, Ordering::Relaxed)
}

/// What a network task reports to the engine.
pub(super) enum NetEvent {
    /// Whether Windows starts Yoink, and how the user wants it if he has changed that.
    Start {
        /// How it is now.
        state: StartState,
        /// How it should be.
        wanted: Option<bool>,
    },
    /// What is known about a newer version by now.
    Update(UpdateState),
    /// The endpoint accepted a connection (either ALPN).
    Incoming(PeerConnection),
    /// The redialer to the host connected.
    Outgoing(PeerConnection),
    /// Host: a joiner proved it knows the code.
    Paired {
        /// The hosted room the pairing was served for.
        room_id: RoomId,
        /// The joiner's device id, from its certificate.
        device_id: DeviceId,
        /// The joiner's certificate.
        cert_fp: CertFingerprint,
        /// The joiner's name from its `Hello`.
        name: String,
    },
    /// Host: a pairing attempt ended without success.
    PairFailed,
    /// Joiner: pairing with the host succeeded.
    JoinerPaired {
        /// The join attempt this belongs to.
        attempt: u64,
        /// The host's device id, from its certificate.
        host_device_id: DeviceId,
        /// The host's certificate.
        host_fp: CertFingerprint,
        /// The host's name from its `Hello`.
        host_name: String,
        /// Where the host answered.
        addr: SocketAddr,
    },
    /// Joiner: pairing with the host failed.
    /// A probe read the certificate at an address somebody wants to connect to.
    AddressProbed {
        /// Which probe.
        attempt: u64,
        /// The address.
        addr: SocketAddr,
        /// Who is there, if anybody.
        who: Option<(DeviceId, CertFingerprint)>,
    },
    JoinerFailed {
        /// The join attempt this belongs to.
        attempt: u64,
        /// Why.
        failure: JoinFailure,
    },
    /// A control channel finished its `Hello` exchange.
    ControlUp {
        /// The peer.
        peer: DeviceId,
        /// The connection's [`PeerConnection::stable_id`].
        stable_id: usize,
        /// Where the peer was seen.
        addrs: Vec<SocketAddr>,
        /// The capabilities both sides advertised in their `Hello`s.
        capabilities: Capabilities,
    },
    /// A control message arrived.
    Control {
        /// The sender.
        peer: DeviceId,
        /// The connection's [`PeerConnection::stable_id`].
        stable_id: usize,
        /// The message, already decoded and bounded.
        msg: ControlMessage,
    },
    /// A control connection ended (or never got its channel up).
    ControlDown(PeerConnection),
    /// An input channel finished its `Hello` exchange. Unlike
    /// `ControlUp` it carries the channel's handles: there is no other
    /// way to reach the session's writer and motion slot.
    InputUp {
        /// The peer.
        peer: DeviceId,
        /// The connection's [`PeerConnection::stable_id`].
        stable_id: usize,
        /// The write halves of the new channel's queues.
        input: InputSession,
    },
    /// An input message arrived on a peer's input channel.
    Input {
        /// The sender.
        peer: DeviceId,
        /// The connection's [`PeerConnection::stable_id`].
        stable_id: usize,
        /// The channel it arrived on — a conn can carry ours and the
        /// peer's at once (a cross-attempt), and only the channel ids
        /// tell them apart.
        channel_id: u64,
        /// The message, already decoded and bounded; `msg`'s `session`
        /// field tells the machine which session it belongs to.
        msg: InputMessage,
    },
    /// An input channel ended (or failed to open). The connection is
    /// carried for the same reason `ControlDown` carries it — the
    /// `stable_id` must not be reused before every event naming it was
    /// handled — and stays open: an input stream ending does not end
    /// the canonical link.
    InputDown {
        /// The connection the channel ran on.
        conn: PeerConnection,
        /// The channel's id: two channels may share one conn (ours and
        /// the peer's, or one re-opened after the first) and only the
        /// matching one is torn down.
        channel_id: u64,
        /// `true` for a channel this side opened (`input_opener`),
        /// including one that never came up: with `channel_id` it tells
        /// the engine whether the dead channel carried our outbound leg
        /// or the peer's inbound one.
        opened: bool,
        /// The last session seen on the channel, `None` when the stream
        /// ended before any session-tagged message arrived.
        session: Option<u32>,
    },
    /// A cursor-position datagram arrived on a peer's connection.
    /// Datagrams ride the connection, not the input stream; staleness
    /// is decided from `datagram.session`/`datagram.seq` downstream.
    Motion {
        /// The sender.
        peer: DeviceId,
        /// The connection's [`PeerConnection::stable_id`].
        stable_id: usize,
        /// The decoded, tag-checked datagram.
        datagram: MotionDatagram,
    },
    /// A captured local input or control event from the input thread
    /// (phase-3 §1.4): keys, buttons and control events always arrive;
    /// motion was already coalesced latest-wins on the way here.
    LocalInput(CaptureEvent),
    /// A lock/unlock, suspend/resume or console/remote session change
    /// (phase-3 §1.14): every one ends input sessions fail-open.
    SystemEvent(SessionEvent),
    /// Something about files dragged on this PC.
    Drag(DragEvent),
    /// A local monitor enumeration finished: once at startup, then after
    /// each debounced change notification from the platform watcher.
    LocalDisplays(Result<Vec<yoink_layout::Monitor>, DisplaysError>),
    /// The mDNS browser's room list changed.
    DiscoveryChanged,
    /// A local clipboard change (phase-4 P4-T3), pumped off the
    /// platform's event channel by `forward_clipboard`.
    ClipboardChanged(ClipboardChange),
    /// The clipboard worker finished a read (phase-4).
    ClipboardRead(Box<super::clipboard::ReadDone>),
    /// The clipboard worker finished writing a peer's copy.
    ClipboardWritten(Box<super::clipboard::WriteDone>),
    /// Something happened to copied files (phase 5).
    Files(Box<super::files::FilesEvent>),
    /// Something happened to windows that are shown on another PC (phase 6).
    Windows(Box<super::windows::WindowsEvent>),
    /// A clipboard-fetch channel the offerer opened answered one fetch
    /// (phase-4): `Head`+`Data` became `Some(bytes)`; `Gone`, a failed
    /// open or a malformed answer became `None`.
    ClipboardFetchDone {
        /// The offerer.
        peer: DeviceId,
        /// The connection's [`PeerConnection::stable_id`].
        stable_id: usize,
        /// The offer the answer names.
        offer_id: u64,
        /// The format it serves.
        format: u8,
        /// The payload; `None` when the offerer had none to give.
        result: Option<Vec<u8>>,
    },
}

/// Why a joiner's pairing failed.
#[derive(Debug)]
pub(super) enum JoinFailure {
    /// No candidate address answered.
    Unreachable,
    /// The device that answered is not the advertised or saved host.
    WrongHost,
    /// The host refused our `Hello`.
    Rejected(WireErrorCode),
    /// The pairing exchange failed.
    Pairing(PairingError),
    /// The connection failed after it was set up.
    Transport,
}

/// What the joiner knows about the host's certificate before dialing.
#[derive(Debug, Clone)]
pub(super) enum HostCheck {
    /// Nothing (join by address).
    Any,
    /// The advertised fingerprint prefix (lowercase hex).
    Prefix(String),
}

/// Everything a joiner pairing task needs.
pub(super) struct JoinerJob {
    /// The attempt id reported back.
    pub(super) attempt: u64,
    /// The endpoint to dial from.
    pub(super) endpoint: Arc<TransportEndpoint>,
    /// Where the host may be, best first.
    pub(super) addrs: Vec<SocketAddr>,
    /// What the host's certificate must match.
    pub(super) check: HostCheck,
    /// The code the user typed. Never logged.
    pub(super) code: PairingCode,
    /// Our `Hello`.
    pub(super) hello: Hello,
}

/// Sends `event`, ignoring a stopped engine (the task then just ends).
async fn report(net: &mpsc::Sender<NetEvent>, event: NetEvent) {
    if net.send(event).await.is_err() {
        tracing::trace!("engine gone; network event dropped");
    }
}

/// Hands every accepted connection to the engine until the endpoint
/// closes. Handshake failures (including unpinned peers, which the
/// endpoint already closed) are skipped.
pub(super) async fn accept_loop(endpoint: Arc<TransportEndpoint>, net: mpsc::Sender<NetEvent>) {
    while let Some(accepted) = endpoint.accept().await {
        match accepted {
            Ok(conn) => {
                if net.send(NetEvent::Incoming(conn)).await.is_err() {
                    return;
                }
            }
            Err(e) => tracing::debug!(error = %e, "incoming connection refused"),
        }
    }
}

/// Host side of one pairing connection. The pairing future always runs to
/// completion (cancelling it mid-exchange could skip recording a wrong
/// code against the lockout). On success the joiner is pinned at once,
/// so its control connection, which it dials right after, is not refused
/// before the engine has stored it; the engine drops the pin again if
/// `room_id` is no longer hosted by then.
pub(super) async fn host_pairing(
    conn: PeerConnection,
    room_id: RoomId,
    hello: Hello,
    gate: Arc<Mutex<HostPairingGate>>,
    host_fp: CertFingerprint,
    pins: PinSet,
    net: mpsc::Sender<NetEvent>,
) {
    let outcome = async {
        let opened = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, conn.accept_pair(&hello)).await;
        let Ok(Ok((mut tx, mut rx, peer_hello))) = opened else {
            return Err(());
        };
        match run_host_pairing(&mut tx, &mut rx, &gate, &host_fp, &conn.peer_fp).await {
            Ok(()) => Ok(peer_hello.device.name),
            Err(e) => {
                tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "pairing failed");
                Err(())
            }
        }
    }
    .await;
    let event = match outcome {
        Ok(name) => {
            tracing::info!(peer = %conn.peer_fp.prefix_hex(), "device paired");
            pins.insert(conn.peer_fp);
            NetEvent::Paired {
                room_id,
                device_id: conn.peer_device_id,
                cert_fp: conn.peer_fp,
                name,
            }
        }
        Err(()) => NetEvent::PairFailed,
    };
    report(&net, event).await;
    // The joiner closes once it has read the outcome.
    let _ = tokio::time::timeout(CLOSE_LINGER, conn.closed()).await;
    conn.close(ERR_NORMAL, b"pairing done");
}

/// Joiner side of pairing: dials the host's pairing ALPN, checks it is
/// the expected device and runs the exchange.
/// Dials the address once and reports whose certificate is there, so that a device
/// this one already knows is never asked for a code. Nothing of a pairing is sent.
pub(super) async fn probe_address(
    attempt: u64,
    endpoint: Arc<TransportEndpoint>,
    addr: SocketAddr,
    net: mpsc::Sender<NetEvent>,
) {
    let dialed =
        dial_candidates_parallel(&endpoint, &[addr], Alpn::Pair, None, PAIR_DIAL_TIMEOUT).await;
    let who = dialed.ok().map(|conn| {
        let who = (conn.peer_device_id, conn.peer_fp);
        conn.close(ERR_NORMAL, b"probe done");
        who
    });
    report(&net, NetEvent::AddressProbed { attempt, addr, who }).await;
}

pub(super) async fn joiner_pairing(job: JoinerJob, net: mpsc::Sender<NetEvent>) {
    let attempt = job.attempt;
    let event = match pair_with_host(job).await {
        Ok((conn, host_name)) => NetEvent::JoinerPaired {
            attempt,
            host_device_id: conn.peer_device_id,
            host_fp: conn.peer_fp,
            host_name,
            addr: conn.remote_addr,
        },
        Err(failure) => {
            tracing::debug!(?failure, "joining failed during pairing");
            NetEvent::JoinerFailed { attempt, failure }
        }
    };
    report(&net, event).await;
}

/// Dials, checks and pairs; returns the (closed) connection and the
/// host's name.
async fn pair_with_host(job: JoinerJob) -> Result<(PeerConnection, String), JoinFailure> {
    // Saved-room joins never reach pairing: their whole host chain is
    // pinned for the attempt and walked without a code (ADR 0009 §1.9),
    // so no expected certificate is passed here — `Prefix` is checked
    // on the answered connection below.
    let conn = dial_candidates_parallel(
        &job.endpoint,
        &job.addrs,
        Alpn::Pair,
        None,
        PAIR_DIAL_TIMEOUT,
    )
    .await
    .map_err(|e| {
        tracing::debug!(error = %e, "no pairing candidate answered");
        match e {
            TransportError::UnpinnedPeer(_) => JoinFailure::WrongHost,
            _ => JoinFailure::Unreachable,
        }
    })?;
    if let HostCheck::Prefix(prefix) = &job.check
        && conn.peer_fp.prefix_hex() != *prefix
    {
        conn.close(ERR_PROTOCOL, b"unexpected host");
        return Err(JoinFailure::WrongHost);
    }
    let opened = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, conn.open_pair(&job.hello)).await;
    let (mut tx, mut rx, host_hello) = match opened {
        Ok(Ok(opened)) => opened,
        Ok(Err(TransportError::Rejected(code))) => return Err(JoinFailure::Rejected(code)),
        Ok(Err(_)) | Err(_) => {
            conn.close(ERR_PROTOCOL, b"no pairing channel");
            return Err(JoinFailure::Transport);
        }
    };
    let own_fp = job.hello.device.cert_fp;
    let result = run_joiner_pairing(&mut tx, &mut rx, &job.code, &own_fp, &conn.peer_fp).await;
    // The host sends last; nothing of ours is left in flight.
    conn.close(ERR_NORMAL, b"pairing done");
    result.map_err(JoinFailure::Pairing)?;
    Ok((conn, host_hello.device.name))
}

/// Enumerates the local monitors once, then re-enumerates on every
/// debounced change notification from the platform watcher, reporting
/// each result as [`NetEvent::LocalDisplays`]. Ends when the watcher
/// stops or the engine is gone.
pub(super) async fn watch_displays(displays: Arc<dyn Displays>, net: mpsc::Sender<NetEvent>) {
    let events = displays.events();
    loop {
        let displays = Arc::clone(&displays);
        let result = tokio::task::spawn_blocking(move || displays.enumerate())
            .await
            .unwrap_or_else(|_| Err(DisplaysError::Os("enumeration task failed".to_owned())));
        if net.send(NetEvent::LocalDisplays(result)).await.is_err() {
            return;
        }
        if events.recv().await.is_err() {
            return;
        }
    }
}

/// Forwards the connections a redialer delivers.
pub(super) async fn forward_redialed(
    mut delivered: mpsc::Receiver<PeerConnection>,
    net: mpsc::Sender<NetEvent>,
) {
    while let Some(conn) = delivered.recv().await {
        if net.send(NetEvent::Outgoing(conn)).await.is_err() {
            return;
        }
    }
}

/// One rank-probe dial for an acting host (ADR 0009 §1.8): connects to
/// a higher-ranked device once and hands the connection over as an
/// [`NetEvent::Outgoing`], adopted because it is a probe target. A
/// failure just means "not there"; the next probe interval tries again.
pub(super) async fn probe_dial(
    endpoint: Arc<TransportEndpoint>,
    addrs: Vec<SocketAddr>,
    expected_fp: CertFingerprint,
    net: mpsc::Sender<NetEvent>,
) {
    match dial_candidates_parallel(
        &endpoint,
        &addrs,
        Alpn::Yoink,
        Some(expected_fp),
        PAIR_DIAL_TIMEOUT,
    )
    .await
    {
        Ok(conn) => report(&net, NetEvent::Outgoing(conn)).await,
        Err(e) => tracing::debug!(error = %e, "rank probe dial failed"),
    }
}

/// One control session: opens or accepts the control channel, then
/// forwards every message until the connection ends. Messages for the
/// peer arrive on `outbox` and are written by a separate task, because a
/// half-read frame must never be cancelled.
pub(super) async fn control_session(
    conn: PeerConnection,
    direction: Direction,
    hello: Hello,
    net: mpsc::Sender<NetEvent>,
    outbox: mpsc::Receiver<ControlMessage>,
) {
    let opened = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, async {
        match direction {
            Direction::Outgoing => conn.open_control(&hello).await,
            Direction::Incoming => conn.accept_control(&hello).await,
        }
    })
    .await;
    let (tx, mut rx, capabilities) = match opened {
        Ok(Ok((tx, rx, peer_hello))) => {
            let shared = peer_hello.capabilities.intersection(hello.capabilities);
            (tx, rx, shared)
        }
        Ok(Err(e)) => {
            tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "control channel failed");
            conn.close(ERR_PROTOCOL, b"no control channel");
            report(&net, NetEvent::ControlDown(conn)).await;
            return;
        }
        Err(_) => {
            conn.close(ERR_PROTOCOL, b"no control channel");
            report(&net, NetEvent::ControlDown(conn)).await;
            return;
        }
    };
    let peer = conn.peer_device_id;
    let stable_id = conn.stable_id();
    report(
        &net,
        NetEvent::ControlUp {
            peer,
            stable_id,
            addrs: vec![conn.remote_addr],
            capabilities,
        },
    )
    .await;
    tokio::spawn(control_writer(tx, outbox, conn.clone()));
    loop {
        match rx.recv().await {
            Ok(Some(msg)) => {
                report(
                    &net,
                    NetEvent::Control {
                        peer,
                        stable_id,
                        msg,
                    },
                )
                .await;
            }
            Ok(None) => {
                // The peer finished its side: it is disconnecting and has
                // sent everything. Close so it need not wait.
                conn.close(ERR_NORMAL, b"bye");
                break;
            }
            Err(e) => {
                tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "control connection ended");
                break;
            }
        }
    }
    report(&net, NetEvent::ControlDown(conn)).await;
}

/// Writes queued messages to the peer. When the engine drops the queue
/// (it disconnects the peer), the messages already queued are still
/// written, the stream is finished, and the connection is closed once the
/// peer has closed it or after [`CLOSE_LINGER`].
async fn control_writer(
    mut tx: ControlSender,
    mut outbox: mpsc::Receiver<ControlMessage>,
    conn: PeerConnection,
) {
    while let Some(msg) = outbox.recv().await {
        if let Err(e) = tx.send(&msg).await {
            tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "control send failed");
            return;
        }
    }
    if conn.close_reason().is_some() {
        return;
    }
    if tx.finish().is_ok() {
        let _ = tokio::time::timeout(CLOSE_LINGER, conn.closed()).await;
    }
    conn.close(ERR_NORMAL, b"bye");
}

/// One more event for the batch. Movements that were kept add up, but no further than
/// to what was done at that place.
fn add_to_batch(batch: &mut Vec<CaptureEvent>, event: CaptureEvent) {
    use InputEvent::{MouseDelta, MouseMove};
    if let CaptureEvent::Kept(MouseDelta { dx, dy }) = event {
        let is_motion = |event: &&mut CaptureEvent| {
            matches!(
                event,
                CaptureEvent::Input(MouseMove { .. } | MouseDelta { .. })
                    | CaptureEvent::Kept(MouseDelta { .. })
            )
        };
        for before in batch.iter_mut().rev().take_while(is_motion) {
            if let CaptureEvent::Kept(MouseDelta { dx: x, dy: y }) = before {
                (*x, *y) = (x.saturating_add(dx), y.saturating_add(dy));
                return;
            }
        }
    }
    batch.push(event);
}

/// Pumps the input thread's [`CaptureEvent`]s into
/// [`NetEvent::LocalInput`] (phase-3 §1.4), the way [`watch_displays`]
/// pumps display enumerations. Keys, buttons and control events are
/// non-droppable and always forwarded; motion is droppable — a burst
/// that outruns the engine is coalesced so hook-rate traffic cannot
/// fill [`NET_QUEUE`]. Of a pending batch the newest `MouseMove` wins
/// and `MouseDelta`s are summed into the newest one: dropping a delta
/// would silently lose cursor travel.
pub(super) async fn forward_capture(
    events: async_channel::Receiver<CaptureEvent>,
    net: mpsc::Sender<NetEvent>,
) {
    while let Ok(first) = events.recv().await {
        let mut batch = vec![first];
        while let Ok(event) = events.try_recv() {
            add_to_batch(&mut batch, event);
        }
        // The batch's newest MouseMove and the summed deltas at the last
        // delta's position; other events pass through untouched.
        let mut newest_move = None;
        let mut last_delta = None;
        let (mut dx, mut dy) = (0i32, 0i32);
        for (i, event) in batch.iter().enumerate() {
            match *event {
                CaptureEvent::Input(InputEvent::MouseMove { .. }) => newest_move = Some(i),
                CaptureEvent::Input(InputEvent::MouseDelta {
                    dx: ddx, dy: ddy, ..
                }) => {
                    last_delta = Some(i);
                    dx = dx.saturating_add(ddx);
                    dy = dy.saturating_add(ddy);
                }
                _ => {}
            }
        }
        for (i, event) in batch.into_iter().enumerate() {
            let event = match event {
                CaptureEvent::Input(InputEvent::MouseMove { .. }) => {
                    if Some(i) == newest_move {
                        event
                    } else {
                        continue;
                    }
                }
                CaptureEvent::Input(InputEvent::MouseDelta { .. }) => {
                    if Some(i) == last_delta {
                        CaptureEvent::Input(InputEvent::MouseDelta { dx, dy })
                    } else {
                        continue;
                    }
                }
                event => event,
            };
            if net.send(NetEvent::LocalInput(event)).await.is_err() {
                return;
            }
        }
    }
}

/// The engine's liveness beat to the hook while capture runs (I1,
/// phase-3 §1.2): one `beat` every [`HEARTBEAT_INTERVAL`] — ~10 Hz —
/// so a healthy engine's `Swallow` never looks stale to the watchdog.
/// Runs until aborted at shutdown.
pub(super) async fn heartbeat(heartbeat: Arc<dyn InputHeartbeat>) {
    let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        heartbeat.beat();
    }
}

/// Reports session/power notifications as [`NetEvent::SystemEvent`]
/// (phase-3 §1.14): every one ends input sessions fail-open, so none
/// is coalesced or dropped. Ends when the platform's sender goes away.
pub(super) async fn forward_session_events(
    events: async_channel::Receiver<SessionEvent>,
    net: mpsc::Sender<NetEvent>,
) {
    while let Ok(event) = events.recv().await {
        if net.send(NetEvent::SystemEvent(event)).await.is_err() {
            return;
        }
    }
}

/// Reports what Windows hears of drags as [`NetEvent::Drag`]. Ends when the
/// platform's sender goes away.
pub(super) async fn forward_drags(
    events: async_channel::Receiver<DragEvent>,
    net: mpsc::Sender<NetEvent>,
) {
    while let Ok(event) = events.recv().await {
        if net.send(NetEvent::Drag(event)).await.is_err() {
            return;
        }
    }
}

/// Controller side of an input session (phase-3 §1.7): opens the input
/// channel on `conn` — a second bidirectional stream on the canonical
/// connection — then runs it like [`control_session`]. `session` is the
/// machine's per-channel u32, tagged on the writer's `Ping`s and on the
/// `InputDown` if the channel dies before traffic. A failure reports
/// `InputDown` without an `InputUp` first.
///
/// Spawned for the control machine's `OpenInput` action.
pub(super) async fn input_opener(
    conn: PeerConnection,
    hello: Hello,
    session: u32,
    clock: Arc<dyn Clock>,
    net: mpsc::Sender<NetEvent>,
) {
    let opened = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, conn.open_input(&hello)).await;
    match opened {
        Ok(Ok((tx, rx, _peer_hello))) => {
            input_channel(
                conn,
                tx,
                rx,
                true,
                Some((session, clock)),
                Some(session),
                net,
            )
            .await;
        }
        Ok(Err(e)) => {
            if matches!(e, TransportError::MissingCapability(_)) {
                // The peer's `Hello` lacked INPUT although its control
                // `Hello` advertised it — a peer/build mismatch worth
                // surfacing; the conn stays up (channel-scoped refusal).
                tracing::warn!(peer = %conn.peer_fp.prefix_hex(), error = %e, "input channel refused: peer is missing the INPUT capability");
            } else {
                tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "input channel refused");
            }
            report(
                &net,
                NetEvent::InputDown {
                    conn,
                    channel_id: next_channel_id(),
                    opened: true,
                    session: Some(session),
                },
            )
            .await;
        }
        Err(_) => {
            tracing::debug!(peer = %conn.peer_fp.prefix_hex(), "input channel open timed out");
            report(
                &net,
                NetEvent::InputDown {
                    conn,
                    channel_id: next_channel_id(),
                    opened: true,
                    session: Some(session),
                },
            )
            .await;
        }
    }
}

/// The link's one `accept_bi` loop: accepts every peer-opened channel
/// on `conn` until the connection ends, reading each stream's tag to
/// sort it. `accept_bi` calls race, so kind-specific accept loops
/// would eat each other's streams — one dispatcher instead. Input
/// channels run one at a time behind `input_turn` (one channel per
/// peer `Enter` request; a new one means the old ended); clipboard
/// channels are short-lived fetch answers and run concurrently.
/// Spawned once a peer's `ControlUp` reports INPUT or CLIPBOARD, so
/// the canonical connection's control stream is already consumed and
/// no `accept_bi` can cross-wire it. An accept that fails — a bad
/// stream, a refused `Hello` — is skipped; a dead connection ends the
/// loop.
pub(super) async fn channel_acceptor(
    conn: PeerConnection,
    hello: Hello,
    net: mpsc::Sender<NetEvent>,
) {
    let input_turn = Arc::new(tokio::sync::Mutex::new(()));
    loop {
        match conn.accept_any_channel(&hello).await {
            Ok(AcceptedChannel::Input(tx, rx, _peer_hello)) => {
                let (conn, net, turn) = (conn.clone(), net.clone(), input_turn.clone());
                tokio::spawn(async move {
                    let _held = turn.lock().await;
                    input_channel(conn, tx, rx, false, None, None, net).await;
                });
            }
            Ok(AcceptedChannel::Clipboard(_tx, rx, _peer_hello)) => {
                tokio::spawn(clipboard_fetch_channel(conn.clone(), rx, net.clone()));
            }
            Ok(AcceptedChannel::Transfer(tx, mut rx, _peer_hello)) => {
                let (peer, net) = (conn.peer_device_id, net.clone());
                tokio::spawn(async move {
                    // The engine knows what was offered to whom.
                    if let Some(id) = crate::files::opened(&mut rx).await {
                        let channel = (tx, rx);
                        let asked = super::files::FilesEvent::Asked { peer, id, channel };
                        report(&net, NetEvent::Files(Box::new(asked))).await;
                    }
                });
            }
            Ok(AcceptedChannel::Window(tx, mut rx, peer_hello)) => {
                let (peer, net) = (conn.peer_device_id, net.clone());
                let both = peer_hello.capabilities.intersection(hello.capabilities);
                let scales = both.contains(Capabilities::SIZE);
                tokio::spawn(async move {
                    // The engine knows whose windows may come here.
                    if let Some(opening) = crate::windows::opened(&mut rx, scales).await {
                        let asked = super::windows::WindowsEvent::Asked {
                            peer,
                            opening,
                            channel: (tx, rx),
                        };
                        report(&net, NetEvent::Windows(Box::new(asked))).await;
                    }
                });
            }
            // A malformed channel attempt does not kill the acceptor;
            // the connection dying does. But a failure before any
            // stream was accepted — wrong ALPN, missing local capability
            // — is permanent: retrying would only spin, starving the
            // runtime, so it ends the task.
            Err(e) => {
                if conn.close_reason().is_some() {
                    return;
                }
                match e {
                    // Our own `Hello` advertises no channel capability:
                    // nothing can ever be accepted, so the task ends
                    // rather than spin.
                    TransportError::MissingCapability(_)
                        if !hello.capabilities.contains(Capabilities::INPUT)
                            && !hello.capabilities.contains(Capabilities::CLIPBOARD) =>
                    {
                        tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "channel accepting impossible: no channel capability advertised locally");
                        return;
                    }
                    // A channel-scoped refusal (the conn stays up) that
                    // signals a peer/build mismatch, so it is warned.
                    TransportError::MissingCapability(_) => {
                        tracing::warn!(peer = %conn.peer_fp.prefix_hex(), error = %e, "channel refused: a capability is missing");
                    }
                    TransportError::WrongAlpn { .. } => {
                        tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "channel accepting impossible");
                        return;
                    }
                    e => {
                        tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "channel refused");
                    }
                }
            }
        }
    }
}

/// Reports every cursor-position datagram on `conn` as
/// [`NetEvent::Motion`], tagged with the connection's `stable_id`
/// (phase-3 §1.1: datagrams belong to the connection, not the input
/// stream — one reader per connection regardless of sessions).
/// Payloads that fail `decode_motion` — including tags reserved for
/// later phases — are skipped; the connection ending stops the task.
pub(super) async fn motion_reader(conn: PeerConnection, net: mpsc::Sender<NetEvent>) {
    let peer = conn.peer_device_id;
    let stable_id = conn.stable_id();
    loop {
        match conn.read_datagram().await {
            Ok(payload) => match decode_motion(&payload) {
                Ok(datagram) => {
                    report(
                        &net,
                        NetEvent::Motion {
                            peer,
                            stable_id,
                            datagram,
                        },
                    )
                    .await;
                }
                Err(_) => {
                    tracing::trace!(peer = %conn.peer_fp.prefix_hex(), "datagram dropped: not motion");
                }
            },
            Err(_) => return,
        }
    }
}

/// Runs one open input channel until its stream ends: reports
/// [`NetEvent::InputUp`] with the channel's handles, spawns the writer
/// and motion flusher, then forwards every message as
/// [`NetEvent::Input`]. The end — clean or not — reports
/// [`NetEvent::InputDown`] exactly once (fail open). `opened` is `true`
/// on the controller's channel (`input_opener`) and `false` on the
/// acceptor's; `ping` is the controller side's `(session, clock)` for
/// the writer's liveness probes; `session_seen` seeds the session id
/// `InputDown` carries (the acceptor learns it from the first tagged
/// message instead).
async fn input_channel(
    conn: PeerConnection,
    tx: InputSender,
    mut rx: InputReceiver,
    opened: bool,
    ping: Option<(u32, Arc<dyn Clock>)>,
    session_seen: Option<u32>,
    net: mpsc::Sender<NetEvent>,
) {
    let peer = conn.peer_device_id;
    let stable_id = conn.stable_id();
    let channel_id = next_channel_id();
    let (writer, outbox) = mpsc::channel(INPUT_QUEUE);
    // The watch's initial value is a sentinel: the flusher only sends
    // after `changed`, so it never reaches the wire.
    let (motion, motion_rx) = watch::channel(MotionDatagram::new(0, 0, 0, 0));
    let ping = ping.map(|(session, clock)| (Arc::new(AtomicU32::new(session)), clock));
    let ping_tag = ping.as_ref().map(|(tag, _)| Arc::clone(tag));
    tokio::spawn(input_writer(tx, outbox, conn.clone(), ping));
    let meter = Arc::new(MotionMeter::default());
    tokio::spawn(motion_flusher(conn.clone(), motion_rx, Arc::clone(&meter)));
    report(
        &net,
        NetEvent::InputUp {
            peer,
            stable_id,
            input: InputSession {
                channel_id,
                opened,
                writer,
                motion,
                meter,
                ping_tag,
            },
        },
    )
    .await;
    let mut session = session_seen;
    loop {
        match rx.recv().await {
            Ok(Some(msg)) => {
                session = msg_session(&msg).or(session);
                report(
                    &net,
                    NetEvent::Input {
                        peer,
                        stable_id,
                        channel_id,
                        msg,
                    },
                )
                .await;
            }
            Ok(None) => break,
            Err(e) => {
                tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "input channel ended");
                break;
            }
        }
    }
    report(
        &net,
        NetEvent::InputDown {
            conn,
            channel_id,
            opened,
            session,
        },
    )
    .await;
}

/// The session id a message is tagged with; the `Hello` handshake
/// remnants carry none (they only occur inside `open_input`/
/// `accept_input` before the channel starts).
pub(super) fn msg_session(msg: &InputMessage) -> Option<u32> {
    match *msg {
        InputMessage::Enter { session, .. }
        | InputMessage::EnterAnswer { session, .. }
        | InputMessage::Leave { session }
        | InputMessage::Key { session, .. }
        | InputMessage::Button { session, .. }
        | InputMessage::Wheel { session, .. }
        | InputMessage::Ping { session, .. }
        | InputMessage::Pong { session, .. }
        | InputMessage::Floor { session, .. }
        | InputMessage::Grab { session, .. }
        | InputMessage::GrabFor { session, .. }
        | InputMessage::Carry { session, .. }
        | InputMessage::SendWindow { session }
        | InputMessage::Fault { session, .. } => Some(session),
        InputMessage::Hello(_) | InputMessage::HelloReject { .. } => None,
    }
}

/// Writes queued input messages to the peer. While `ping` is set — the
/// controller side — a `Ping` tagged with that session goes out every
/// [`SESSION_PING`] (phase-3 §1.7 liveness). When the engine drops the
/// queue, what was queued is still written and the stream is finished:
/// the input channel ends but the connection stays up, so there is no
/// `conn.close` here (unlike [`control_writer`]).
async fn input_writer(
    mut tx: InputSender,
    mut outbox: mpsc::Receiver<InputMessage>,
    conn: PeerConnection,
    ping: Option<(Arc<AtomicU32>, Arc<dyn Clock>)>,
) {
    let mut ticker = ping.map(|(session, clock)| {
        // First probe after a full interval: queued messages (Enter
        // first) go out undisturbed.
        let mut ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + SESSION_PING, SESSION_PING);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        (ticker, session, clock)
    });
    let mut seq = 0u32;
    loop {
        let msg = match &mut ticker {
            Some((ticker, session, clock)) => tokio::select! {
                msg = outbox.recv() => match msg {
                    Some(msg) => msg,
                    None => break,
                },
                _ = ticker.tick() => {
                    seq = seq.wrapping_add(1);
                    // The tag is read per tick, not baked: on a warm
                    // channel the current out-leg's tag is what the
                    // target's lease recognises (ADR 0014).
                    InputMessage::Ping {
                        session: session.load(Ordering::Relaxed),
                        seq,
                        sent_ms: clock.now_ms(),
                    }
                }
            },
            None => match outbox.recv().await {
                Some(msg) => msg,
                None => break,
            },
        };
        if let Err(e) = tx.send(&msg).await {
            tracing::debug!(peer = %conn.peer_fp.prefix_hex(), error = %e, "input send failed");
            return;
        }
    }
    let _ = tx.finish();
}

/// Sends the newest queued cursor position as a motion datagram (see
/// [`flush_motion`]). Ends when the session's handle drops the slot or
/// the connection dies. Every datagram sent is counted on `meter`.
async fn motion_flusher(
    conn: PeerConnection,
    motion: watch::Receiver<MotionDatagram>,
    meter: Arc<MotionMeter>,
) {
    let mut recent = VecDeque::new();
    flush_motion(motion, |latest| {
        let Ok(payload) = encode_motion(&latest) else {
            return false;
        };
        let gone = conn.send_datagram(&payload).is_err();
        if !gone {
            meter.note_sent(&mut recent, tokio::time::Instant::now());
        }
        gone
    })
    .await;
}

/// Hands the newest position to `send`, at most one per [`MOTION_FLUSH`]
/// tick (phase-3 §1.7): the `watch` slot coalesces the machine's updates
/// latest-wins — between a change and the paced send a newer position
/// replaces what goes out. A position nothing newer follows is sent again
/// ([`MOTION_AGAIN`]). Ends when `send` returns `true` or the slot is
/// dropped.
async fn flush_motion(
    mut motion: watch::Receiver<MotionDatagram>,
    mut send: impl FnMut(MotionDatagram) -> bool,
) {
    let mut pace = tokio::time::interval(MOTION_FLUSH);
    pace.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut newer = false;
    loop {
        if !newer && motion.changed().await.is_err() {
            return;
        }
        newer = false;
        // The first tick is immediate; afterwards it paces the burst.
        let _ = pace.tick().await;
        let latest = *motion.borrow_and_update();
        if send(latest) {
            return;
        }
        for pause in MOTION_AGAIN {
            match tokio::time::timeout(pause, motion.changed()).await {
                Ok(Ok(())) => {
                    newer = true;
                    break;
                }
                Ok(Err(_)) => return,
                Err(_) if send(latest) => return,
                Err(_) => {}
            }
        }
    }
}

/// Pumps the platform's [`ClipboardChange`]s into
/// [`NetEvent::ClipboardChanged`] (phase-4 P4-T3): one change is one
/// event; `read` snapshots are deduplicated by `seq` on the engine
/// side.
pub(super) async fn forward_clipboard(
    events: async_channel::Receiver<ClipboardChange>,
    net: mpsc::Sender<NetEvent>,
) {
    while let Ok(change) = events.recv().await {
        report(&net, NetEvent::ClipboardChanged(change)).await;
    }
}

/// Fetcher side of one accepted clipboard channel (dispatched by
/// [`channel_acceptor`]): a `Head` naming the offer+format, then `Data`
/// or `Gone`; the answer lands as [`NetEvent::ClipboardFetchDone`].
/// One channel per `ClipboardFetch` we sent — the offerer opens a
/// channel per fetch, answered concurrently.
pub(super) async fn clipboard_fetch_channel(
    conn: PeerConnection,
    mut rx: yoink_net::ClipboardReceiver,
    net: mpsc::Sender<NetEvent>,
) {
    let peer = conn.peer_device_id;
    let stable_id = conn.stable_id();
    let (offer_id, format) = match rx.recv().await {
        Ok(Some(ClipboardMessage::Head { offer_id, format })) => (offer_id, format),
        _ => {
            tracing::debug!(peer = %conn.peer_fp.prefix_hex(), "clipboard channel missing its head");
            return;
        }
    };
    let result = match rx.recv().await {
        Ok(Some(ClipboardMessage::Data { bytes })) => Some(bytes),
        _ => None,
    };
    report(
        &net,
        NetEvent::ClipboardFetchDone {
            peer,
            stable_id,
            offer_id,
            format,
            result,
        },
    )
    .await;
}

/// Offerer side of a `ClipboardFetch`: opens a clipboard channel to the
/// fetcher and answers it from `clip` — `Head`, then `Data` or `Gone` —
/// then finishes. Fire-and-forget: if it fails, the fetcher gives up on
/// its own deadline.
pub(super) async fn clipboard_opener(
    conn: PeerConnection,
    hello: Hello,
    clip: Arc<super::clipboard::Clip>,
    format: u8,
) {
    let peer = conn.peer_fp.prefix_hex();
    let opened = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, conn.open_clipboard(&hello)).await;
    let Ok(Ok((mut tx, _rx, _peer_hello))) = opened else {
        tracing::warn!(peer = %peer, format, "clipboard fetch channel could not open");
        return;
    };
    let head = ClipboardMessage::Head {
        offer_id: clip.id,
        format,
    };
    let answer = clip
        .payload(format)
        .map_or(ClipboardMessage::Gone, |bytes| ClipboardMessage::Data {
            bytes: bytes.clone(),
        });
    for message in [head, answer] {
        if let Err(e) = tx.send(&message).await {
            tracing::warn!(peer = %peer, format, error = %e, "clipboard payload was not sent");
            return;
        }
    }
    let _ = tx.finish();
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// The last position of a movement goes out three times, everything
    /// before it once.
    #[tokio::test(start_paused = true)]
    async fn a_resting_cursor_is_reported_again() {
        let at = |seq, x| MotionDatagram::new(7, seq, x, 0);
        let (tx, rx) = watch::channel(at(0, 0));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let start = tokio::time::Instant::now();
        let flusher = tokio::spawn(flush_motion(rx, move |motion| {
            log.lock()
                .unwrap()
                .push((motion.seq, start.elapsed().as_millis()));
            false
        }));
        for seq in 1..=3 {
            tx.send_replace(at(seq, 10));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let seqs = |sent: &[(u32, u128)]| sent.iter().map(|(seq, _)| *seq).collect::<Vec<_>>();
        {
            let sent = sent.lock().unwrap();
            assert_eq!(seqs(&sent), [1, 2, 3, 3, 3]);
            assert!(sent[4].1 < 100, "{sent:?}");
        }
        // Moving on after a rest starts over.
        tx.send_replace(at(4, 20));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(seqs(&sent.lock().unwrap()), [1, 2, 3, 3, 3, 4, 4, 4]);
        drop(tx);
        flusher.await.unwrap();
    }

    /// The meter's rate is the most sends inside any one-second
    /// window, sliding: a burst straddling a second boundary counts
    /// whole, and sends a full second apart never share a window.
    #[test]
    fn motion_meter_max_rate_slides() {
        let meter = MotionMeter::default();
        let mut recent = VecDeque::new();
        let t0 = tokio::time::Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // 600 sends at 1 ms spacing from 500 ms: 500..1100 ms.
        for ms in 500..1100 {
            meter.note_sent(&mut recent, at(ms));
        }
        assert_eq!(meter.max_per_sec(), 600);
        // Sparse sends a second apart: the window holds one at a time.
        for s in 3..6 {
            meter.note_sent(&mut recent, at(s * 1000));
        }
        assert_eq!(meter.sent(), 603);
        assert_eq!(meter.max_per_sec(), 600);
        assert_eq!(recent.len(), 1);
    }
}
