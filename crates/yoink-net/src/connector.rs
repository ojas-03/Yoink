//! Keeping one canonical connection per peer (spec 3.6).
//!
//! Both devices of a pair dial each other (dual dialing), so up to two
//! connections may exist between them. [`LinkRegistry`] picks one
//! canonical link per peer with a rule both sides evaluate the same way,
//! and tells the caller which connection to close with
//! [`ERR_DUPLICATE`]. [`Redialer`] keeps an outgoing connection to one
//! peer, redialing with backoff whenever it is lost.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use yoink_proto::{CertFingerprint, DeviceId, MAX_ROOM_DEVICES};

pub use crate::endpoint::ERR_DUPLICATE;
use crate::endpoint::{Alpn, IDLE_TIMEOUT, PeerConnection, TransportEndpoint};
use crate::liveness::{
    BACKOFF_INITIAL_MS, BackoffSchedule, dial_candidates_parallel, random_jitter_permille,
    should_keep_outgoing_on_tie,
};

/// Hard cap on peers in one [`LinkRegistry`]. The engine already bounds
/// them: a room holds at most [`MAX_ROOM_DEVICES`] devices and at most as
/// many pending joiners, so this is the room roster plus the pending
/// list. A new peer beyond the cap is rejected.
pub const MAX_LINKS: usize = 2 * MAX_ROOM_DEVICES;

/// Bound on one redial attempt to one address: a handshake that has not
/// finished within the idle timeout would be declared dead by QUIC anyway.
pub const REDIAL_ATTEMPT_TIMEOUT: Duration = IDLE_TIMEOUT;

/// How long a session must last before its end resets the redial
/// backoff. A session that survives the idle timeout has exchanged
/// keep-alives and was really usable; a peer that accepts and then kills
/// the connection at once keeps backing off towards
/// [`BACKOFF_MAX_MS`](crate::liveness::BACKOFF_MAX_MS) instead of being
/// redialed every few hundred milliseconds forever.
pub const STABLE_SESSION: Duration = IDLE_TIMEOUT;

/// Shortest time between two dial starts of one [`Redialer`], even when
/// the address list keeps changing: the initial backoff delay, so address
/// churn can never dial faster than a fresh backoff would.
pub const MIN_DIAL_INTERVAL: Duration = Duration::from_millis(BACKOFF_INITIAL_MS);

/// Who dialed a connection, seen from this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// We dialed the peer.
    Outgoing,
    /// The peer dialed us.
    Incoming,
}

/// The verdict on a connection offered to a [`LinkRegistry`].
#[derive(Debug)]
pub enum Offer {
    /// The connection is now the peer's canonical link. `replaced` is the
    /// previous link, if any: the caller closes it with [`ERR_DUPLICATE`]
    /// (harmless if it is already closed) and from then on ignores its
    /// disconnect.
    Accepted {
        /// The link this one displaced.
        replaced: Option<PeerConnection>,
    },
    /// The connection lost: the caller closes it with [`ERR_DUPLICATE`].
    Rejected,
}

/// One canonical link.
#[derive(Debug)]
struct Link {
    /// The connection.
    conn: PeerConnection,
    /// Who dialed it.
    direction: Direction,
}

/// The canonical connection to each peer, keyed by the peer's
/// [`DeviceId`] as proven by the TLS handshake.
///
/// Rules for [`offer`](Self::offer), applied identically on both devices:
///
/// - The offered connection has already closed: rejected, so it never
///   displaces a live link.
/// - No current link, or the current link is closed: the new connection
///   is accepted.
/// - Both live, same direction: a reconnect replaced a stale session; the
///   new one is accepted and the old one returned for closing.
/// - Both live, different directions (simultaneous dual dial): the
///   connection dialed by the smaller [`DeviceId`] wins
///   ([`should_keep_outgoing_on_tie`]); the other is rejected or replaced.
///   Both devices therefore keep the same physical connection.
///
/// Holds at most [`MAX_LINKS`] peers.
#[derive(Debug)]
pub struct LinkRegistry {
    /// Our own id, for the tie-breaker.
    local: DeviceId,
    /// The canonical link per peer.
    links: HashMap<DeviceId, Link>,
}

impl LinkRegistry {
    /// An empty registry for the device `local`.
    pub fn new(local: DeviceId) -> Self {
        Self {
            local,
            links: HashMap::new(),
        }
    }

    /// Offers a freshly established connection; see the type docs for the
    /// rules. A connection to ourselves, one that has already closed, or
    /// one to a new peer while [`MAX_LINKS`] live links exist is rejected.
    /// Offering the current link again changes nothing.
    pub fn offer(&mut self, conn: PeerConnection, direction: Direction) -> Offer {
        let peer = conn.peer_device_id;
        // A connection that already closed can never be a link, and must
        // not displace a live one.
        if peer == self.local || conn.close_reason().is_some() {
            return Offer::Rejected;
        }
        if let Some(current) = self.links.get(&peer) {
            if current.conn.stable_id() == conn.stable_id() {
                return Offer::Accepted { replaced: None };
            }
            let current_live = current.conn.close_reason().is_none();
            if current_live && current.direction != direction {
                let winner = if should_keep_outgoing_on_tie(&self.local, &peer) {
                    Direction::Outgoing
                } else {
                    Direction::Incoming
                };
                if direction != winner {
                    return Offer::Rejected;
                }
            }
            let replaced = self.links.insert(peer, Link { conn, direction });
            return Offer::Accepted {
                replaced: replaced.map(|link| link.conn),
            };
        }
        if self.links.len() >= MAX_LINKS {
            self.links
                .retain(|_, link| link.conn.close_reason().is_none());
            if self.links.len() >= MAX_LINKS {
                return Offer::Rejected;
            }
        }
        self.links.insert(peer, Link { conn, direction });
        Offer::Accepted { replaced: None }
    }

    /// The canonical link to `peer`, if any. It may have closed since; the
    /// engine learns that from the connection and calls
    /// [`remove_if_current`](Self::remove_if_current).
    pub fn get(&self, peer: &DeviceId) -> Option<&PeerConnection> {
        self.links.get(peer).map(|link| &link.conn)
    }

    /// Who dialed the canonical link to `peer`.
    pub fn direction(&self, peer: &DeviceId) -> Option<Direction> {
        self.links.get(peer).map(|link| link.direction)
    }

    /// Removes the link to `peer` only if it is still the connection with
    /// `stable_id` ([`PeerConnection::stable_id`]). Returns whether it was
    /// removed. A disconnect from a session that was already replaced
    /// returns `false` and must be ignored, so a stale session never tears
    /// down its successor.
    ///
    /// quinn's stable id is the address of the connection's heap state:
    /// unique only while that connection is alive, and local to this
    /// side. Once it is freed, a new connection may reuse the address.
    /// Call this promptly from the task awaiting `closed()` on that same
    /// connection, which holds a handle and so keeps the id from being
    /// reused. Never call it later from a stored id.
    pub fn remove_if_current(&mut self, peer: &DeviceId, stable_id: usize) -> bool {
        let is_current = self
            .links
            .get(peer)
            .is_some_and(|link| link.conn.stable_id() == stable_id);
        if is_current {
            self.links.remove(peer);
        }
        is_current
    }

    /// The number of peers with a link, live or not yet removed.
    pub fn len(&self) -> usize {
        self.links.len()
    }

    /// Whether no peer has a link.
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }
}

/// A background task that keeps an outgoing connection to one peer.
///
/// It dials the peer's current candidate addresses with
/// [`dial_candidates_parallel`]; each established connection is sent on
/// the `out` channel, then the task waits until that connection closes.
/// After a failed dial or a closed connection it waits a
/// [`BackoffSchedule`] delay and dials again; the schedule restarts only
/// after a session that lasted [`STABLE_SESSION`]. A change of the
/// address list cuts a wait or an in-flight dial short and redials with
/// the new list, but dials never start less than [`MIN_DIAL_INTERVAL`]
/// apart. With no addresses it waits for some.
///
/// The connections it delivers belong to the receiver: stopping the task
/// leaves them open. The task ends when its [`RedialerHandle`] is stopped
/// or dropped, or when the `out` receiver is dropped.
pub struct Redialer {
    /// The endpoint to dial from.
    endpoint: Arc<TransportEndpoint>,
    /// The protocol to dial.
    alpn: Alpn,
    /// The peer's pinned certificate.
    expected_fp: CertFingerprint,
    /// The peer's current candidate addresses.
    addrs: watch::Receiver<Vec<SocketAddr>>,
    /// Whether the address sender still exists; once gone, the last list
    /// is used forever.
    addrs_open: bool,
    /// Whether the handle asked the task to stop dialing for now.
    paused: watch::Receiver<bool>,
    /// Where established connections go.
    out: mpsc::Sender<PeerConnection>,
}

impl fmt::Debug for Redialer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redialer")
            .field("peer", &self.expected_fp)
            .field("alpn", &self.alpn)
            .finish_non_exhaustive()
    }
}

/// Waits for a new address list. Never returns once the sender is gone.
async fn addrs_changed(rx: &mut watch::Receiver<Vec<SocketAddr>>, open: &mut bool) {
    if *open {
        if rx.changed().await.is_ok() {
            return;
        }
        *open = false;
    }
    std::future::pending::<()>().await;
}

/// Waits until the handle pauses the task. Never returns once the handle
/// is gone (the task is aborted then anyway).
async fn until_paused(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|paused| *paused).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Whether the peer closed the connection as the loser of a duplicate
/// tie-break; redialing straight away would only lose again.
fn closed_as_duplicate(reason: &quinn::ConnectionError) -> bool {
    matches!(
        reason,
        quinn::ConnectionError::ApplicationClosed(close)
            if close.error_code.into_inner() == u64::from(ERR_DUPLICATE)
    )
}

impl Redialer {
    /// Starts the task. `addrs` carries the peer's candidate addresses and
    /// may change at any time; `expected_fp` is the certificate the peer
    /// must present. Must be called inside a tokio runtime.
    pub fn spawn(
        endpoint: Arc<TransportEndpoint>,
        alpn: Alpn,
        expected_fp: CertFingerprint,
        addrs: watch::Receiver<Vec<SocketAddr>>,
        out: mpsc::Sender<PeerConnection>,
    ) -> RedialerHandle {
        let (pause_tx, paused) = watch::channel(false);
        let redialer = Self {
            endpoint,
            alpn,
            expected_fp,
            addrs,
            addrs_open: true,
            paused,
            out,
        };
        RedialerHandle {
            task: tokio::spawn(redialer.run()),
            pause: pause_tx,
        }
    }

    /// The redial loop.
    async fn run(mut self) {
        let peer = self.expected_fp.prefix_hex();
        let mut backoff = BackoffSchedule::new();
        let mut last_dial_start: Option<Instant> = None;
        loop {
            if *self.paused.borrow() {
                if self.paused.wait_for(|paused| !*paused).await.is_err() {
                    return;
                }
                // Resumed: the engine wants a link now.
                backoff.reset();
            }

            // However fast addresses churn, dials start at most every
            // MIN_DIAL_INTERVAL.
            if let Some(last) = last_dial_start {
                tokio::select! {
                    () = tokio::time::sleep_until(last + MIN_DIAL_INTERVAL) => {}
                    () = until_paused(&mut self.paused) => continue,
                    () = self.out.closed() => return,
                }
            }

            let addrs = self.addrs.borrow_and_update().clone();
            if addrs.is_empty() {
                // Nothing to dial: wait for addresses instead of spinning.
                tokio::select! {
                    () = addrs_changed(&mut self.addrs, &mut self.addrs_open) => {}
                    () = until_paused(&mut self.paused) => {}
                    () = self.out.closed() => return,
                }
                continue;
            }

            last_dial_start = Some(Instant::now());
            let dialed = tokio::select! {
                result = dial_candidates_parallel(
                    &self.endpoint,
                    &addrs,
                    self.alpn,
                    Some(self.expected_fp),
                    REDIAL_ATTEMPT_TIMEOUT,
                ) => result,
                () = addrs_changed(&mut self.addrs, &mut self.addrs_open) => {
                    backoff.reset();
                    continue;
                }
                () = until_paused(&mut self.paused) => continue,
                () = self.out.closed() => return,
            };

            match dialed {
                Ok(conn) => {
                    tracing::debug!(peer = %peer, "redialer connected");
                    let connected_at = Instant::now();
                    if self.out.send(conn.clone()).await.is_err() {
                        return;
                    }
                    let reason = tokio::select! {
                        reason = conn.closed() => reason,
                        () = self.out.closed() => return,
                    };
                    // Only a session that proved stable earns a fresh
                    // schedule; one killed right after the handshake keeps
                    // backing off.
                    if connected_at.elapsed() >= STABLE_SESSION && !closed_as_duplicate(&reason) {
                        backoff.reset();
                    }
                    tracing::debug!(peer = %peer, "redialer connection closed");
                }
                Err(e) => tracing::debug!(peer = %peer, error = %e, "redial failed"),
            }

            let delay = Duration::from_millis(backoff.next_delay_ms(random_jitter_permille()));
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = addrs_changed(&mut self.addrs, &mut self.addrs_open) => backoff.reset(),
                () = until_paused(&mut self.paused) => {}
                () = self.out.closed() => return,
            }
        }
    }
}

/// Controls a [`Redialer`] task. Dropping the handle stops the task.
#[derive(Debug)]
pub struct RedialerHandle {
    /// The task.
    task: JoinHandle<()>,
    /// Pauses and resumes dialing.
    pause: watch::Sender<bool>,
}

impl RedialerHandle {
    /// Stops the task at once, cancelling any dial in flight. Connections
    /// already delivered stay open.
    pub fn stop(self) {
        self.task.abort();
    }

    /// Stops starting new dials, for example while an incoming
    /// connection from the same peer is the canonical link. A dial in
    /// flight is cancelled; a delivered connection is left alone.
    pub fn pause(&self) {
        self.pause.send_replace(true);
    }

    /// Dials again at once after [`pause`](Self::pause), with a fresh
    /// backoff schedule.
    pub fn resume(&self) {
        self.pause.send_replace(false);
    }

    /// Whether the task has ended.
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for RedialerHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::time::{Duration, Instant};

    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::endpoint::{Alpn, ERR_NORMAL, PeerConnection};
    use crate::liveness::test_support::{Node, guard, mutually_pinned};

    /// A redialer from `a` to `b` and the channels around it.
    fn redial(
        a: &Node,
        b: &Node,
        addrs: Vec<std::net::SocketAddr>,
    ) -> (
        RedialerHandle,
        watch::Sender<Vec<std::net::SocketAddr>>,
        mpsc::Receiver<PeerConnection>,
    ) {
        let (addrs_tx, addrs_rx) = watch::channel(addrs);
        let (out_tx, out_rx) = mpsc::channel(4);
        let handle = Redialer::spawn(a.ep.clone(), Alpn::Yoink, b.fp(), addrs_rx, out_tx);
        (handle, addrs_tx, out_rx)
    }

    #[tokio::test]
    async fn killed_connection_reconnects_automatically_over_loopback() {
        let (a, b) = mutually_pinned();
        let (handle, _addrs, mut out) = redial(&a, &b, vec![b.addr()]);

        let server1 = guard(b.ep.accept()).await.unwrap().unwrap();
        let first = guard(out.recv()).await.unwrap();
        assert_eq!(first.peer_device_id, b.device_id());
        assert_eq!(server1.peer_device_id, a.device_id());

        // The server kills the session; the redialer notices and redials.
        server1.close(ERR_NORMAL, b"kill");
        let server2 = guard(b.ep.accept()).await.unwrap().unwrap();
        let second = guard(out.recv()).await.unwrap();
        assert_eq!(server2.peer_device_id, a.device_id());
        assert_eq!(second.peer_device_id, b.device_id());
        assert_ne!(first.stable_id(), second.stable_id());
        assert!(first.close_reason().is_some());
        assert!(second.close_reason().is_none());
        handle.stop();
    }

    #[tokio::test]
    async fn host_address_change_reconnects_via_updated_candidate_list() {
        let (a, b) = mutually_pinned();
        let (handle, addrs, mut out) = redial(&a, &b, vec![b.addr()]);

        let _server1 = guard(b.ep.accept()).await.unwrap().unwrap();
        let first = guard(out.recv()).await.unwrap();

        // The host goes away and comes back with the same identity on
        // another port.
        b.ep.close();
        guard(first.closed()).await;
        let moved = b.rebind();
        let new_addr = moved.local_addr().unwrap();
        assert_ne!(new_addr, b.addr());
        addrs.send(vec![new_addr]).unwrap();

        let server2 = guard(moved.accept()).await.unwrap().unwrap();
        let second = guard(out.recv()).await.unwrap();
        assert_eq!(server2.peer_device_id, a.device_id());
        assert_eq!(second.remote_addr, new_addr);
        assert_eq!(second.peer_fp, b.fp());
        assert!(second.close_reason().is_none());
        handle.stop();
    }

    #[tokio::test]
    async fn redialer_with_no_addresses_waits_for_some_then_dials() {
        let (a, b) = mutually_pinned();
        let (handle, addrs, mut out) = redial(&a, &b, Vec::new());
        tokio::task::yield_now().await;
        assert!(!handle.is_finished());
        assert!(out.try_recv().is_err());
        addrs.send(vec![b.addr()]).unwrap();
        let _server = guard(b.ep.accept()).await.unwrap().unwrap();
        let conn = guard(out.recv()).await.unwrap();
        assert_eq!(conn.peer_device_id, b.device_id());
        handle.stop();
    }

    #[tokio::test]
    async fn link_registry_replaces_stale_same_direction_and_ignores_old_disconnects() {
        let (a, b) = mutually_pinned();
        let dial = || async {
            let (dialed, accepted) = guard(async {
                tokio::join!(
                    a.ep.dial(b.addr(), Alpn::Yoink, Some(b.fp())),
                    b.ep.accept()
                )
            })
            .await;
            (dialed.unwrap(), accepted.unwrap().unwrap())
        };
        let (old, _old_server) = dial().await;
        let (new, new_server) = dial().await;
        let peer = b.device_id();

        let mut reg = LinkRegistry::new(a.device_id());
        assert!(reg.is_empty());
        assert!(matches!(
            reg.offer(old.clone(), Direction::Outgoing),
            Offer::Accepted { replaced: None }
        ));
        // A reconnect in the same direction replaces the stale session.
        match reg.offer(new.clone(), Direction::Outgoing) {
            Offer::Accepted {
                replaced: Some(replaced),
            } => assert_eq!(replaced.stable_id(), old.stable_id()),
            other => panic!("expected the old link to be replaced, got {other:?}"),
        }
        assert_eq!(reg.get(&peer).unwrap().stable_id(), new.stable_id());
        assert_eq!(reg.direction(&peer), Some(Direction::Outgoing));
        assert_eq!(reg.len(), 1);

        // The old session's disconnect is ignored.
        old.close(ERR_DUPLICATE, b"duplicate");
        assert!(!reg.remove_if_current(&peer, old.stable_id()));
        assert_eq!(reg.get(&peer).unwrap().stable_id(), new.stable_id());

        // A connection that has already closed is rejected and never
        // displaces the live link, whatever its direction.
        guard(old.closed()).await;
        for direction in [Direction::Outgoing, Direction::Incoming] {
            assert!(matches!(reg.offer(old.clone(), direction), Offer::Rejected));
            assert_eq!(reg.get(&peer).unwrap().stable_id(), new.stable_id());
        }

        // A closed current link is replaced by any new one, whatever its
        // direction.
        let mut reg_b = LinkRegistry::new(b.device_id());
        assert!(matches!(
            reg_b.offer(new_server.clone(), Direction::Incoming),
            Offer::Accepted { replaced: None }
        ));
        new.close(ERR_NORMAL, b"gone");
        guard(new.closed()).await;
        guard(new_server.closed()).await;
        let (third, third_server) = dial().await;
        assert!(matches!(
            reg_b.offer(third_server.clone(), Direction::Incoming),
            Offer::Accepted { replaced: Some(_) }
        ));
        match reg.offer(third.clone(), Direction::Incoming) {
            Offer::Accepted { .. } => {}
            Offer::Rejected => panic!("a closed link must not block a new one"),
        }
        assert_eq!(reg.get(&peer).unwrap().stable_id(), third.stable_id());

        // The current session's disconnect removes it.
        assert!(reg.remove_if_current(&peer, third.stable_id()));
        assert!(reg.get(&peer).is_none());
        assert!(!reg.remove_if_current(&peer, third.stable_id()));

        // A connection to ourselves is never a link.
        let mut self_reg = LinkRegistry::new(b.device_id());
        assert!(matches!(
            self_reg.offer(third.clone(), Direction::Outgoing),
            Offer::Rejected
        ));
    }

    #[tokio::test]
    async fn link_registry_enforces_hard_cap() {
        let hub = Node::new();
        let mut reg = LinkRegistry::new(hub.device_id());
        let mut spokes = Vec::new();
        for _ in 0..=MAX_LINKS {
            let spoke = Node::new();
            spoke.pins.insert(hub.fp());
            hub.pins.insert(spoke.fp());
            let (dialed, accepted) = guard(async {
                tokio::join!(
                    spoke.ep.dial(hub.addr(), Alpn::Yoink, Some(hub.fp())),
                    hub.ep.accept()
                )
            })
            .await;
            spokes.push((spoke, dialed.unwrap(), accepted.unwrap().unwrap()));
        }
        for (_, _, conn) in &spokes[..MAX_LINKS] {
            assert!(matches!(
                reg.offer(conn.clone(), Direction::Incoming),
                Offer::Accepted { replaced: None }
            ));
        }
        assert_eq!(reg.len(), MAX_LINKS);
        let extra = &spokes[MAX_LINKS].2;
        assert!(matches!(
            reg.offer(extra.clone(), Direction::Incoming),
            Offer::Rejected
        ));
        // A closed link frees its slot.
        let gone = &spokes[0].2;
        gone.close(ERR_NORMAL, b"gone");
        guard(gone.closed()).await;
        assert!(matches!(
            reg.offer(extra.clone(), Direction::Incoming),
            Offer::Accepted { replaced: None }
        ));
        assert_eq!(reg.len(), MAX_LINKS);
    }

    #[tokio::test]
    async fn redialer_stops_promptly_when_handle_dropped() {
        let (a, b) = mutually_pinned();
        let (handle, _addrs, mut out) = redial(&a, &b, vec![b.addr()]);
        let _server = guard(b.ep.accept()).await.unwrap().unwrap();
        let conn = guard(out.recv()).await.unwrap();

        let start = Instant::now();
        drop(handle);
        // The task drops its sender when it ends.
        assert!(guard(out.recv()).await.is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
        // Stopping leaves the delivered connection to its owner.
        assert!(conn.close_reason().is_none());

        // Stopping in the middle of a dial to an address that never
        // answers cancels it at once.
        let hole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let (handle, _addrs, mut out) = redial(&a, &b, vec![hole.local_addr().unwrap()]);
        tokio::task::yield_now().await;
        let start = Instant::now();
        handle.stop();
        assert!(guard(out.recv()).await.is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn paused_redialer_waits_and_resume_redials_immediately() {
        let (a, b) = mutually_pinned();
        let (handle, _addrs, mut out) = redial(&a, &b, vec![b.addr()]);
        let server1 = guard(b.ep.accept()).await.unwrap().unwrap();
        let first = guard(out.recv()).await.unwrap();

        // Paused: the session ends and no new dial starts.
        handle.pause();
        server1.close(ERR_NORMAL, b"kill");
        guard(first.closed()).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(500), b.ep.accept())
                .await
                .is_err(),
            "a paused redialer must not dial"
        );
        // Resumed: it dials again.
        handle.resume();
        let _server2 = guard(b.ep.accept()).await.unwrap().unwrap();
        let second = guard(out.recv()).await.unwrap();
        assert_ne!(second.stable_id(), first.stable_id());
    }
}
