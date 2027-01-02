//! The engine's room and network handling: room commands, network events,
//! the tick, and carrying out the [`RoomAction`]s of the room machine.
//!
//! Links: [`LinkRegistry`] keeps one canonical connection per peer. Each
//! accepted connection gets a control session task and a writer queue in
//! `sessions`; events from a connection that is no longer canonical are
//! ignored. Pins: the endpoint's [`PinSet`](yoink_net::PinSet) is always
//! trusted peers ∪ the room's session fingerprints ∪ devices paired this
//! run that could not be saved. Redialing: a member keeps one
//! [`Redialer`] to the host while joining or in a room; it is paused
//! while the host's canonical link is incoming and dropped on leaving.
//! Member-to-member links (phase-3 §1.13) live in `mesh`.

use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use yoink_net::Alpn;
use yoink_net::connector::{Direction, Offer, Redialer};
use yoink_net::discovery::{AdvertisedRoom, MdnsAdvertiser, MdnsBrowser, sort_candidate_addrs};
use yoink_net::endpoint::{
    ERR_DUPLICATE, ERR_NORMAL, ERR_PROTOCOL, PeerConnection, TransportEndpoint,
};
use yoink_net::pairing::{HostPairingGate, PairingCode, PairingError};
use yoink_net::trust::TrustedPeer;
use yoink_platform::DisplaysError;
use yoink_proto::{
    Capabilities, CertFingerprint, ControlMessage, DeviceId, Hello, InputMessage, JoinDecision,
    ProtocolVersion, RoomId, WireCode, WireDeviceInfo, WireMember, check_layout,
};

use super::net::{self, HostCheck, JoinFailure, JoinerJob, NetEvent};
use super::{Engine, HostLink, PendingPairing, PendingSync, SYNC_CONFIRM_MS, Session, lock};
use crate::contract::{Event, Notice, RoomState, RoomTarget};
use crate::layout::LayoutAction;
use crate::layout_wire::{
    layout_device, layout_from_wire, layout_to_wire, monitor_from_wire, monitor_to_wire,
};
use crate::persistence::{MAX_SAVED_ROOMS, SavedRoom, load_layout, save_layout, save_saved_rooms};
use crate::room::{RoomAction, RoomAdvert, RoomMachine};

/// How long shutdown waits for close notifications to reach peers, so
/// they notice at once instead of after the idle timeout.
const SHUTDOWN_FLUSH: std::time::Duration = std::time::Duration::from_secs(1);

/// The age a room advert may have and still refresh a saved-room join
/// target's addresses (ADR 0009 §1.9): the host chain's `last_addrs` go
/// stale across restarts, while an advert this fresh is proof of life.
const RECLAIM_DISCOVERY_MS: u64 = 10_000;

/// Where a join goes, worked out from a [`RoomTarget`].
enum ResolvedJoin {
    /// A discovered or addressed host, paired first if untrusted.
    Peer(ResolvedTarget),
    /// A saved room: the machine walks the recorded host, then each
    /// `fallback_hosts` entry in rank order (ADR 0009 §1.9).
    Saved(SavedRoom),
}

/// Where a join goes, worked out from a [`RoomTarget`].
struct ResolvedTarget {
    /// The room asked for; `None` when joining by address.
    room_id: Option<RoomId>,
    /// Candidate addresses, best first.
    addrs: Vec<SocketAddr>,
    /// The host's id and certificate if it is already trusted, so no
    /// pairing is needed.
    trusted_host: Option<(DeviceId, CertFingerprint)>,
    /// What the host's certificate must match when pairing.
    check: HostCheck,
    /// What to call the host in a notice.
    label: String,
}

/// The notice for a failed join during pairing.
fn join_failure_notice(failure: JoinFailure, label: String) -> Notice {
    match failure {
        JoinFailure::Unreachable => Notice::FirewallBlocked { peer_name: label },
        JoinFailure::Rejected(code) => Notice::from_wire_error(code),
        JoinFailure::Pairing(PairingError::InvalidCode) => Notice::PairingFailed,
        JoinFailure::Pairing(PairingError::LockedOut { retry_after_secs }) => {
            Notice::PairingLockedOut {
                seconds: retry_after_secs,
            }
        }
        JoinFailure::WrongHost | JoinFailure::Pairing(_) | JoinFailure::Transport => {
            Notice::ProtocolError
        }
    }
}

impl Engine {
    // ----- setup and teardown -----

    /// Builds a fresh room machine for the current identity and name.
    /// Only called while not in a room.
    pub(super) fn rebuild_room_machine(&mut self) {
        let name = self.device_name();
        self.room = self.identity.as_ref().map(|identity| {
            RoomMachine::new(
                WireDeviceInfo {
                    id: identity.device_id(),
                    cert_fp: identity.cert_fingerprint(),
                    name: name.clone(),
                },
                Arc::clone(&self.clock),
            )
        });
        let remembered = self.remembered_devices();
        if let Some(room) = &mut self.room {
            room.set_remembered(remembered);
        }
        self.room_device_name = name;
    }

    /// Picks up a device name change once the device is out of any room.
    pub(super) fn refresh_room_machine(&mut self) {
        if self.room_state() == RoomState::Idle && self.room_device_name != self.device_name() {
            self.rebuild_room_machine();
        }
    }

    /// Devices the user chose to let into rooms without asking, with the
    /// certificate each must connect with.
    pub(super) fn remembered_devices(&self) -> BTreeMap<DeviceId, CertFingerprint> {
        self.trust
            .as_ref()
            .map(|trust| {
                trust
                    .list()
                    .into_iter()
                    .filter(|p| p.remember_for_rooms)
                    .map(|p| (p.device_id, p.cert_fp))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Starts browsing for rooms when mDNS is on.
    pub(super) fn start_discovery(&mut self) {
        if !self.enable_mdns || self.browser.is_some() {
            return;
        }
        let net = self.net_tx.clone();
        let on_change = Box::new(move || {
            // A full queue already holds a change to look at.
            let _ = net.try_send(NetEvent::DiscoveryChanged);
        });
        match MdnsBrowser::start(Arc::clone(&self.discovery), on_change) {
            Ok(browser) => self.browser = Some(browser),
            Err(e) => tracing::warn!(error = %e, "mdns browsing unavailable"),
        }
    }

    /// Binds the QUIC endpoint for the current identity and starts
    /// accepting. A failure raises [`Notice::NetworkUnavailable`].
    pub(super) fn start_endpoint(&mut self) {
        self.recompute_pins();
        let Some(identity) = &self.identity else {
            return;
        };
        match TransportEndpoint::bind(self.bind_addr, identity, self.pins.clone()) {
            Ok(endpoint) => {
                let endpoint = Arc::new(endpoint);
                self.listen_port = endpoint.local_addr().ok().map(|addr| addr.port());
                tracing::info!(port = ?self.listen_port, "listening");
                self.accept_task = Some(tokio::spawn(net::accept_loop(
                    Arc::clone(&endpoint),
                    self.net_tx.clone(),
                )));
                self.endpoint = Some(endpoint);
            }
            Err(e) => {
                tracing::warn!(error = %e, "the network endpoint could not be opened");
                self.raise(Notice::NetworkUnavailable);
            }
        }
        self.dirty = true;
    }

    /// Closes the endpoint and every connection on it.
    pub(super) fn stop_endpoint(&mut self) {
        self.host_link = None;
        self.peer_links.clear();
        if let Some(pairing) = self.pending_pairing.take() {
            pairing.task.abort();
        }
        if let Some((.., task)) = self.pending_probe.take() {
            task.abort();
        }
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        self.sessions.clear();
        if let Some(endpoint) = self.endpoint.take() {
            endpoint.close();
        }
        self.listen_port = None;
        self.dirty = true;
    }

    /// Stops networking when the last handle is gone. Connections close
    /// at once (members see the connection drop and start reconnecting);
    /// close notifications get a moment to go out.
    ///
    /// No goodbye is sent: a host's members go to `Reconnecting` and give
    /// up after 30 s. For members to see "room closed by host" (or the
    /// host to see a member leave) at once, the UI must send
    /// `Command::LeaveRoom` and wait for a snapshot in `RoomState::Idle`
    /// before dropping the last `CoreHandle`.
    pub(super) async fn shutdown(&mut self) {
        // I3/I10: a live control leg ends before the endpoint stops —
        // held injected keys are released and the `Leave` can still
        // flush during `wait_idle`.
        self.drop_loads();
        self.end_control_sessions();
        self.advertiser = None;
        self.browser = None;
        if let Some(task) = self.displays_task.take() {
            task.abort();
        }
        self.end_windows().await;
        self.end_transfers().await;
        // I10: received files leave the clipboard and the disk. Off this
        // thread, as another app may be holding the clipboard.
        let worker = self.release_clipboard();
        let cache = self.paths.files_cache();
        let clipboard = tokio::task::spawn_blocking(move || {
            drop(worker);
            super::files::remove(&cache);
        });
        let endpoint = self.endpoint.clone();
        if let Some(endpoint) = endpoint.as_ref().filter(|_| self.sessions.is_empty()) {
            // The goodbyes to a room just left are still on their way. Each
            // peer closes its connection once it has read them.
            let _ = timeout(SHUTDOWN_FLUSH, endpoint.wait_idle()).await;
        }
        self.stop_endpoint();
        if let Some(endpoint) = endpoint {
            let _ = timeout(SHUTDOWN_FLUSH, endpoint.wait_idle()).await;
        }
        // Ends the forward task instead of parking it on a dead queue.
        if let Some(sink) = self.capture_sink.take() {
            sink.close();
        }
        // I10: no swallow mode, hidden cursor or overlay outlives the
        // engine.
        self.stop_capture();
        let _ = clipboard.await;
    }

    /// Our `Hello` for every channel.
    pub(super) fn local_hello(&self) -> Option<Hello> {
        let identity = self.identity.as_ref()?;
        Some(Hello {
            version: ProtocolVersion::V1,
            capabilities: self.local_caps,
            device: WireDeviceInfo {
                id: identity.device_id(),
                cert_fp: identity.cert_fingerprint(),
                name: self.device_name(),
            },
        })
    }

    /// Replaces the endpoint's pins with trusted peers, the room's session
    /// fingerprints, saved-join target certificates and unsaved pairings.
    pub(super) fn recompute_pins(&mut self) {
        let mut pins: BTreeSet<CertFingerprint> = self
            .trust
            .as_ref()
            .map(|trust| trust.list().into_iter().map(|p| p.cert_fp).collect())
            .unwrap_or_default();
        pins.extend(self.session_fps.iter().copied());
        pins.extend(self.join_pins.iter().copied());
        pins.extend(self.unsaved_pins.iter().copied());
        self.pins.replace_all(pins);
    }

    /// The code to show while hosting.
    pub(super) fn current_code(&self) -> Option<PairingCode> {
        if self.room_state() != RoomState::Hosting {
            return None;
        }
        let gate = self.gate.as_ref()?;
        lock(gate).active_code().ok().cloned()
    }

    /// The code to show on a member: what its host has told it last.
    pub(super) fn hosts_code(&self) -> Option<PairingCode> {
        let link = self.host_link.as_ref()?;
        let (from, code) = self.hosts_code.as_ref()?;
        (self.room_state() == RoomState::Joined && *from == link.host).then(|| code.clone())
    }

    /// Where a new PC finds the host, seen from this member.
    pub(super) fn host_address(&self) -> Option<SocketAddr> {
        let link = self.host_link.as_ref()?;
        let conn = self.links.get(&link.host)?;
        let at = conn.remote_addr;
        let at = SocketAddr::new(at.ip().to_canonical(), at.port());
        (self.room_state() == RoomState::Joined).then_some(at)
    }

    /// Tells every member that was let in the code of now, if it has not heard it yet.
    /// Whoever still waits to be let in is no member and hears nothing.
    pub(super) fn share_code(&mut self) {
        if self.room_state() != RoomState::Hosting {
            return;
        }
        let code = self.current_code();
        for member in self.online_members() {
            let Some(session) = self.sessions.get_mut(&member) else {
                continue;
            };
            let hears = session.capabilities.contains(Capabilities::CODE);
            if !hears || session.told_code.as_ref() == Some(&code) {
                continue;
            }
            session.told_code = Some(code.clone());
            let code = code.as_ref().and_then(|code| {
                let digits = code.expose_display().as_bytes();
                digits.try_into().ok().map(WireCode)
            });
            self.send_control(member, ControlMessage::RoomCode { code });
        }
    }

    /// Only the host of this device's room has something to say here.
    fn on_room_code(&mut self, peer: DeviceId, code: Option<&WireCode>) {
        if self.host_link.as_ref().is_none_or(|link| link.host != peer) {
            return;
        }
        let digits = code.and_then(|code| std::str::from_utf8(&code.0).ok());
        let code = digits.and_then(|digits| PairingCode::parse(digits).ok());
        self.hosts_code = code.map(|code| (peer, code));
        self.dirty = true;
    }

    // ----- room commands -----

    /// Whether room commands can run; raises the reason if not.
    fn room_ready(&mut self) -> bool {
        let notice = if self.identity_corrupted {
            Notice::IdentityCorrupted
        } else if self.identity.is_none() || self.room.is_none() {
            // The identity could not be created (storage problem).
            Notice::StorageUnavailable
        } else if self.endpoint.is_none() {
            Notice::NetworkUnavailable
        } else {
            return true;
        };
        self.raise(notice);
        false
    }

    /// Hosts a new room.
    pub(super) fn create_room(&mut self, name: &str) {
        if !self.room_ready() {
            return;
        }
        // A quiet reclaim attempt yields to a user action (ADR 0009 §1.9).
        if self.room_state() != RoomState::Idle && !self.quiet_join_active() {
            self.raise(Notice::AlreadyInRoom);
            return;
        }
        self.stop_going_back();
        self.host_room(|room, port| room.create_room(name, port));
    }

    /// Hosts the room that `open` opens, with a fresh code and the stored
    /// layout.
    pub(super) fn host_room(
        &mut self,
        open: impl FnOnce(&mut RoomMachine, u16) -> Result<Vec<RoomAction>, Notice>,
    ) {
        let gate = match HostPairingGate::new(Arc::clone(&self.clock)) {
            Ok(gate) => gate,
            Err(e) => {
                tracing::error!(error = %e, "no pairing code could be drawn");
                self.raise(Notice::ProtocolError);
                return;
            }
        };
        let port = self.listen_port.unwrap_or_default();
        let remembered = self.remembered_devices();
        let Some(room) = &mut self.room else {
            return;
        };
        room.set_remembered(remembered);
        match open(room, port) {
            Ok(actions) => {
                self.gate = Some(Arc::new(Mutex::new(gate)));
                // The stored layout must be restored before the report
                // trigger in `after_room_change` runs, or this device
                // would be auto-placed as if the room were new.
                self.restore_layout();
                self.apply(actions);
            }
            Err(notice) => self.raise(notice),
        }
    }

    /// Joins a room: at once if the host is trusted, else after pairing.
    /// A saved room walks its host chain instead — no code is involved
    /// (ADR 0009 §1.9) — and a quiet reclaim attempt still running is
    /// cancelled rather than raising `AlreadyInRoom`.
    pub(super) fn join_room(&mut self, target: RoomTarget, code: Option<PairingCode>) {
        if !self.room_ready() {
            return;
        }
        if self.room_state() != RoomState::Idle && !self.quiet_join_active() {
            self.raise(Notice::AlreadyInRoom);
            return;
        }
        let resolved = match self.resolve_target(target) {
            Ok(resolved) => resolved,
            Err(notice) => {
                self.raise(notice);
                return;
            }
        };
        self.stop_going_back();
        let ResolvedJoin::Peer(resolved) = resolved else {
            if let ResolvedJoin::Saved(saved) = resolved {
                self.begin_saved_join(saved, false);
            }
            return;
        };
        if let Some((host, host_fp)) = resolved.trusted_host {
            if resolved.addrs.is_empty() {
                self.raise(Notice::FirewallBlocked {
                    peer_name: resolved.label,
                });
                return;
            }
            self.begin_join(resolved.room_id, host, host_fp, resolved.addrs);
            return;
        }
        let Some(code) = code else {
            // At a plain address there is no certificate to look up before the first
            // word, so it is read with one quick dial. Anything else needs a code.
            if resolved.room_id.is_none()
                && resolved.trusted_host.is_none()
                && let [addr] = resolved.addrs.as_slice()
            {
                self.probe_address(*addr);
            } else {
                self.raise(Notice::AuthenticationRequired);
            }
            return;
        };
        if resolved.addrs.is_empty() {
            self.raise(Notice::FirewallBlocked {
                peer_name: resolved.label,
            });
            return;
        }
        let (Some(endpoint), Some(hello)) = (self.endpoint.clone(), self.local_hello()) else {
            return;
        };
        self.next_attempt += 1;
        let id = self.next_attempt;
        let job = JoinerJob {
            attempt: id,
            endpoint,
            addrs: resolved.addrs.clone(),
            check: resolved.check,
            code,
            hello,
        };
        let task = tokio::spawn(net::joiner_pairing(job, self.net_tx.clone()));
        self.pending_pairing = Some(PendingPairing {
            id,
            room_id: resolved.room_id,
            addrs: resolved.addrs,
            label: resolved.label,
            task,
        });
        self.dirty = true;
    }

    /// One quick dial to read the certificate at an address, before anybody is
    /// asked for a code. A newer click replaces the probe that is still out.
    fn probe_address(&mut self, addr: SocketAddr) {
        let Some(endpoint) = self.endpoint.clone() else {
            self.raise(Notice::AuthenticationRequired);
            return;
        };
        if let Some((.., task)) = self.pending_probe.take() {
            task.abort();
        }
        self.next_attempt += 1;
        let attempt = self.next_attempt;
        let task = tokio::spawn(net::probe_address(
            attempt,
            endpoint,
            addr,
            self.net_tx.clone(),
        ));
        self.pending_probe = Some((attempt, addr, task));
    }

    /// The certificate at the address is read: a device this one already knows is
    /// connected to at once, every other one is asked for its code as ever.
    fn on_address_probed(
        &mut self,
        attempt: u64,
        addr: SocketAddr,
        who: Option<(DeviceId, CertFingerprint)>,
    ) {
        if !matches!(&self.pending_probe, Some((pending, ..)) if *pending == attempt) {
            return;
        }
        self.pending_probe = None;
        let trusted = who.and_then(|(device, fp)| {
            let known = self
                .trust
                .as_ref()?
                .list()
                .into_iter()
                .any(|p| p.cert_fp == fp);
            known.then_some((device, fp))
        });
        match trusted {
            Some((device, fp)) => self.begin_join(None, device, fp, vec![addr]),
            None => self.raise(Notice::AuthenticationRequired),
        }
    }

    /// Works out where a join goes. A saved room resolves to its whole
    /// entry: the machine orders it into the host-first walk, skipping
    /// this device — the self-marker means "I was hosting", so a click
    /// on it is a reclaim attempt through the fallback hosts, never a
    /// self-join (ADR 0009 §1.9).
    fn resolve_target(&self, target: RoomTarget) -> Result<ResolvedJoin, Notice> {
        match target {
            RoomTarget::Address(addr) => Ok(ResolvedJoin::Peer(ResolvedTarget {
                room_id: None,
                addrs: vec![addr],
                trusted_host: None,
                check: HostCheck::Any,
                label: addr.to_string(),
            })),
            RoomTarget::Discovered {
                room_id,
                host_fp_prefix,
            } => {
                let prefix = host_fp_prefix.to_ascii_lowercase();
                let seen = lock(&self.discovery)
                    .rooms()
                    .into_iter()
                    .find(|r| r.room_id == room_id && r.host_fp_prefix == prefix);
                // The prefix only picks the trusted peer; the redialer then
                // insists on its full certificate.
                let trusted_host = self.trust.as_ref().and_then(|trust| {
                    trust
                        .list()
                        .into_iter()
                        .find(|p| p.cert_fp.prefix_hex() == prefix)
                        .map(|p| (p.device_id, p.cert_fp))
                });
                let (addrs, label) = match seen {
                    Some(room) => (sort_candidate_addrs(&room.addrs, &[]), room.host_name),
                    None => (Vec::new(), prefix.clone()),
                };
                Ok(ResolvedJoin::Peer(ResolvedTarget {
                    room_id: Some(room_id),
                    addrs,
                    trusted_host,
                    check: HostCheck::Prefix(prefix),
                    label,
                }))
            }
            RoomTarget::Saved(room_id) => {
                let saved = self
                    .view
                    .saved_rooms
                    .iter()
                    .find(|r| r.room_id == room_id)
                    .ok_or(Notice::ProtocolError)?;
                Ok(ResolvedJoin::Saved(saved.clone()))
            }
        }
    }

    /// Joins a saved room by walking its host chain (ADR 0009 §1.9): the
    /// recorded host, then each fallback. Every target's certificate is
    /// pinned for the length of the attempt — the chain's entries were
    /// proven by this device's own handshakes — and dropped when the
    /// attempt ends (§1.10). `quiet` marks the startup reclaim: it ends
    /// silently and yields to a `create_room`/`join_room`.
    pub(super) fn begin_saved_join(&mut self, saved: SavedRoom, quiet: bool) {
        if self.room.is_none() {
            return;
        }
        self.join_pins = std::iter::once(saved.host_cert_fp)
            .chain(saved.fallback_hosts.iter().map(|h| h.cert_fp))
            .collect();
        self.recompute_pins();
        let Some(room) = &mut self.room else {
            return;
        };
        let actions = room.begin_saved_join(&saved, quiet);
        self.apply(actions);
    }

    /// Whether a quiet saved-room join — the way back (ADR 0025) — is
    /// running; a user action cancels it instead of raising
    /// `AlreadyInRoom` (ADR 0009 §1.9).
    pub(super) fn quiet_join_active(&self) -> bool {
        self.room
            .as_ref()
            .is_some_and(RoomMachine::quiet_join_active)
    }

    /// Starts joining a trusted host and dials it.
    fn begin_join(
        &mut self,
        room_id: Option<RoomId>,
        host: DeviceId,
        host_fp: CertFingerprint,
        addrs: Vec<SocketAddr>,
    ) {
        let Some(room) = &mut self.room else {
            return;
        };
        match room.begin_join(room_id, host) {
            Ok(actions) => {
                // A peer join never uses the saved-room chain's pins;
                // without this the cancelled quiet attempt's certs stay
                // pinned for the whole user `Joining` phase (§1.10).
                if !self.join_pins.is_empty() {
                    self.join_pins.clear();
                    self.recompute_pins();
                }
                self.start_host_link(host, host_fp, addrs);
                self.apply(actions);
            }
            Err(notice) => self.raise(notice),
        }
    }

    /// The host's answer to a join request.
    pub(super) fn answer_join(&mut self, device: DeviceId, allow: bool, remember: bool) {
        if !self.room_ready() {
            return;
        }
        let Some(room) = &mut self.room else {
            return;
        };
        let request = room
            .pending_joins()
            .iter()
            .find(|p| p.device_id == device)
            .cloned();
        match room.answer_join(device, allow, remember) {
            Ok(actions) => {
                let admitted = room.roster().iter().any(|m| m.device_id == device);
                // The request's certificate was checked against its
                // connection on arrival; it must still be the one the
                // device is connected with before it is remembered.
                if let (true, true, Some(request)) = (allow && remember, admitted, request)
                    && self.link_fp(&device) == Some(request.cert_fp)
                {
                    self.trust_peer(request.device_id, request.cert_fp, request.name, true);
                }
                self.apply(actions);
            }
            Err(notice) => self.raise(notice),
        }
    }

    /// Leaves the room, or stops a join still pairing or the search for the
    /// last room.
    pub(super) fn leave_room(&mut self) {
        if let Some(room) = self.looking_for().map(|saved| saved.room_id) {
            self.stay_away(room);
        }
        self.leave_with(RoomMachine::leave_room);
    }

    /// The same because this program ends. The next one goes back into the
    /// room, and this one does not turn around before that (ADR 0025).
    pub(super) fn leave_for_now(&mut self) {
        self.stop_going_back();
        self.leave_with(RoomMachine::leave_for_now);
    }

    fn leave_with(&mut self, leave: fn(&mut RoomMachine) -> Vec<RoomAction>) {
        if !self.room_ready() {
            return;
        }
        if let Some(pairing) = self.pending_pairing.take() {
            pairing.task.abort();
            self.dirty = true;
        }
        if let Some((.., task)) = self.pending_probe.take() {
            task.abort();
        }
        // The host keeps the final layout in `layouts.json` before the
        // machine forgets the room.
        if self.room_state() == RoomState::Hosting {
            self.persist_layout();
        }
        if let Some(room) = &mut self.room {
            let actions = leave(room);
            self.apply(actions);
        }
    }

    /// Host only: closes the room for everyone (ADR 0009 §1.11 — the
    /// pre-migration `leave_room` behaviour). `RoomClosed` to every
    /// member, pending joins denied, the reclaim marker dropped.
    /// A no-op unless the device is `Hosting`.
    pub(super) fn close_room(&mut self) {
        if !self.room_ready() {
            return;
        }
        if self.room_state() == RoomState::Hosting {
            self.persist_layout();
        }
        if let Some(room) = &mut self.room {
            let actions = room.close_room();
            self.apply(actions);
        }
    }

    /// Removes a member from the hosted room.
    pub(super) fn remove_member(&mut self, device: DeviceId) {
        if !self.room_ready() {
            return;
        }
        let Some(room) = &mut self.room else {
            return;
        };
        match room.remove_member(device) {
            Ok(actions) => self.apply(actions),
            Err(notice) => self.raise(notice),
        }
        // Same bookkeeping as a disconnect: a re-admitted member gets a
        // fresh catch-up and its restarted generation counter is heard.
        if self.room_state() == RoomState::Hosting {
            self.layout.on_member_offline(layout_device(device));
            self.catchup_sent.remove(&device);
        }
    }

    /// Replaces the room layout (spec 3.5). Only the host writes it, so a
    /// member asks the host (ADR 0027); where that does not know of this,
    /// the command is dropped. A stale `base_revision` or a rule-breaking
    /// layout raises [`Notice::LayoutUpdateRejected`].
    pub(super) fn replace_layout(&mut self, base_revision: u64, layout: yoink_layout::Layout) {
        let host = self.host_to_ask();
        if self.room_state() != RoomState::Hosting && host.is_none() {
            return;
        }
        // The command's payload is UI input; bound it like a wire layout
        // before the machine sees it.
        let wire = layout_to_wire(&layout);
        if check_layout(&wire).is_err() {
            self.raise(Notice::LayoutUpdateRejected);
            return;
        }
        if let Some(host) = host {
            self.layout_wish = Some(layout);
            let layout = wire;
            let wish = ControlMessage::LayoutWish {
                base_revision,
                layout,
            };
            return self.send_control(host, wish);
        }
        match self.layout.replace_layout(base_revision, layout) {
            Ok(actions) => {
                self.apply_layout(actions, 0);
                self.start_sync_watch();
            }
            Err(_) => self.raise(Notice::LayoutUpdateRejected),
        }
    }

    /// The host of the room this device is in, if it lets members change the
    /// layout.
    pub(super) fn host_to_ask(&self) -> Option<DeviceId> {
        let link = self.host_link.as_ref()?;
        let session = self.sessions.get(&link.host)?;
        let lets = session.capabilities.contains(Capabilities::ARRANGE);
        (self.room_state() == RoomState::Joined && lets).then_some(link.host)
    }

    /// Whether this device's sharing is paused reaches the host, so the
    /// whole room can show it. Said once when the link to the host stands
    /// up and after every change; a host of an older minor never hears it,
    /// and its roster simply never shows the state.
    pub(super) fn tell_host_status(&mut self) {
        if self.room_state() != RoomState::Joined {
            return;
        }
        let Some(host) = self.host_link.as_ref().map(|link| link.host) else {
            return;
        };
        let hears = self
            .sessions
            .get(&host)
            .is_some_and(|s| s.capabilities.contains(Capabilities::STATUS));
        if !hears {
            return;
        }
        let sharing_paused = self.settings.sharing_paused;
        let Some(me) = self
            .identity
            .as_ref()
            .map(yoink_net::identity::DeviceIdentity::device_id)
        else {
            return;
        };
        self.send_control(
            host,
            ControlMessage::MemberStatus {
                device: me,
                sharing_paused,
            },
        );
    }

    /// A member's user has moved a PC on the desk. It hears of the new
    /// layout like everybody else, or of the old one if that stays.
    fn on_layout_wish(&mut self, member: DeviceId, base: u64, wire: yoink_proto::WireLayout) {
        if self.room_state() != RoomState::Hosting || !self.online_members().contains(&member) {
            return;
        }
        let changed = layout_from_wire(&wire).ok();
        let changed = changed.and_then(|layout| self.layout.replace_layout(base, layout).ok());
        match changed {
            Some(actions) => self.apply_layout(actions, 0),
            None => {
                let layout = self.layout.layout();
                let (revision, layout) = (layout.revision, layout_to_wire(layout));
                self.send_control(member, ControlMessage::LayoutSync { revision, layout });
            }
        }
    }

    /// The host just wrote a layout for the Sync button (§P3b-A): watch
    /// for each online member's `LayoutAck` and report through
    /// [`Notice::LayoutSynced`]. Engine-initiated syncs (catch-up,
    /// auto-placement) are not watched.
    fn start_sync_watch(&mut self) {
        let expected: BTreeSet<DeviceId> = self.online_members();
        if expected.is_empty() {
            self.raise(Notice::LayoutSynced {
                confirmed: 0,
                total: 0,
                unconfirmed: Vec::new(),
            });
            self.pending_sync = None;
            return;
        }
        // A second Sync supersedes a watch still in flight: its newer
        // revision is what the report should describe.
        self.pending_sync = Some(PendingSync {
            revision: self.layout.layout().revision,
            confirmed: BTreeSet::new(),
            deadline_ms: self.clock.now_ms().saturating_add(SYNC_CONFIRM_MS),
            expected,
        });
    }

    /// A member confirmed the watched revision: report and stop once
    /// every expected member has acked.
    pub(super) fn on_layout_ack(&mut self, sender: DeviceId, revision: u64) {
        let Some(watch) = &mut self.pending_sync else {
            return;
        };
        if watch.revision != revision || !watch.expected.contains(&sender) {
            return;
        }
        watch.confirmed.insert(sender);
        self.finish_sync_watch_if_done(false);
    }

    /// The watch completes once every still-online expected member has
    /// confirmed; a member that went offline meanwhile is dropped from
    /// the count. Past the deadline the stragglers are named.
    pub(super) fn finish_sync_watch_if_done(&mut self, expired: bool) {
        // An offline member can no longer confirm; it picks the layout
        // up through catch-up when it is back.
        let online = self.online_members();
        let Some(watch) = &mut self.pending_sync else {
            return;
        };
        watch.expected.retain(|m| online.contains(m));
        if !watch.confirmed.is_superset(&watch.expected) && !expired {
            return;
        }
        let Some(watch) = self.pending_sync.take() else {
            return;
        };
        let unconfirmed: Vec<String> = watch
            .expected
            .difference(&watch.confirmed)
            .filter_map(|id| self.member_name(*id))
            .collect();
        self.raise(Notice::LayoutSynced {
            // A member can confirm and then drop before the watch
            // finished; it no longer counts toward either side.
            confirmed: watch.confirmed.intersection(&watch.expected).count(),
            total: watch.expected.len(),
            unconfirmed,
        });
    }

    /// A roster member's display name for the sync report.
    pub(super) fn member_name(&self, id: DeviceId) -> Option<String> {
        self.room.as_ref().and_then(|room| {
            room.roster()
                .iter()
                .find(|m| m.device_id == id)
                .map(|m| m.name.clone())
        })
    }

    // ----- network events -----

    /// Hands a message to the room machine, and notes who leaves with it. The
    /// host strikes off its list whoever has left; one that has only lost its
    /// connection stays on it.
    fn on_room_message(&mut self, peer: DeviceId, msg: ControlMessage) {
        let Some(room) = &mut self.room else {
            return;
        };
        let members = |room: &RoomMachine| -> Vec<DeviceId> {
            room.roster().iter().map(|m| m.device_id).collect()
        };
        let (listed, mut left) = match msg {
            ControlMessage::RosterSync { .. } => (members(room), Vec::new()),
            ControlMessage::LeaveRoom
            | ControlMessage::HostHandover { .. }
            | ControlMessage::RoomClosed => (Vec::new(), vec![peer]),
            _ => (Vec::new(), Vec::new()),
        };
        let actions = room.on_control_message(peer, msg);
        let now = members(room);
        left.extend(listed.into_iter().filter(|id| !now.contains(id)));
        for peer in left {
            self.note_leaving(peer);
        }
        self.apply(actions);
    }

    /// Handles one event from a network task.
    pub(super) fn on_net(&mut self, event: NetEvent) {
        // Test builds: a peer `Command::SimulateBlock` has cut off may
        // not stand a link up again until it is unblocked.
        #[cfg(any(test, feature = "test-hooks"))]
        {
            let conn = match &event {
                NetEvent::Incoming(conn) | NetEvent::Outgoing(conn) => Some(conn),
                _ => None,
            };
            if let Some(conn) = conn
                && self.peer_blocked(&conn.peer_device_id)
            {
                conn.close(ERR_NORMAL, b"blocked");
                return;
            }
        }
        match event {
            NetEvent::Incoming(conn) => match conn.alpn {
                Alpn::Pair => self.accept_pairing(conn),
                Alpn::Yoink => self.adopt_link(conn, Direction::Incoming),
            },
            NetEvent::Outgoing(conn) => {
                // Adopted when the host-link redialer asked for it, when
                // this engine's latest rank-probe beat dialed the peer
                // (ADR 0009 §1.8), or when a member link is dialing it
                // (phase-3 §1.13); anything else is stale work from a
                // dead task.
                let wanted = self
                    .host_link
                    .as_ref()
                    .is_some_and(|link| link.host == conn.peer_device_id)
                    || self.probe_peers.contains(&conn.peer_device_id)
                    || self.dials_peer(&conn.peer_device_id);
                if wanted {
                    self.adopt_link(conn, Direction::Outgoing);
                } else {
                    conn.close(ERR_NORMAL, b"not needed");
                }
            }
            NetEvent::Paired {
                room_id,
                device_id,
                cert_fp,
                name,
            } => {
                self.pairings_in_flight = self.pairings_in_flight.saturating_sub(1);
                if self.hosted_room_id() == Some(room_id) {
                    self.trust_peer(device_id, cert_fp, name, false);
                } else {
                    // The room closed while the device was pairing, so it
                    // was never asked in: it is not trusted, and the pin
                    // the pairing task added goes again.
                    tracing::debug!(peer = %cert_fp.prefix_hex(), "pairing finished after its room closed; not trusted");
                    self.recompute_pins();
                    self.dirty = true;
                }
            }
            NetEvent::PairFailed => {
                self.pairings_in_flight = self.pairings_in_flight.saturating_sub(1);
                // The attempt used up the code.
                self.dirty = true;
            }
            NetEvent::AddressProbed { attempt, addr, who } => {
                self.on_address_probed(attempt, addr, who);
            }
            NetEvent::JoinerPaired {
                attempt,
                host_device_id,
                host_fp,
                host_name,
                addr,
            } => {
                let Some(pairing) = self.take_pairing(attempt) else {
                    return;
                };
                tracing::info!(host = %host_fp.prefix_hex(), "paired with host");
                self.trust_peer(host_device_id, host_fp, host_name, false);
                let mut addrs = vec![addr];
                addrs.extend(pairing.addrs.iter().filter(|a| **a != addr));
                self.begin_join(pairing.room_id, host_device_id, host_fp, addrs);
            }
            NetEvent::JoinerFailed { attempt, failure } => {
                if let Some(pairing) = self.take_pairing(attempt) {
                    self.raise(join_failure_notice(failure, pairing.label));
                }
            }
            NetEvent::ControlUp {
                peer,
                stable_id,
                addrs,
                capabilities,
            } => {
                if !self.is_current(&peer, stable_id) {
                    return;
                }
                if let Some(session) = self.sessions.get_mut(&peer) {
                    session.capabilities = capabilities;
                }
                // Phase-3 §1.1: an INPUT-capable peer may open an input
                // channel on this connection at any time; phase-4 adds
                // clipboard-fetch channels on the same link. One
                // dispatcher accepts every stream (two accept loops
                // would race `accept_bi` and eat each other's streams);
                // it is started now that the control stream is
                // consumed. The datagram reader rides INPUT too.
                if (capabilities.contains(Capabilities::INPUT)
                    || capabilities.contains(Capabilities::CLIPBOARD))
                    && self.admit_input_peer(peer)
                    && let Some(conn) = self.links.get(&peer).cloned()
                    && let Some(hello) = self.local_hello()
                {
                    tokio::spawn(net::channel_acceptor(
                        conn.clone(),
                        hello,
                        self.net_tx.clone(),
                    ));
                    if capabilities.contains(Capabilities::INPUT) {
                        tokio::spawn(net::motion_reader(conn, self.net_tx.clone()));
                    }
                }
                // A crossing that dialed this member link waited for it.
                self.open_awaited_input(peer);
                if let Some(room) = &mut self.room {
                    if self
                        .host_link
                        .as_ref()
                        .is_some_and(|link| link.host == peer)
                    {
                        room.set_host_link_up(true);
                    }
                    let actions = room.on_control_connected(peer, addrs, capabilities);
                    self.apply(actions);
                    if self
                        .host_link
                        .as_ref()
                        .is_some_and(|link| link.host == peer)
                    {
                        self.tell_host_status();
                    }
                }
            }
            NetEvent::Control {
                peer,
                stable_id,
                msg,
            } => {
                if !self.is_current(&peer, stable_id) {
                    return;
                }
                if !self.certificates_match_link(peer, &msg) {
                    tracing::debug!(
                        peer = %peer.short_hex(),
                        "control message names a certificate the connection did not prove; dropped"
                    );
                    if let Some(conn) = self.links.get(&peer) {
                        conn.close(ERR_PROTOCOL, b"certificate mismatch");
                    }
                    return;
                }
                // Test builds: a device standing in for a 1.1 build (see
                // `Command::SetCapabilities`) cannot decode the host
                // migration messages. A real one fails the decode and its
                // control session ends, so this one closes the link.
                #[cfg(any(test, feature = "test-hooks"))]
                if !self
                    .local_caps
                    .contains(yoink_proto::Capabilities::MIGRATION)
                    && matches!(
                        msg,
                        ControlMessage::RoomSuccession(_)
                            | ControlMessage::HostHandover { .. }
                            | ControlMessage::HostIs { .. }
                    )
                {
                    if let Some(conn) = self.links.get(&peer) {
                        conn.close(ERR_PROTOCOL, b"undecodable message");
                    }
                    return;
                }
                // Display reports and layout syncs belong to the layout
                // machine, not the room machine. QUIC delivers a
                // connection's control messages in order and this dispatch
                // applies them on the one engine thread, so a member
                // always adopts the `LayoutSync` for revision N before
                // processing the relayed report whose auto-placement
                // produced revision N + 1; losing that order would leave
                // the member with a locally computed position the host
                // never corrects.
                match msg {
                    ControlMessage::DisplayReport {
                        device,
                        generation,
                        monitors,
                    } => self.on_display_report(peer, device, generation, monitors),
                    ControlMessage::LayoutSync { revision, layout } => {
                        self.on_layout_sync(peer, revision, layout);
                    }
                    ControlMessage::LayoutAck { revision } => {
                        self.on_layout_ack(peer, revision);
                    }
                    ControlMessage::LayoutWish {
                        base_revision,
                        layout,
                    } => self.on_layout_wish(peer, base_revision, layout),
                    msg @ (ControlMessage::ClipboardOffer { .. }
                    | ControlMessage::ClipboardRevoke { .. }
                    | ControlMessage::ClipboardFetch { .. }
                    | ControlMessage::ClipboardGone { .. }) => {
                        self.on_clipboard_wire(peer, msg);
                    }
                    ControlMessage::RoomCode { code } => self.on_room_code(peer, code.as_ref()),
                    ControlMessage::TakeFiles { id } => self.on_take_files(peer, id),
                    ControlMessage::FilesRefused { id } => self.on_files_refused(peer, id),
                    msg => self.on_room_message(peer, msg),
                }
            }
            NetEvent::ControlDown(conn) => self.on_control_down(&conn),
            NetEvent::InputUp {
                peer,
                stable_id,
                input,
            } => {
                if !(self.is_current(&peer, stable_id)
                    && self
                        .sessions
                        .get(&peer)
                        .is_some_and(|s| s.stable_id == stable_id))
                {
                    // A channel on a stale connection: its writer and
                    // flusher die with the dropped handles.
                    return;
                }
                self.on_input_up(peer, input);
            }
            NetEvent::Input {
                peer,
                stable_id,
                channel_id,
                msg,
            } => {
                if !self.is_current(&peer, stable_id) {
                    return;
                }
                // A channel's session tag is learned from its first
                // tagged message (the acceptor side doesn't know it at
                // `InputUp`); `send_input` and `on_input_down` route by
                // it.
                if let Some(tag) = net::msg_session(&msg)
                    && let Some(session) = self.sessions.get_mut(&peer)
                {
                    if session
                        .input_in
                        .as_ref()
                        .is_some_and(|i| i.channel_id == channel_id)
                    {
                        session.in_session = Some(tag);
                    }
                    if session
                        .input_out
                        .as_ref()
                        .is_some_and(|i| i.channel_id == channel_id)
                    {
                        session.out_session = Some(tag);
                    }
                }
                // Which channel the message rode: ours (`opened`) or
                // the peer's — under mutual control both legs can carry
                // the same session tag, so the machine splits `Leave`s
                // and keepalives by channel alone (ADR 0013). A channel
                // id matching neither slot is a replaced channel's late
                // message — dropped.
                let Some(opened) = self.sessions.get(&peer).and_then(|session| {
                    if session
                        .input_out
                        .as_ref()
                        .is_some_and(|i| i.channel_id == channel_id)
                    {
                        Some(true)
                    } else if session
                        .input_in
                        .as_ref()
                        .is_some_and(|i| i.channel_id == channel_id)
                    {
                        Some(false)
                    } else {
                        None
                    }
                }) else {
                    return;
                };
                // Session-lifecycle messages are rare and exactly what
                // a bug report needs — log them, not the chatter.
                match &msg {
                    InputMessage::Enter { session, .. } => {
                        tracing::info!(peer = %peer.short_hex(), session, "enter received");
                    }
                    InputMessage::EnterAnswer { session, answer } => {
                        tracing::info!(peer = %peer.short_hex(), session, ?answer, "enter answered");
                    }
                    InputMessage::Leave { session } => {
                        tracing::info!(peer = %peer.short_hex(), session, "leave received");
                    }
                    InputMessage::Fault { session, kind } => {
                        tracing::info!(peer = %peer.short_hex(), session, ?kind, "fault received");
                    }
                    _ => {}
                }
                if let InputMessage::SendWindow { session } = msg {
                    if !opened {
                        self.on_send_window(peer, session);
                    }
                } else if self.on_drag_message(peer, &msg, opened) {
                    return;
                }
                let now = self.clock.now_ms();
                self.drive_control_ctx(|machine, ctx| {
                    machine.on_input(peer, &msg, opened, now, ctx)
                });
            }
            NetEvent::InputDown {
                conn,
                channel_id,
                opened,
                session,
            } => self.on_input_down(&conn, channel_id, opened, session),
            NetEvent::Motion {
                peer,
                stable_id,
                datagram,
            } => {
                if !self.is_current(&peer, stable_id) {
                    return;
                }
                let now = self.clock.now_ms();
                self.drive_control_ctx(|machine, ctx| machine.on_motion(peer, datagram, now, ctx));
            }
            NetEvent::LocalInput(event) => self.on_capture_event(event),
            NetEvent::SystemEvent(event) => self.on_session_event(event),
            NetEvent::Drag(event) => self.on_drag_event(event),
            NetEvent::LocalDisplays(result) => self.on_local_displays(result),
            NetEvent::DiscoveryChanged => self.refresh_discovered(),
            NetEvent::Start { state, wanted } => self.on_start_state(state, wanted),
            NetEvent::Update(state) => self.on_update(state),
            NetEvent::ClipboardChanged(change) => self.on_clipboard_change(change),
            NetEvent::ClipboardRead(done) => self.on_clipboard_read(*done),
            NetEvent::ClipboardWritten(done) => self.on_clipboard_written(*done),
            NetEvent::Files(event) => self.on_files(*event),
            NetEvent::Windows(event) => self.on_windows(*event),
            NetEvent::ClipboardFetchDone {
                peer,
                stable_id,
                offer_id,
                format,
                result,
            } => {
                if !self.is_current(&peer, stable_id) {
                    return;
                }
                self.on_clipboard_fetch_done(peer, offer_id, format, result);
            }
        }
    }

    /// The pending pairing for `attempt`, removed; `None` if it is stale.
    fn take_pairing(&mut self, attempt: u64) -> Option<PendingPairing> {
        if self.pending_pairing.as_ref().map(|p| p.id) != Some(attempt) {
            return None;
        }
        self.dirty = true;
        self.pending_pairing.take()
    }

    /// Whether `stable_id` is the peer's canonical connection.
    pub(super) fn is_current(&self, peer: &DeviceId, stable_id: usize) -> bool {
        self.links.get(peer).map(PeerConnection::stable_id) == Some(stable_id)
    }

    /// The certificate the peer's current connection proved in its TLS
    /// handshake.
    fn link_fp(&self, peer: &DeviceId) -> Option<CertFingerprint> {
        self.links.get(peer).map(|conn| conn.peer_fp)
    }

    /// Checks the certificates a control message claims against what the
    /// transport proved, before the room machine sees it (invariant I8).
    /// Messages carry fingerprints as plain data; only the TLS handshake
    /// proves one, so every fingerprint that ends up in a prompt, the
    /// trust store, the roster or a saved room must pass here first.
    ///
    /// - `JoinRequest`: the sender must name itself with exactly the
    ///   certificate of its connection.
    /// - `Approved` and `RosterSync`: the sender's own roster entry (the
    ///   host's) must carry the certificate of its connection, and our own
    ///   entry ours. The other members' certificates cannot be checked
    ///   here: they come from the host, which is the trust anchor for the
    ///   room (it verified each one against that member's connection
    ///   before admitting it).
    /// - `RoomSuccession`: if the sender names itself as the original
    ///   host, with the certificate of its connection.
    fn certificates_match_link(&self, peer: DeviceId, msg: &ControlMessage) -> bool {
        let Some(link_fp) = self.link_fp(&peer) else {
            return false;
        };
        let own = self
            .identity
            .as_ref()
            .map(|identity| (identity.device_id(), identity.cert_fingerprint()));
        let roster_ok = |members: &[WireMember]| {
            members.iter().all(|member| {
                let device = &member.device;
                if device.id == peer {
                    device.cert_fp == link_fp
                } else if let Some((own_id, own_fp)) = own
                    && device.id == own_id
                {
                    device.cert_fp == own_fp
                } else {
                    true
                }
            })
        };
        match msg {
            ControlMessage::JoinRequest { device, .. } => {
                device.id == peer && device.cert_fp == link_fp
            }
            ControlMessage::JoinDecision(JoinDecision::Approved { members, .. })
            | ControlMessage::RosterSync { members, .. } => roster_ok(members),
            ControlMessage::RoomSuccession(record) => {
                record.original_host.id != peer || record.original_host.cert_fp == link_fp
            }
            _ => true,
        }
    }

    /// Serves an incoming pairing connection while hosting.
    fn accept_pairing(&mut self, conn: PeerConnection) {
        let (gate, room_id) = match (&self.gate, self.hosted_room_id()) {
            (Some(gate), Some(room_id)) => (Arc::clone(gate), room_id),
            _ => {
                conn.close(ERR_PROTOCOL, b"not hosting");
                return;
            }
        };
        if self.pairings_in_flight >= net::MAX_CONCURRENT_PAIRINGS {
            tracing::debug!("pairing refused: too many in flight");
            conn.close(ERR_NORMAL, b"busy");
            return;
        }
        let (Some(hello), Some(identity)) = (self.local_hello(), self.identity.as_ref()) else {
            conn.close(ERR_NORMAL, b"unavailable");
            return;
        };
        let host_fp = identity.cert_fingerprint();
        self.pairings_in_flight += 1;
        tokio::spawn(net::host_pairing(
            conn,
            room_id,
            hello,
            gate,
            host_fp,
            self.pins.clone(),
            self.net_tx.clone(),
        ));
    }

    /// Offers a `yoink/1` connection to the registry and, if it becomes
    /// the canonical link, starts its control session.
    fn adopt_link(&mut self, conn: PeerConnection, direction: Direction) {
        let peer = conn.peer_device_id;
        let stable_id = conn.stable_id();
        match self.links.offer(conn.clone(), direction) {
            Offer::Rejected => {
                conn.close(ERR_DUPLICATE, b"duplicate");
                self.sync_peer_dialer(&peer);
            }
            Offer::Accepted { replaced } => {
                if let Some(old) = replaced {
                    old.close(ERR_DUPLICATE, b"replaced");
                    // The old link's own disconnect is now stale and will
                    // be ignored, so report it here.
                    self.on_link_replaced(peer);
                }
                self.sync_peer_dialer(&peer);
                if self.sessions.get(&peer).map(|s| s.stable_id) == Some(stable_id) {
                    return;
                }
                let Some(hello) = self.local_hello() else {
                    self.links.remove_if_current(&peer, stable_id);
                    conn.close(ERR_NORMAL, b"unavailable");
                    return;
                };
                let (writer, outbox) = mpsc::channel(net::WRITER_QUEUE);
                self.sessions.insert(
                    peer,
                    Session {
                        stable_id,
                        writer,
                        capabilities: Capabilities::default(),
                        told_code: None,
                        input_in: None,
                        input_out: None,
                        input_pending: VecDeque::new(),
                        in_session: None,
                        out_session: None,
                        motion_seq: 0,
                        out_meter: None,
                    },
                );
                tokio::spawn(net::control_session(
                    conn,
                    direction,
                    hello,
                    self.net_tx.clone(),
                    outbox,
                ));
                if direction == Direction::Incoming
                    && let Some(link) = &self.host_link
                    && link.host == peer
                {
                    link.redialer.pause();
                }
            }
        }
    }

    /// A new connection replaced a peer's canonical link before the old
    /// one's disconnect was handled. For an established session (our
    /// host while joined, or an online member while hosting) that counts
    /// as a lost connection, so the member asks to rejoin on the new link
    /// and the host marks it online again; otherwise a member could stay
    /// "joined" on a link the host considers gone. A joiner still waiting
    /// or a pending request just carries on over the new link.
    fn on_link_replaced(&mut self, peer: DeviceId) {
        // The replaced conn's `InputDown`s are filtered by `stable_id`,
        // so the leg it carried is ended here rather than by the lease.
        // An attempt still waiting for its member link had nothing on
        // the old conn: it opens on the new one (a dual dial, §1.13).
        if !self.awaits_peer_link(&peer) {
            self.drive_control_ctx(|machine, ctx| machine.on_link_down(peer, ctx));
        }
        let is_host = self
            .host_link
            .as_ref()
            .is_some_and(|link| link.host == peer);
        let Some(room) = &mut self.room else {
            return;
        };
        let established = match room.state() {
            RoomState::Joined => is_host,
            RoomState::Hosting => room
                .roster()
                .iter()
                .any(|m| m.device_id == peer && m.online && !m.is_host),
            _ => false,
        };
        if established {
            let actions = room.on_peer_disconnected(peer);
            self.apply(actions);
        }
        // The old link never reports ControlDown: this is the
        // disconnect's bookkeeping, same as `on_control_down` — the
        // rejoining member gets a catch-up and its restarted generation
        // counter is heard.
        if self.room_state() == RoomState::Hosting {
            self.layout.on_member_offline(layout_device(peer));
            self.catchup_sent.remove(&peer);
        }
    }

    /// The certificate a device is known by: its trust entry, else its
    /// current connection.
    pub(super) fn known_fp(&self, device: &DeviceId) -> Option<CertFingerprint> {
        self.trust
            .as_ref()
            .and_then(|trust| trust.get(device))
            .map(|peer| peer.cert_fp)
            .or_else(|| self.link_fp(device))
    }

    /// After the user forgot a paired device: it is no longer pinned or
    /// remembered, and a live link to it is closed unless it is in the
    /// current room. A roster member keeps its session, because the room
    /// still vouches for it (its certificate stays pinned through
    /// `AllowSessionFingerprints` until it leaves); it must pair again for
    /// any later room. Closing goes through the normal disconnect path,
    /// so a pending join request from it is dropped too.
    pub(super) fn after_device_forgotten(&mut self, device: DeviceId, fp: Option<CertFingerprint>) {
        if let Some(fp) = fp {
            self.unsaved_pins.remove(&fp);
        }
        self.recompute_pins();
        let remembered = self.remembered_devices();
        let in_room = match &mut self.room {
            Some(room) => {
                room.set_remembered(remembered);
                room.roster().iter().any(|m| m.device_id == device)
            }
            None => false,
        };
        if !in_room && let Some(conn) = self.links.get(&device) {
            tracing::debug!(peer = %device.short_hex(), "closing the link to a forgotten device");
            conn.close(ERR_NORMAL, b"forgotten");
        }
        self.dirty = true;
    }

    /// A control connection ended.
    fn on_control_down(&mut self, conn: &PeerConnection) {
        let peer = conn.peer_device_id;
        let stable_id = conn.stable_id();
        if !self.links.remove_if_current(&peer, stable_id) {
            return;
        }
        if self.sessions.get(&peer).map(|s| s.stable_id) == Some(stable_id) {
            self.sessions.remove(&peer);
        }
        if let Some(link) = &self.host_link
            && link.host == peer
        {
            link.redialer.resume();
        }
        self.peer_link_down(&peer);
        if let Some(room) = &mut self.room {
            if self
                .host_link
                .as_ref()
                .is_some_and(|link| link.host == peer)
            {
                room.set_host_link_up(false);
            }
            let actions = room.on_peer_disconnected(peer);
            self.apply(actions);
        }
        // A dead canonical link takes its input channel with it; the
        // machine ends the leg fail-open (§1.12).
        self.drive_control_ctx(|machine, ctx| machine.on_link_down(peer, ctx));
        // The host forgets a disconnected member's report watermark so a
        // returning member's restarted generation counter is not
        // silenced; its monitors and links stay in the map (spec 1.6).
        // The catch-up mark goes too: a rejoin re-sends everything.
        if self.room_state() == RoomState::Hosting {
            self.layout.on_member_offline(layout_device(peer));
            self.catchup_sent.remove(&peer);
        }
    }

    /// An `InputUp` for `peer`'s session: the channel lands in
    /// `input_in` or `input_out` by who opened it, and our channel's
    /// pending `Enter`/`Leave` drain into its writer.
    fn on_input_up(&mut self, peer: DeviceId, input: net::InputSession) {
        let Some(session) = self.sessions.get_mut(&peer) else {
            return;
        };
        if input.opened {
            session.out_meter = Some(Arc::clone(&input.meter));
            // A second `InputUp` for a re-opened attempt replaces the
            // dead one — the machine sees no channel churn either way.
            let replaced = session.input_out.replace(input);
            debug_assert!(replaced.is_none() || session.out_session.is_some());
            let Some(input) = &session.input_out else {
                return;
            };
            while let Some(msg) = session.input_pending.pop_front() {
                if input.writer.try_send(msg).is_err() {
                    session.input_pending.clear();
                    break;
                }
            }
        } else {
            // A replaced channel has no learned tag yet: the stale
            // `in_session` belongs to the dead one.
            session.in_session = None;
            session.input_in = Some(input);
        }
    }

    /// Starts the redialer that keeps a link to the host.
    fn start_host_link(
        &mut self,
        host: DeviceId,
        host_fp: CertFingerprint,
        addrs: Vec<SocketAddr>,
    ) {
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        let (addrs_tx, addrs_rx) = watch::channel(addrs);
        let (out_tx, out_rx) = mpsc::channel(net::REDIAL_QUEUE);
        let redialer = Redialer::spawn(endpoint, Alpn::Yoink, host_fp, addrs_rx, out_tx);
        let forward = tokio::spawn(net::forward_redialed(out_rx, self.net_tx.clone()));
        self.host_link = Some(HostLink {
            host,
            cert_fp: host_fp,
            redialer,
            forward,
            _addrs: addrs_tx,
        });
    }

    /// Points the host link at `host` — a succession candidate, the old
    /// host again or a `HostIs` hint (ADR 0009 §1.6): the old redialer is
    /// dropped, a new one pins `cert_fp`, and a link that already stands
    /// is used at once. The member's layout machine is told the host
    /// changed so the next `LayoutSync` wins at any revision (§1.8).
    fn retarget_host_link(
        &mut self,
        host: DeviceId,
        cert_fp: CertFingerprint,
        addrs: Vec<SocketAddr>,
    ) {
        let existing = self.links.get(&host).map(|conn| {
            (
                conn.remote_addr,
                self.sessions
                    .get(&host)
                    .map(|session| session.capabilities)
                    .unwrap_or_default(),
            )
        });
        if self
            .host_link
            .as_ref()
            .is_some_and(|link| link.host == host && link.cert_fp == cert_fp)
        {
            // Same target: refresh the dial candidates in place. A
            // graceful walk re-points every engine tick, and respawning
            // the redialer would abort any handshake still in flight.
            let link = self.host_link.as_ref();
            if let Some(link) = link {
                let _ = link._addrs.send(addrs);
            }
        } else {
            self.start_host_link(host, cert_fp, addrs);
        }
        self.layout.on_host_changed();
        if let Some((addr, caps)) = existing
            && let Some(room) = &mut self.room
        {
            let actions = room.on_control_connected(host, vec![addr], caps);
            self.apply(actions);
        }
    }

    /// The room machine promoted this device to host (ADR 0009 §1.7): it
    /// takes over with a fresh pairing gate and writes the layout it
    /// already holds — the layout history carries on, nothing is
    /// restored. Every other member starts offline on the display map
    /// too, so a rejoining member's fresh report is always heard, and
    /// every rejoiner gets the full catch-up again.
    fn on_promoted(&mut self) {
        match HostPairingGate::new(Arc::clone(&self.clock)) {
            Ok(gate) => self.gate = Some(Arc::new(Mutex::new(gate))),
            Err(e) => {
                tracing::error!(error = %e, "no pairing code could be drawn");
                self.raise(Notice::ProtocolError);
            }
        }
        let own = self
            .identity
            .as_ref()
            .map(yoink_net::identity::DeviceIdentity::device_id);
        if let Some(room) = &self.room {
            for member in room.roster() {
                if Some(member.device_id) != own {
                    self.layout
                        .on_member_offline(layout_device(member.device_id));
                }
            }
        }
        self.catchup_sent.clear();
        self.persist_layout();
    }

    /// Stores a paired device in the trust store (keeping an earlier
    /// "remember for rooms" choice for the same certificate) and pins it.
    fn trust_peer(
        &mut self,
        device_id: DeviceId,
        cert_fp: CertFingerprint,
        name: String,
        remember_for_rooms: bool,
    ) {
        let existing = self
            .trust
            .as_ref()
            .and_then(|t| t.get(&device_id))
            .filter(|p| p.cert_fp == cert_fp)
            .cloned();
        let peer = TrustedPeer {
            device_id,
            cert_fp,
            name,
            paired_unix_secs: existing
                .as_ref()
                .map_or_else(|| self.clock.unix_secs(), |p| p.paired_unix_secs),
            remember_for_rooms: remember_for_rooms
                || existing.is_some_and(|p| p.remember_for_rooms),
        };
        let saved = self.trust.as_mut().map(|trust| trust.upsert(peer));
        if !matches!(saved, Some(Ok(()))) {
            if let Some(Err(e)) = saved {
                tracing::warn!(error = %e, "paired device could not be saved");
            }
            self.unsaved_pins.insert(cert_fp);
            self.raise(Notice::StorageUnavailable);
        }
        self.recompute_pins();
        self.dirty = true;
    }

    // ----- timers -----

    /// The periodic tick: room timers, code rotation, discovery expiry.
    pub(super) fn on_tick(&mut self) {
        if let Some(room) = &mut self.room {
            let actions = room.on_tick();
            if !actions.is_empty() {
                self.apply(actions);
            }
        }
        self.probe_higher_ranked();
        if self.room_state() == RoomState::Hosting
            && self.current_code() != self.view.host_pairing_code
        {
            self.dirty = true;
        }
        self.share_code();
        if lock(&self.discovery).prune_expired() {
            self.refresh_discovered();
        }
        self.check_sync_watch();
        self.expire_notices();
        self.sent_files_tick();
        self.look_at_round_trips();
        self.go_back();
        // It may have got another one, or none.
        let hosts = self.room_state() == RoomState::Hosting;
        let address = hosts.then(yoink_net::own_address).flatten();
        if self.address != address {
            (self.address, self.dirty) = (address, true);
        }
    }

    /// How long it takes to each PC and back. It is never quite the same, and small
    /// changes are not worth a new snapshot.
    fn look_at_round_trips(&mut self) {
        let members = self.room.iter().flat_map(|room| room.roster());
        let now = members.filter_map(|member| {
            let conn = self.links.get(&member.device_id)?;
            let open = conn.close_reason().is_none();
            open.then(|| (member.device_id, conn.rtt()))
        });
        let now: BTreeMap<DeviceId, Duration> = now.collect();
        let shown = &self.view.round_trips;
        let is_near = |(peer, rtt): (&DeviceId, &Duration)| {
            let before = shown.get(peer);
            before.is_some_and(|before| before.abs_diff(*rtt) <= *before / 5)
        };
        if now.len() != shown.len() || !now.iter().all(is_near) {
            self.view.round_trips = now;
            self.dirty = true;
        }
    }

    /// Drives the Sync watch: drops gone members and reports the result
    /// once everyone confirmed or the wait is over.
    fn check_sync_watch(&mut self) {
        let expired = self
            .pending_sync
            .as_ref()
            .is_some_and(|w| self.clock.now_ms() >= w.deadline_ms);
        self.finish_sync_watch_if_done(expired);
    }

    /// The room this device hosts; `None` unless hosting.
    fn hosted_room_id(&self) -> Option<RoomId> {
        (self.room_state() == RoomState::Hosting)
            .then(|| self.room.as_ref().and_then(RoomMachine::room_id))
            .flatten()
    }

    /// Copies the discovered rooms into the snapshot, without our own.
    /// A fresh advert for a room being joined through its saved chain
    /// also refreshes that target's addresses (ADR 0009 §1.9): the chain
    /// only proves the certificate; the advert is fresher addressing.
    pub(super) fn refresh_discovered(&mut self) {
        let own = self.hosted_room_id();
        let now = self.clock.now_ms();
        let rooms: Vec<_> = lock(&self.discovery)
            .rooms()
            .into_iter()
            .filter(|r| Some(r.room_id) != own)
            .collect();
        let joining = self.room.as_ref().and_then(RoomMachine::saved_join_room);
        if let Some(room_id) = joining {
            let mut actions = Vec::new();
            for advert in &rooms {
                if advert.room_id == room_id
                    && now.saturating_sub(advert.last_seen_ms) <= RECLAIM_DISCOVERY_MS
                    && let Some(room) = &mut self.room
                {
                    actions.extend(room.refresh_join_addrs(&advert.host_fp_prefix, &advert.addrs));
                }
            }
            self.apply(actions);
        }
        self.look_for_room_among(rooms.iter().map(|room| room.room_id));
        if rooms != self.view.discovered {
            self.view.discovered = rooms;
            self.dirty = true;
        }
    }

    // ----- room actions -----

    /// Carries out what the room machine asked for.
    pub(super) fn apply(&mut self, actions: Vec<RoomAction>) {
        for action in actions {
            match action {
                RoomAction::SendControl { to, msg } => self.send_control(to, msg),
                RoomAction::DisconnectPeer { peer } => {
                    self.disconnect_peer(peer);
                    // A locally-initiated close echoes no
                    // PeerDisconnected/ControlDown, so the same
                    // bookkeeping runs here: a rejoin re-sends the
                    // catch-up and hears the member's restarted
                    // generation counter. No-ops for peers that were
                    // never members (denied or pending joiners).
                    if self.room_state() == RoomState::Hosting {
                        self.layout.on_member_offline(layout_device(peer));
                        self.catchup_sent.remove(&peer);
                    }
                }
                RoomAction::AllowSessionFingerprints(fps) => {
                    self.session_fps = fps;
                    self.recompute_pins();
                }
                RoomAction::StartAdvertising(advert) => self.advertise(&advert),
                RoomAction::StopAdvertising => self.advertiser = None,
                RoomAction::EmitNotice(notice) => self.raise(notice),
                RoomAction::EmitJoinRequested {
                    device_id,
                    name,
                    fp_prefix,
                } => self.outbox.push(Event::JoinRequested {
                    device_id,
                    name,
                    fp_prefix,
                }),
                RoomAction::SaveRoom(saved) => self.save_room(saved),
                RoomAction::SendLayoutCatchup { to } => {
                    // Emitted mid-step-down: the machine's state is
                    // already `Reconnecting`, so the post-apply pass
                    // cannot see this member come online — send it now.
                    self.catchup_sent.insert(to);
                    self.send_layout_catchup(to);
                }
                RoomAction::ForgetSavedRoom { room_id } => {
                    let before = self.view.saved_rooms.len();
                    self.view.saved_rooms.retain(|r| r.room_id != room_id);
                    if self.view.saved_rooms.len() != before {
                        self.store_saved_rooms();
                    }
                }
                RoomAction::StayAway { room_id } => self.stay_away(room_id),
                RoomAction::Promoted => {
                    // A host change ends every input session (§1.12).
                    self.end_control_sessions();
                    self.on_promoted();
                    self.drop_peer_links();
                }
                RoomAction::RetargetHost {
                    host,
                    cert_fp,
                    addrs,
                } => {
                    self.end_control_sessions();
                    self.retarget_host_link(host, cert_fp, addrs);
                    // After the retarget: a link to the new host stays.
                    self.drop_peer_links();
                }
            }
        }
        self.after_room_change();
        // A member that just came online — admitted, remembered and
        // auto-admitted, or rejoining — missed every report sent before
        // now; the catch-up brings its display map level with the room's.
        // Reports still in flight are covered by the relay instead.
        if self.room_state() == RoomState::Hosting {
            for member in self.online_members() {
                if self.catchup_sent.insert(member) {
                    self.send_layout_catchup(member);
                }
            }
        }
        self.dirty = true;
    }

    /// Drops what only made sense in the previous room state.
    fn after_room_change(&mut self) {
        let state = self.room_state();
        if !matches!(
            state,
            RoomState::Joining | RoomState::Joined | RoomState::Reconnecting
        ) {
            self.host_link = None;
            self.hosts_code = None;
        }
        // Member links live as long as the roster vouches for both ends
        // (§1.13).
        self.prune_peer_links();
        if state != RoomState::Hosting {
            self.gate = None;
            self.advertiser = None;
            // Left Hosting: an in-flight probe dial that lands late
            // must not be adopted into a link we no longer want.
            self.probe_peers.clear();
            // A Sync watch only makes sense on the host: the members
            // now answer its successor (or nobody).
            self.pending_sync = None;
        }
        // Our monitors are reported once per stint: on becoming the host
        // they feed back through the machine (which relays them to the
        // members), on approval they go to the host. The flag resets
        // outside those states so a member re-reporting after a link
        // flap is not skipped — the host forgets a disconnected member's
        // report watermark. When the monitors arrive later, the
        // `LocalDisplays` event itself carries out the report.
        if matches!(state, RoomState::Hosting | RoomState::Joined) {
            if !self.layout_reported {
                self.layout_reported = true;
                if let Some(monitors) = self.local_monitors.clone() {
                    let actions = self.layout.on_local_displays(monitors);
                    self.apply_layout(actions, 0);
                }
            }
        } else {
            self.layout_reported = false;
        }
        // The saved-room join's target certificates are pinned for the
        // length of the attempt only (ADR 0009 §1.10): once it lands,
        // the roster's session pins cover the room; once it ends, nobody
        // may keep them.
        if state != RoomState::Joining && !self.join_pins.is_empty() {
            self.join_pins.clear();
            self.recompute_pins();
        }
        // Not in a room means no legs at all: peers are unreachable and
        // the machine forgets the session ids it allocated (§1.12).
        if !matches!(state, RoomState::Hosting | RoomState::Joined) {
            self.end_control_sessions();
            if let Some(control) = &mut self.control {
                control.reset();
            }
            self.edge.reset();
        }
        if state == RoomState::Idle {
            if !self.session_fps.is_empty() {
                self.session_fps.clear();
                self.recompute_pins();
            }
            self.layout.reset();
            self.layout_wish = None;
            self.catchup_sent.clear();
            self.refresh_room_machine();
        }
    }

    /// Queues a control message for a peer's current session. A message
    /// that cannot be queued (the peer stopped reading and its queue is
    /// full, or its writer failed) is not dropped silently: losing an
    /// approval or a roster would leave the peer out of step with the
    /// room. The link is closed instead, which goes through the normal
    /// disconnect; the member reconnects and the rejoin resends the
    /// current state.
    pub(super) fn send_control(&mut self, to: DeviceId, msg: ControlMessage) {
        #[cfg(any(test, feature = "test-hooks"))]
        {
            if self.silenced.contains(&to) {
                return;
            }
        }
        #[cfg(any(test, feature = "test-hooks"))]
        let msg = self.tamper_outgoing(to, msg);
        let Some(session) = self.sessions.get(&to) else {
            tracing::debug!(peer = %to.short_hex(), "no session; message dropped");
            return;
        };
        let reason = match session.writer.try_send(msg) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full(_)) => "control queue full",
            Err(mpsc::error::TrySendError::Closed(_)) => "control writer stopped",
        };
        let stable_id = session.stable_id;
        match self
            .links
            .get(&to)
            .filter(|conn| conn.stable_id() == stable_id)
        {
            Some(conn) if conn.close_reason().is_none() => {
                tracing::warn!(peer = %to.short_hex(), reason, "control message not queued; closing the link");
                conn.close(ERR_NORMAL, b"control backlog");
            }
            _ => {
                tracing::debug!(peer = %to.short_hex(), reason, "link already closed or replaced; message dropped");
            }
        }
    }

    /// Closes the peer's current link after what was queued for it is
    /// sent.
    fn disconnect_peer(&mut self, peer: DeviceId) {
        let session = self.sessions.remove(&peer);
        if let Some(conn) = self.links.get(&peer).cloned() {
            self.links.remove_if_current(&peer, conn.stable_id());
            if session.is_none() {
                conn.close(ERR_NORMAL, b"bye");
            }
        }
        // Dropping the session's queue lets its writer flush and close.
        drop(session);
        // Nothing of the peer is heard any more, not even that its input
        // channels have ended.
        self.drive_control_ctx(|machine, ctx| machine.on_link_down(peer, ctx));
    }

    /// Starts or updates the mDNS advert for the hosted room.
    fn advertise(&mut self, advert: &RoomAdvert) {
        if !self.enable_mdns {
            return;
        }
        let Some(identity) = &self.identity else {
            return;
        };
        let host_name = self.device_name();
        let room = AdvertisedRoom {
            protocol_major: ProtocolVersion::V1.major,
            room_id: advert.room_id,
            room_name: advert.room_name.clone(),
            host_name: host_name.clone(),
            member_count: advert.member_count,
            host_fp_prefix: identity.cert_fingerprint().prefix_hex(),
            // A promoted member's machine does not know its listen port;
            // the bound endpoint always does.
            port: self.listen_port.unwrap_or(advert.port),
        };
        match &mut self.advertiser {
            Some(advertiser) => {
                if let Err(e) = advertiser.update(&room) {
                    tracing::warn!(error = %e, "mdns advert could not be updated");
                }
            }
            None => match MdnsAdvertiser::start(&room, &host_name) {
                Ok(advertiser) => self.advertiser = Some(advertiser),
                Err(e) => tracing::warn!(error = %e, "mdns advertising unavailable"),
            },
        }
    }

    // ----- layout sync -----

    /// The platform enumerated the local monitors (once at startup, then
    /// after each debounced change event). The machine answers with
    /// `SendDisplayReport`, which is carried out only in a room.
    fn on_local_displays(&mut self, result: Result<Vec<yoink_layout::Monitor>, DisplaysError>) {
        match result {
            Ok(monitors) => {
                self.displays_failed = false;
                self.local_monitors = Some(monitors.clone());
                let actions = self.layout.on_local_displays(monitors);
                self.apply_layout(actions, 0);
            }
            Err(e) => {
                // One notice per failure streak is enough.
                if !self.displays_failed {
                    self.displays_failed = true;
                    tracing::warn!(error = %e, "display enumeration failed");
                    self.raise(Notice::DisplaysUnavailable);
                }
            }
        }
    }

    /// A `DisplayReport` arrived on `peer`'s session. The engine checks
    /// direction (I8): while hosting only an online member may report,
    /// and only its own monitors; while joined reports come from the
    /// host, which relays every member's report (and its own) to the
    /// whole room.
    fn on_display_report(
        &mut self,
        sender: DeviceId,
        device: DeviceId,
        generation: u64,
        wire: Vec<yoink_proto::WireMonitor>,
    ) {
        let monitors: Vec<yoink_layout::Monitor> =
            match wire.iter().map(monitor_from_wire).collect() {
                Ok(monitors) => monitors,
                Err(e) => {
                    tracing::debug!(
                        peer = %sender.short_hex(),
                        error = %e,
                        "display report over the bounds; dropped"
                    );
                    return;
                }
            };
        let accepted = match self.room_state() {
            RoomState::Hosting => {
                device == sender
                    && self.room.as_ref().is_some_and(|room| {
                        room.roster()
                            .iter()
                            .any(|m| m.device_id == sender && !m.is_host && m.online)
                    })
            }
            // On a member, `sender` is the host relaying a first-hand
            // report (`device` names the reporting device).
            RoomState::Joined => self
                .host_link
                .as_ref()
                .is_some_and(|link| link.host == sender),
            _ => false,
        };
        if !accepted {
            return;
        }
        let actions = self.layout.on_display_report(
            layout_device(sender),
            layout_device(device),
            generation,
            monitors,
        );
        self.apply_layout(actions, generation);
        // §1.9: `vpos` re-clamps to the new monitor union; if the
        // monitor that held it is gone the session ends.
        self.drive_control_ctx(|machine, ctx| machine.on_displays(device, ctx));
    }

    /// A `LayoutSync` arrived: a full layout replacement from the host.
    /// Accepted only while joined and only from the host; the machine
    /// keeps the highest revision. Every adopted sync is acked so the
    /// host's Sync button can report who has it (§P3b-A).
    fn on_layout_sync(&mut self, sender: DeviceId, revision: u64, wire: yoink_proto::WireLayout) {
        if self.room_state() != RoomState::Joined
            || !self
                .host_link
                .as_ref()
                .is_some_and(|link| link.host == sender)
        {
            return;
        }
        let layout = match layout_from_wire(&wire) {
            Ok(layout) => layout,
            Err(e) => {
                tracing::debug!(
                    peer = %sender.short_hex(),
                    error = %e,
                    "layout sync over the bounds; dropped"
                );
                return;
            }
        };
        // Everything comes in order. So if this is not what was asked for, the room had
        // changed before, or it cannot be like that.
        let wish = self.layout_wish.take();
        let refused = wish.is_some_and(|wish| {
            (wish.links, wish.positions) != (layout.links.clone(), layout.positions.clone())
        });
        let actions = self.layout.on_layout_sync(layout);
        self.apply_layout(actions, 0);
        if refused {
            self.raise(Notice::LayoutUpdateRejected);
        }
        // Only an adopted sync counts: a stale one left our revision
        // behind `revision`.
        if self.layout.layout().revision >= revision {
            self.send_control(sender, ControlMessage::LayoutAck { revision });
        }
    }

    /// Carries out what the layout machine asked for. `report_generation`
    /// is the generation of the display report being processed; the host
    /// relays it verbatim so every member tracks the same watermark.
    ///
    /// Member-side machines emit the same actions deterministically, but
    /// only the host writes the layout (decision 1.4) and keeps
    /// `layouts.json`, so `BroadcastLayoutSync`, `RelayDisplays` and
    /// `PersistLayout` are carried out only while hosting.
    fn apply_layout(&mut self, actions: Vec<LayoutAction>, report_generation: u64) {
        for action in actions {
            match action {
                LayoutAction::BroadcastLayoutSync { revision, layout } => {
                    if self.room_state() == RoomState::Hosting {
                        self.send_all_members(ControlMessage::LayoutSync {
                            revision,
                            layout: layout_to_wire(&layout),
                        });
                    }
                }
                LayoutAction::RelayDisplays { from, monitors } => {
                    if self.room_state() == RoomState::Hosting {
                        self.send_all_members(ControlMessage::DisplayReport {
                            device: from,
                            generation: report_generation,
                            monitors: monitors.iter().map(monitor_to_wire).collect(),
                        });
                    }
                }
                LayoutAction::SendDisplayReport { to, monitors } => {
                    self.send_display_report(to, monitors);
                }
                LayoutAction::PersistLayout => {
                    if self.room_state() == RoomState::Hosting {
                        self.persist_layout();
                    }
                }
            }
        }
        // The layout just moved: legs re-validate their link direction
        // (I9 check 3) and `vpos` re-anchors (§1.9).
        self.drive_control_ctx(|machine, ctx| machine.on_layout(ctx));
        // A `LayoutSync` or display report may also have moved the
        // room's devices: redraw a shown map.
        self.sync_map();
        self.screens_changed();
        self.dirty = true;
    }

    /// Our monitors leave this device as a `DisplayReport`: to the host
    /// while joined, or fed back through the machine while hosting — the
    /// host's own display-map entry updates and the report reaches the
    /// members as a relay.
    fn send_display_report(&mut self, to: Option<DeviceId>, monitors: Vec<yoink_layout::Monitor>) {
        let Some(me) = self
            .identity
            .as_ref()
            .map(yoink_net::identity::DeviceIdentity::device_id)
        else {
            return;
        };
        match self.room_state() {
            RoomState::Hosting => {
                let generation = self.next_report_generation();
                let me = layout_device(me);
                let actions = self.layout.on_display_report(me, me, generation, monitors);
                self.apply_layout(actions, generation);
            }
            // A member only ever reports to the host.
            RoomState::Joined => {
                let Some(host) = to.or_else(|| self.host_link.as_ref().map(|link| link.host))
                else {
                    return;
                };
                let generation = self.next_report_generation();
                self.send_control(
                    host,
                    ControlMessage::DisplayReport {
                        device: me,
                        generation,
                        monitors: monitors.iter().map(monitor_to_wire).collect(),
                    },
                );
            }
            _ => {}
        }
    }

    /// The roster's online non-host members.
    fn online_members(&self) -> BTreeSet<DeviceId> {
        self.room
            .as_ref()
            .map(|room| {
                room.roster()
                    .iter()
                    .filter(|m| !m.is_host && m.online)
                    .map(|m| m.device_id)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Queues a control message for every online member — including the
    /// device a relayed report came from: the echo is what puts a
    /// member's own monitors into its display map.
    fn send_all_members(&mut self, msg: ControlMessage) {
        for to in self.online_members() {
            self.send_control(to, msg.clone());
        }
    }

    /// The catch-up a member coming online needs: the current layout as
    /// a `LayoutSync`, then every stored display report. Sent on its
    /// control stream right behind the `Approved` or `RosterSync` that
    /// admitted it, so it has already turned `Joined` when these land
    /// and its display map ends up identical to the room's.
    fn send_layout_catchup(&mut self, member: DeviceId) {
        let layout = self.layout.layout().clone();
        if layout.revision > 0 {
            self.send_control(
                member,
                ControlMessage::LayoutSync {
                    revision: layout.revision,
                    layout: layout_to_wire(&layout),
                },
            );
        }
        for (device, generation, monitors) in self.layout.display_reports() {
            self.send_control(
                member,
                ControlMessage::DisplayReport {
                    device,
                    generation,
                    monitors: monitors.iter().map(monitor_to_wire).collect(),
                },
            );
        }
    }

    /// The generation for the next display report this device originates.
    fn next_report_generation(&mut self) -> u64 {
        self.report_generation = self.report_generation.saturating_add(1);
        self.report_generation
    }

    /// Writes the current layout to `layouts.json` (host only).
    fn persist_layout(&mut self) {
        let wire = layout_to_wire(self.layout.layout());
        if let Err(e) = save_layout(&self.paths, &wire) {
            tracing::warn!(error = %e, "the layout could not be saved");
            self.raise(Notice::StorageUnavailable);
        }
    }

    /// Loads a stored `layouts.json` into the machine when a room is
    /// created. Nothing is sent: members learn the layout through
    /// `LayoutSync` (decision 1.5).
    fn restore_layout(&mut self) {
        match load_layout(&self.paths, self.clock.as_ref()) {
            Ok(outcome) => {
                if outcome.quarantined_corrupt.is_some() {
                    self.raise(Notice::SettingsRecoveredFromCorruption);
                }
                if let Some(wire) = outcome.value {
                    match layout_from_wire(&wire) {
                        Ok(layout) => {
                            self.layout.restore_persisted(layout);
                            self.dirty = true;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "stored layout over the bounds; starting fresh")
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "stored layout could not be read");
                self.raise(Notice::StorageUnavailable);
            }
        }
    }

    /// Stores a joined room, most recent first.
    fn save_room(&mut self, mut saved: SavedRoom) {
        let own = self
            .identity
            .as_ref()
            .map(|i| (i.device_id(), i.cert_fingerprint()));
        // The reclaim marker a host writes for its own room names the
        // device itself, so no connection can vouch for it — it must
        // match our own identity instead (ADR 0009 §1.9). Every other
        // entry keeps the rule: only a host certificate its connection
        // proved is ever stored.
        let self_marker = own == Some((saved.host_device_id, saved.host_cert_fp));
        if !self_marker && self.link_fp(&saved.host_device_id) != Some(saved.host_cert_fp) {
            tracing::debug!(
                host = %saved.host_device_id.short_hex(),
                "room not saved: host certificate does not match its connection"
            );
            return;
        }
        if self_marker
            && saved.last_addrs.is_empty()
            && let Some(addr) = self.endpoint.as_ref().and_then(|e| e.local_addr().ok())
        {
            saved.last_addrs = vec![addr];
        }
        self.belongs_into(saved.room_id);
        let rooms = &mut self.view.saved_rooms;
        rooms.retain(|r| r.room_id != saved.room_id);
        // At most one room is ever hosted: a new entry — for the hosted
        // room itself or for a room joined elsewhere — ends the claim
        // any older marker held (ADR 0009 §1.9).
        if let Some((me, _)) = own {
            rooms.retain(|r| r.host_device_id != me);
        }
        rooms.insert(0, saved);
        rooms.truncate(MAX_SAVED_ROOMS);
        self.store_saved_rooms();
    }

    pub(super) fn store_saved_rooms(&mut self) {
        if let Err(e) = save_saved_rooms(&self.paths, &self.view.saved_rooms) {
            tracing::warn!(error = %e, "saved rooms could not be written");
            self.raise(Notice::StorageUnavailable);
        }
    }

    /// Test builds: rewrites our own certificate in a message to the
    /// tampered receiver, as a lying peer would.
    #[cfg(any(test, feature = "test-hooks"))]
    fn tamper_outgoing(&mut self, to: DeviceId, mut msg: ControlMessage) -> ControlMessage {
        let (Some(tamper), Some(identity)) = (&self.tamper, &self.identity) else {
            return msg;
        };
        if tamper.to != to {
            return msg;
        }
        let own = identity.device_id();
        let fake = tamper.fake_fp;
        let tampered = match &mut msg {
            ControlMessage::JoinRequest { device, .. } => {
                device.cert_fp = fake;
                true
            }
            ControlMessage::JoinDecision(JoinDecision::Approved { members, .. })
            | ControlMessage::RosterSync { members, .. } => {
                for member in members.iter_mut().filter(|m| m.device.id == own) {
                    member.device.cert_fp = fake;
                }
                true
            }
            _ => false,
        };
        if tampered && !tamper.persistent {
            self.tamper = None;
        }
        msg
    }

    /// The acting host's §1.8 probe beat: while hosting, every
    /// [`RANK_PROBE_INTERVAL_MS`](crate::room::RANK_PROBE_INTERVAL_MS),
    /// dial each device the roster says outranks this one — the
    /// original host first — so the probe `JoinRequest` can go out on
    /// the link's `ControlUp`. Targets change as `HostIs` hints and
    /// roster syncs arrive, so `probe_peers` is refreshed on every beat
    /// rather than only when a dial lands.
    fn probe_higher_ranked(&mut self) {
        if self.room_state() != RoomState::Hosting {
            return;
        }
        let now = self.clock.now_ms();
        if self.next_probe_ms > now {
            return;
        }
        self.next_probe_ms = now + crate::room::RANK_PROBE_INTERVAL_MS;
        self.probe_peers.clear();
        let (Some(endpoint), Some(room)) = (self.endpoint.clone(), self.room.as_ref()) else {
            return;
        };
        for target in room.probe_targets() {
            #[cfg(any(test, feature = "test-hooks"))]
            if self.peer_blocked(&target.device) {
                continue;
            }
            self.probe_peers.insert(target.device);
            tokio::spawn(net::probe_dial(
                Arc::clone(&endpoint),
                target.addrs,
                target.cert_fp,
                self.net_tx.clone(),
            ));
        }
    }

    /// Test builds: whether `Command::SimulateBlock` has cut `peer` off.
    #[cfg(any(test, feature = "test-hooks"))]
    fn peer_blocked(&self, peer: &DeviceId) -> bool {
        self.blocked.contains(peer)
    }

    /// Test builds: while blocking, drops the peer's standing link; new
    /// ones are refused in `on_net` until `Command::SimulateBlock`
    /// unblocks it again.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn simulate_block(&mut self, peer: DeviceId, blocked: bool) {
        if blocked {
            self.blocked.insert(peer);
            if let Some(conn) = self.links.get(&peer) {
                conn.close(ERR_NORMAL, b"blocked");
            }
        } else {
            self.blocked.remove(&peer);
        }
    }

    /// Test builds: closes every control connection abruptly.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn simulate_link_loss(&mut self) {
        let peers: Vec<DeviceId> = self.sessions.keys().copied().collect();
        for peer in peers {
            if let Some(conn) = self.links.get(&peer) {
                conn.close(ERR_NORMAL, b"link lost");
            }
        }
    }

    /// Test builds: swaps the peer's writer queue for a full one nobody
    /// reads, keeping the real queue open so the link stays up.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn jam_control_queue(&mut self, to: DeviceId) {
        let Some(session) = self.sessions.get_mut(&to) else {
            return;
        };
        let (jam, outbox) = mpsc::channel(1);
        let Ok(slot) = jam.clone().try_reserve_owned() else {
            return;
        };
        let writer = std::mem::replace(&mut session.writer, jam);
        self.jammed.push(super::JammedQueue {
            _writer: writer,
            _slot: slot,
            _outbox: outbox,
        });
    }
}
