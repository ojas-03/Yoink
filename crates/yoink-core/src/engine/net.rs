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

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use yoink_net::Alpn;
use yoink_net::connector::Direction;
use yoink_net::endpoint::{
    ControlSender, ERR_NORMAL, ERR_PROTOCOL, PeerConnection, PinSet, TransportEndpoint,
    TransportError,
};
use yoink_net::liveness::dial_candidates_parallel;
use yoink_net::pairing::{
    HostPairingGate, PairingCode, PairingError, run_host_pairing, run_joiner_pairing,
};
use yoink_platform::{Displays, DisplaysError};
use yoink_proto::{
    Capabilities, CertFingerprint, ControlMessage, DeviceId, Hello, RoomId, WireErrorCode,
};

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

/// What a network task reports to the engine.
pub(super) enum NetEvent {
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
    /// A local monitor enumeration finished: once at startup, then after
    /// each debounced change notification from the platform watcher.
    LocalDisplays(Result<Vec<yoink_layout::Monitor>, DisplaysError>),
    /// The mDNS browser's room list changed.
    DiscoveryChanged,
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
