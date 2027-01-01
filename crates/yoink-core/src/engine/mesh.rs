//! Member-to-member links (phase-3 §1.13). The host↔member link is the
//! only connection the room itself needs; a control session between two
//! members needs a direct one, dialed on demand by the first crossing
//! that wants it. Trust is roster membership: the redialer pins the
//! certificate the host vouched for, and an accepted connection must
//! have proved that same certificate before it may carry input.
//!
//! Lifetime is roster-scoped: a link outlives its session and is dropped
//! once the peer is no longer an online member, the room ends, or the
//! host changes (§1.12) — every session it carried has ended by then.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use yoink_net::Alpn;
use yoink_net::connector::{Direction, Redialer, RedialerHandle};
use yoink_net::endpoint::{ERR_NORMAL, TransportEndpoint};
use yoink_proto::{CertFingerprint, DeviceId, InputMessage};

use super::{Engine, NetEvent, net};
use crate::contract::RoomState;
use crate::room::MemberInfo;

/// A link to another non-host member of the room. Both ends hold one
/// once a session ran over it; the end that crossed also redials it.
pub(super) struct PeerLink {
    /// The certificate the roster vouches for: what the redialer pins
    /// and what an accepted connection must have proved.
    cert_fp: CertFingerprint,
    /// Our redialer; `None` while only the peer dialed — it redials a
    /// drop — until a crossing from here needs the link.
    dialer: Option<Dialer>,
    /// The session tag of the `Enter` attempt whose `OpenInput` waits for
    /// the link's control channel (all under `Observe`, §1.7); the
    /// machine's deadline bounds the wait.
    pub(super) awaiting: Option<u32>,
    /// That attempt's ordered messages, handed to the session's
    /// `input_pending` once the control channel is up.
    pub(super) pending: VecDeque<InputMessage>,
}

impl PeerLink {
    pub(super) fn new(cert_fp: CertFingerprint) -> Self {
        Self {
            cert_fp,
            dialer: None,
            awaiting: None,
            pending: VecDeque::new(),
        }
    }
}

/// A redialer to one member and the task passing its connections on, as
/// in `HostLink`.
struct Dialer {
    /// Keeps the connection; dropping it stops redialing.
    redialer: RedialerHandle,
    /// Passes the redialer's connections on as `NetEvent::Outgoing`.
    forward: JoinHandle<()>,
    /// The member's roster addresses, refreshed on roster changes.
    addrs: watch::Sender<Vec<SocketAddr>>,
}

impl Dialer {
    fn spawn(
        endpoint: Arc<TransportEndpoint>,
        cert_fp: CertFingerprint,
        addrs: Vec<SocketAddr>,
        net: mpsc::Sender<NetEvent>,
    ) -> Self {
        let (addrs_tx, addrs_rx) = watch::channel(addrs);
        let (out_tx, out_rx) = mpsc::channel(net::REDIAL_QUEUE);
        Self {
            redialer: Redialer::spawn(endpoint, Alpn::Yoink, cert_fp, addrs_rx, out_tx),
            forward: tokio::spawn(net::forward_redialed(out_rx, net)),
            addrs: addrs_tx,
        }
    }
}

impl Drop for Dialer {
    fn drop(&mut self) {
        self.forward.abort();
    }
}

/// The roster entry a member-to-member link to `peer` may serve: another
/// online non-host member, while this device is `Joined`. The host side
/// of every pair uses the canonical host↔member link, and outside a
/// joined room there is nobody to link with.
fn mesh_member(
    state: RoomState,
    roster: &[MemberInfo],
    me: DeviceId,
    peer: DeviceId,
) -> Option<&MemberInfo> {
    if state != RoomState::Joined || peer == me {
        return None;
    }
    roster
        .iter()
        .find(|m| m.device_id == peer && m.online && !m.is_host)
}

impl Engine {
    /// [`mesh_member`] against the live room.
    fn mesh_peer(&self, peer: DeviceId) -> Option<&MemberInfo> {
        let me = self.identity.as_ref()?.device_id();
        mesh_member(self.room_state(), self.room.as_ref()?.roster(), me, peer)
    }

    /// `ControlAction::EnsurePeerLink`: a crossing targets `target`. Only
    /// a member-to-member pair needs anything; a live connection is used
    /// as it is, otherwise a redialer dials the roster's addresses.
    pub(super) fn ensure_peer_link(&mut self, target: DeviceId) {
        let Some(member) = self.mesh_peer(target) else {
            return;
        };
        let (cert_fp, addrs) = (member.cert_fp, member.addrs.clone());
        // A live connection needs no second dial: its dialer — ours or
        // the peer's — already redials a drop.
        let live = self
            .links
            .get(&target)
            .is_some_and(|conn| conn.close_reason().is_none());
        let link = self
            .peer_links
            .entry(target)
            .or_insert_with(|| PeerLink::new(cert_fp));
        if link.dialer.is_none()
            && !live
            && let Some(endpoint) = self.endpoint.clone()
        {
            tracing::debug!(peer = %target.short_hex(), "dialing a member link");
            link.dialer = Some(Dialer::spawn(endpoint, cert_fp, addrs, self.net_tx.clone()));
        }
    }

    /// Whether a connection this device dialed to `peer` is a wanted
    /// member link (the `NetEvent::Outgoing` check).
    pub(super) fn dials_peer(&self, peer: &DeviceId) -> bool {
        self.peer_links
            .get(peer)
            .is_some_and(|link| link.dialer.is_some())
    }

    /// Whether an `Enter` attempt toward `peer` still waits for its link
    /// — a connection replaced before its control channel came up then
    /// carried nothing, and the attempt carries on over the new one.
    pub(super) fn awaits_peer_link(&self, peer: &DeviceId) -> bool {
        self.peer_links
            .get(peer)
            .is_some_and(|link| link.awaiting.is_some())
    }

    /// Whether `peer` may carry input over its canonical connection,
    /// asked at `ControlUp`. Unchanged for the host↔member link; between
    /// members only an online one whose roster certificate the
    /// connection proved — that peer's link is registered here, so it
    /// shares the roster-scoped lifetime. Anyone else gets no acceptor.
    /// While hosting every pinned connection is admitted: a member's
    /// control channel comes up before its join is approved, so the
    /// roster cannot gate it here; I9 check 2 refuses any `Enter` from a
    /// device that is not an online member.
    pub(super) fn admit_input_peer(&mut self, peer: DeviceId) -> bool {
        if self.room_state() == RoomState::Hosting
            || self
                .host_link
                .as_ref()
                .is_some_and(|link| link.host == peer)
        {
            return true;
        }
        let proved = self.links.get(&peer).map(|conn| conn.peer_fp);
        match self.mesh_peer(peer).map(|member| member.cert_fp) {
            Some(fp) if proved == Some(fp) => {
                self.peer_links
                    .entry(peer)
                    .or_insert_with(|| PeerLink::new(fp));
                true
            }
            _ => {
                tracing::debug!(peer = %peer.short_hex(), "not a member link; no input over it");
                false
            }
        }
    }

    /// After a connection to `peer` was offered: while the canonical link
    /// is the one the peer dialed, our dialer pauses — the dual dial
    /// resolved against us, and redialing would only lose again.
    pub(super) fn sync_peer_dialer(&self, peer: &DeviceId) {
        if self.links.direction(peer) == Some(Direction::Incoming)
            && let Some(dialer) = self.peer_links.get(peer).and_then(|l| l.dialer.as_ref())
        {
            dialer.redialer.pause();
        }
    }

    /// The canonical connection to `peer` ended: our dialer, if any, dials
    /// again at once.
    pub(super) fn peer_link_down(&self, peer: &DeviceId) {
        if let Some(dialer) = self.peer_links.get(peer).and_then(|l| l.dialer.as_ref()) {
            dialer.redialer.resume();
        }
    }

    /// Drops every link the room no longer vouches for — the peer went
    /// offline, left or changed certificate, or this device is not
    /// `Joined` — and refreshes the rest's dial candidates.
    pub(super) fn prune_peer_links(&mut self) {
        let mut gone = Vec::new();
        for (peer, link) in &self.peer_links {
            match self.mesh_peer(*peer) {
                Some(member) if member.cert_fp == link.cert_fp => {
                    if let Some(dialer) = &link.dialer {
                        dialer.addrs.send_if_modified(|addrs| {
                            let changed = *addrs != member.addrs;
                            if changed {
                                addrs.clone_from(&member.addrs);
                            }
                            changed
                        });
                    }
                }
                _ => gone.push(*peer),
            }
        }
        for peer in gone {
            self.drop_peer_link(peer);
        }
    }

    /// Drops every link: the host changed (§1.12).
    pub(super) fn drop_peer_links(&mut self) {
        let peers: Vec<DeviceId> = self.peer_links.keys().copied().collect();
        for peer in peers {
            self.drop_peer_link(peer);
        }
    }

    /// Forgets the link to `peer` and closes its connection, unless the
    /// connection now serves the room itself: the new host's link after a
    /// retarget, a member's while hosting, or a rank probe. The close runs
    /// the normal `ControlDown`, which ends any leg still on it.
    fn drop_peer_link(&mut self, peer: DeviceId) {
        if self.peer_links.remove(&peer).is_none() {
            return;
        }
        let serves_room = self.room_state() == RoomState::Hosting
            || self
                .host_link
                .as_ref()
                .is_some_and(|link| link.host == peer)
            || self.probe_peers.contains(&peer);
        tracing::debug!(peer = %peer.short_hex(), serves_room, "member link dropped");
        if !serves_room && let Some(conn) = self.links.get(&peer) {
            conn.close(ERR_NORMAL, b"member link dropped");
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn member(n: u8, online: bool, is_host: bool) -> MemberInfo {
        MemberInfo {
            device_id: DeviceId([n; 32]),
            cert_fp: CertFingerprint([n; 32]),
            name: format!("Peer {n}"),
            display_disambiguator: None,
            is_host,
            online,
            addrs: vec![SocketAddr::from(([127, 0, 0, 1], 4000 + u16::from(n)))],
            monitors: Vec::new(),
            sharing_paused: false,
        }
    }

    /// Roster-scoped lifetime (§1.13, §1.12): a link may serve only an
    /// online non-host member while this device is `Joined` — offline,
    /// departed and host peers lose it, and so does every peer once this
    /// device reconnects, hosts (promotion) or leaves.
    #[test]
    fn peer_links_follow_roster_membership_and_host() {
        let me = DeviceId([1; 32]);
        let roster = vec![
            member(9, true, true),
            member(1, true, false),
            member(2, true, false),
            member(3, false, false),
        ];
        let joined = |peer: u8| mesh_member(RoomState::Joined, &roster, me, DeviceId([peer; 32]));

        assert_eq!(joined(2).map(|m| m.device_id), Some(DeviceId([2; 32])));
        // Offline, departed, the host, ourselves.
        assert!(joined(3).is_none());
        assert!(joined(4).is_none());
        assert!(joined(9).is_none());
        assert!(joined(1).is_none());
        for state in [
            RoomState::Hosting,
            RoomState::Reconnecting,
            RoomState::Joining,
            RoomState::Idle,
        ] {
            assert!(
                mesh_member(state, &roster, me, DeviceId([2; 32])).is_none(),
                "{state:?}"
            );
        }
    }
}
