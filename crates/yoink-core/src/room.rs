//! The room state machine (spec 3.7).
//!
//! ```text
//! Idle --create_room--> Hosting --leave_room--> Idle
//! Idle --begin_join--> Joining --approved--> Joined --leave / removed / closed--> Idle
//! Joining --wrong code / denied / timeout / host lost--> Idle
//! Joined --connection lost--> Reconnecting --restored--> Joined
//! Reconnecting --30 s--> Idle
//! ```
//!
//! [`RoomMachine`] is pure and deterministic: it performs no I/O, reads
//! time only through a [`Clock`], and answers every input with a list of
//! [`RoomAction`]s for the engine to carry out. The state is one enum, so
//! being in two rooms at once cannot be represented. Every message from a
//! peer is treated as hostile (invariant I8): it is checked against who is
//! allowed to send it, and anything unexpected is ignored, never a panic.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;

use yoink_platform::Clock;
use yoink_proto::{
    Capabilities, CertFingerprint, ControlMessage, DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME,
    DeviceId, JoinDecision, MAX_MEMBER_ADDRS, MAX_ROOM_DEVICES, RoomId, WireDeviceInfo,
    WireErrorCode, WireMember, sanitize_name_or_default,
};

use crate::contract::{Notice, RoomState};
use crate::persistence::{MAX_SAVED_ADDRS, SavedRoom};
use crate::succession::{Succession, rank_order};

/// A member gives up reconnecting after this long (spec 3.7): long enough
/// to ride out a Wi-Fi roam or a short sleep, short enough that a dead
/// host does not leave the user stuck in a room.
pub const RECONNECT_GIVE_UP_MS: u64 = 30_000;

/// The host removes a member it cannot reach for this long (spec 3.7).
/// Equal to [`RECONNECT_GIVE_UP_MS`], so both sides agree on when the
/// member has left.
pub const MEMBER_UNREACHABLE_EVICT_MS: u64 = 30_000;

/// A join request expires after this long without an answer (spec 3.7):
/// time for the host's user to notice the prompt and walk over.
pub const JOIN_APPROVAL_TIMEOUT_MS: u64 = 60_000;

/// The room id a joiner sends when it joins by address and does not know
/// the room's id yet. Never used as a real room id.
pub const ANY_ROOM: RoomId = RoomId([0; 16]);

/// One device in the roster, as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberInfo {
    /// The device.
    pub device_id: DeviceId,
    /// The certificate the device connects with.
    pub cert_fp: CertFingerprint,
    /// Sanitised display name.
    pub name: String,
    /// The device's short id, set when another roster member has the same
    /// name (ignoring case), so the user can tell them apart.
    pub display_disambiguator: Option<String>,
    /// Whether this device hosts the room.
    pub is_host: bool,
    /// Whether the host currently has a connection to this device.
    pub online: bool,
    /// Where the device can be reached, at most [`MAX_MEMBER_ADDRS`].
    pub addrs: Vec<SocketAddr>,
    /// The monitors this device last reported. The room machine never
    /// fills this in; the engine patches each roster entry from the
    /// layout machine's display map when publishing the snapshot.
    pub monitors: Vec<yoink_layout::Monitor>,
}

/// A join request waiting for the host's user to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingJoin {
    /// The device asking.
    pub device_id: DeviceId,
    /// The certificate it connected with.
    pub cert_fp: CertFingerprint,
    /// Its sanitised display name.
    pub name: String,
    /// When the request arrived, in [`Clock::now_ms`] time.
    pub requested_at_ms: u64,
}

/// What the host advertises on the local network. The engine maps it to
/// the mDNS advert, adding the host name and fingerprint prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomAdvert {
    /// The room.
    pub room_id: RoomId,
    /// The room's display name.
    pub room_name: String,
    /// Devices in the room, host included.
    pub member_count: u8,
    /// The port the host listens on.
    pub port: u16,
}

/// Something the engine must do on behalf of the machine.
#[derive(Debug, Clone, PartialEq)]
pub enum RoomAction {
    /// Send a control message to a connected peer.
    SendControl {
        /// The receiver.
        to: DeviceId,
        /// The message.
        msg: ControlMessage,
    },
    /// Close the control connection to a peer, after flushing what was
    /// sent before.
    DisconnectPeer {
        /// The peer.
        peer: DeviceId,
    },
    /// The certificates of every other roster member; the transport pins
    /// sessions to exactly this set.
    AllowSessionFingerprints(BTreeSet<CertFingerprint>),
    /// Start advertising the room, or update an advert already running.
    StartAdvertising(RoomAdvert),
    /// Stop advertising the room.
    StopAdvertising,
    /// Tell the user something.
    EmitNotice(Notice),
    /// Ask the host's user to approve a join request.
    EmitJoinRequested {
        /// The device asking.
        device_id: DeviceId,
        /// Its sanitised display name.
        name: String,
        /// The start of its certificate fingerprint, for the user to
        /// compare.
        fp_prefix: String,
    },
    /// Persist the room so it can be rejoined later.
    SaveRoom(SavedRoom),
}

/// The room lifecycle of this device, for both the host and member roles.
pub struct RoomMachine {
    /// This device, with a sanitised name.
    me: WireDeviceInfo,
    /// The only time source.
    clock: Arc<dyn Clock>,
    /// Where this device is in the lifecycle.
    state: RoomState,
    /// The current room; meaningful only while `has_room`.
    room_id: RoomId,
    /// The current room's display name; meaningful only while `has_room`.
    room_name: String,
    /// Whether `room_id` and `room_name` describe a room this device is in.
    has_room: bool,
    /// Host: the port advertised.
    port: u16,
    /// The roster, host first.
    roster: Vec<MemberInfo>,
    /// Host: join requests waiting for an answer, oldest first.
    pending: Vec<PendingJoin>,
    /// Roster revision; raised by the host on every change.
    revision: u64,
    /// Host: devices admitted without a prompt.
    remembered: BTreeSet<DeviceId>,
    /// Host: where each connected peer was seen, by device.
    peer_addrs: BTreeMap<DeviceId, Vec<SocketAddr>>,
    /// Host: when each offline member lost its connection.
    offline_since: BTreeMap<DeviceId, u64>,
    /// Member: the host this device joins or joined.
    host: Option<DeviceId>,
    /// Member: the addresses the host was last reached at.
    host_addrs: Vec<SocketAddr>,
    /// Member: the room id sent in `JoinRequest`; [`ANY_ROOM`] if unknown.
    expected_room: RoomId,
    /// Member: when the join started or the connection was lost.
    since_ms: u64,
    /// The capabilities negotiated with each connected peer, kept while
    /// the peer is in the roster so an offline member keeps its rank.
    peer_caps: BTreeMap<DeviceId, Capabilities>,
    /// Host: the record last sent. Member: the host's record for the
    /// current roster revision, if one arrived and checked out.
    succession: Option<Succession>,
}

/// At most `max` addresses, without duplicates, in order.
pub(crate) fn cap_addrs<'a>(
    addrs: impl IntoIterator<Item = &'a SocketAddr>,
    max: usize,
) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for addr in addrs {
        if out.len() >= max {
            break;
        }
        if !out.contains(addr) {
            out.push(*addr);
        }
    }
    out
}

/// Sets each member's disambiguator: its short id when another member has
/// the same name, ignoring case.
fn disambiguate(roster: &mut [MemberInfo]) {
    let names: Vec<String> = roster.iter().map(|m| m.name.to_lowercase()).collect();
    for (i, member) in roster.iter_mut().enumerate() {
        let clash = names
            .iter()
            .enumerate()
            .any(|(j, name)| j != i && *name == names[i]);
        member.display_disambiguator = clash.then(|| member.device_id.short_hex());
    }
}

/// Refuses a join request and closes the connection.
fn deny(to: DeviceId, code: WireErrorCode) -> Vec<RoomAction> {
    vec![
        RoomAction::SendControl {
            to,
            msg: ControlMessage::JoinDecision(JoinDecision::Denied { code }),
        },
        RoomAction::DisconnectPeer { peer: to },
    ]
}

impl RoomMachine {
    /// A machine for this device, starting `Idle`.
    pub fn new(self_device: WireDeviceInfo, clock: Arc<dyn Clock>) -> Self {
        let me = WireDeviceInfo {
            name: sanitize_name_or_default(&self_device.name, DEFAULT_DEVICE_NAME),
            ..self_device
        };
        Self {
            me,
            clock,
            state: RoomState::Idle,
            room_id: ANY_ROOM,
            room_name: String::new(),
            has_room: false,
            port: 0,
            roster: Vec::new(),
            pending: Vec::new(),
            revision: 0,
            remembered: BTreeSet::new(),
            peer_addrs: BTreeMap::new(),
            offline_since: BTreeMap::new(),
            host: None,
            host_addrs: Vec::new(),
            expected_room: ANY_ROOM,
            since_ms: 0,
            peer_caps: BTreeMap::new(),
            succession: None,
        }
    }

    /// Where this device is in the lifecycle.
    pub fn state(&self) -> RoomState {
        self.state
    }

    /// The roster, host first; empty outside a room.
    pub fn roster(&self) -> &[MemberInfo] {
        &self.roster
    }

    /// Host: join requests waiting for an answer, oldest first.
    pub fn pending_joins(&self) -> &[PendingJoin] {
        &self.pending
    }

    /// The current room, once hosting or approved.
    pub fn room_id(&self) -> Option<RoomId> {
        self.has_room.then_some(self.room_id)
    }

    /// The current room's display name, once hosting or approved.
    pub fn room_name(&self) -> Option<&str> {
        self.has_room.then_some(self.room_name.as_str())
    }

    /// Who takes over if the host goes away. Host: the record it last
    /// sent. Member: the host's record for the current roster revision;
    /// `None` until one arrives, and always `None` under a host that does
    /// not speak migration.
    pub fn succession(&self) -> Option<&Succession> {
        self.succession.as_ref()
    }

    /// Host: the devices that may join without a prompt (the trust store's
    /// "remember for rooms" list). Kept across rooms.
    pub fn set_remembered(&mut self, devices: BTreeSet<DeviceId>) {
        self.remembered = devices;
    }

    /// Creates a room hosted by this device. Refused unless `Idle`.
    pub fn create_room(&mut self, name: &str, port: u16) -> Result<Vec<RoomAction>, Notice> {
        if self.state != RoomState::Idle {
            return Err(Notice::AlreadyInRoom);
        }
        let mut id: [u8; 16] = rand::random();
        if RoomId(id) == ANY_ROOM {
            // Odds of 2^-128, but the sentinel must never be a real room.
            id[0] = 1;
        }
        self.state = RoomState::Hosting;
        self.room_id = RoomId(id);
        self.room_name = sanitize_name_or_default(name, DEFAULT_ROOM_NAME);
        self.has_room = true;
        self.port = port;
        self.revision = 1;
        self.roster = vec![MemberInfo {
            device_id: self.me.id,
            cert_fp: self.me.cert_fp,
            name: self.me.name.clone(),
            display_disambiguator: None,
            is_host: true,
            online: true,
            addrs: Vec::new(),
            monitors: Vec::new(),
        }];
        Ok(vec![self.advert()])
    }

    /// Starts joining the room hosted by `host`; `room_id` is `None` when
    /// joining by address. The engine then dials and pairs, and calls
    /// [`RoomMachine::on_control_connected`]. Refused unless `Idle`.
    pub fn begin_join(
        &mut self,
        room_id: Option<RoomId>,
        host: DeviceId,
    ) -> Result<Vec<RoomAction>, Notice> {
        if self.state != RoomState::Idle {
            return Err(Notice::AlreadyInRoom);
        }
        if host == self.me.id {
            return Err(Notice::ProtocolError);
        }
        self.state = RoomState::Joining;
        self.host = Some(host);
        self.expected_room = room_id.unwrap_or(ANY_ROOM);
        self.since_ms = self.clock.now_ms();
        Ok(Vec::new())
    }

    /// Pairing with the host failed while joining.
    pub fn on_pair_failed(&mut self, code: WireErrorCode) -> Vec<RoomAction> {
        if self.state != RoomState::Joining {
            return Vec::new();
        }
        self.fail(Notice::from_wire_error(code), false)
    }

    /// A control connection to `peer` is up; `addrs` is where it was seen
    /// and `caps` the capabilities both sides advertised.
    pub fn on_control_connected(
        &mut self,
        peer: DeviceId,
        addrs: Vec<SocketAddr>,
        caps: Capabilities,
    ) -> Vec<RoomAction> {
        if peer != self.me.id {
            self.peer_caps.insert(peer, caps);
        }
        match self.state {
            RoomState::Hosting if peer != self.me.id => {
                // Applied to the roster when the peer's JoinRequest is accepted.
                self.peer_addrs
                    .insert(peer, cap_addrs(&addrs, MAX_MEMBER_ADDRS));
                Vec::new()
            }
            RoomState::Joining | RoomState::Reconnecting if self.host == Some(peer) => {
                self.host_addrs = cap_addrs(&addrs, MAX_MEMBER_ADDRS);
                vec![RoomAction::SendControl {
                    to: peer,
                    msg: ControlMessage::JoinRequest {
                        room_id: self.expected_room,
                        device: self.me.clone(),
                    },
                }]
            }
            _ => Vec::new(),
        }
    }

    /// A control message arrived from `from` (already authenticated by the
    /// transport, but otherwise untrusted).
    pub fn on_control_message(&mut self, from: DeviceId, msg: ControlMessage) -> Vec<RoomAction> {
        match self.state {
            RoomState::Hosting => self.host_message(from, msg),
            // Not hosting: covers a host that restarted after a crash.
            _ if matches!(msg, ControlMessage::JoinRequest { .. }) => {
                if self.host == Some(from) {
                    Vec::new()
                } else {
                    deny(from, WireErrorCode::RoomClosedByHost)
                }
            }
            RoomState::Idle => Vec::new(),
            _ => self.member_message(from, msg),
        }
    }

    /// Host: the user answered a join request.
    pub fn answer_join(
        &mut self,
        device: DeviceId,
        allow: bool,
        remember: bool,
    ) -> Result<Vec<RoomAction>, Notice> {
        if self.state != RoomState::Hosting {
            return Err(Notice::ProtocolError);
        }
        let Some(index) = self.pending.iter().position(|p| p.device_id == device) else {
            return Err(Notice::ProtocolError);
        };
        let request = self.pending.remove(index);
        if !allow {
            return Ok(deny(device, WireErrorCode::JoinDenied));
        }
        if self.roster.len() >= MAX_ROOM_DEVICES {
            return Ok(deny(device, WireErrorCode::RoomFull));
        }
        Ok(self.admit(request.device_id, request.cert_fp, request.name, remember))
    }

    /// Host: removes a member from the room.
    pub fn remove_member(&mut self, device: DeviceId) -> Result<Vec<RoomAction>, Notice> {
        if self.state != RoomState::Hosting || device == self.me.id {
            return Err(Notice::ProtocolError);
        }
        let Some(index) = self.member_index(device) else {
            return Err(Notice::ProtocolError);
        };
        let mut actions = vec![
            RoomAction::SendControl {
                to: device,
                msg: ControlMessage::MemberRemoved {
                    device,
                    reason: WireErrorCode::RemovedByHost,
                },
            },
            RoomAction::DisconnectPeer { peer: device },
        ];
        actions.extend(self.drop_member(index));
        Ok(actions)
    }

    /// Leaves the room. A host closes it for everyone. No-op when `Idle`.
    pub fn leave_room(&mut self) -> Vec<RoomAction> {
        let mut actions = Vec::new();
        match self.state {
            RoomState::Idle => return actions,
            RoomState::Hosting => {
                for member in self.roster.iter().filter(|m| !m.is_host && m.online) {
                    actions.push(RoomAction::SendControl {
                        to: member.device_id,
                        msg: ControlMessage::RoomClosed,
                    });
                    actions.push(RoomAction::DisconnectPeer {
                        peer: member.device_id,
                    });
                }
                for request in &self.pending {
                    actions.extend(deny(request.device_id, WireErrorCode::RoomClosedByHost));
                }
                actions.push(RoomAction::StopAdvertising);
            }
            RoomState::Joined | RoomState::Joining | RoomState::Reconnecting => {
                if let Some(host) = self.host {
                    if self.state == RoomState::Joined {
                        actions.push(RoomAction::SendControl {
                            to: host,
                            msg: ControlMessage::LeaveRoom,
                        });
                    }
                    actions.push(RoomAction::DisconnectPeer { peer: host });
                }
            }
        }
        self.reset();
        actions
    }

    /// The control connection to `peer` closed.
    pub fn on_peer_disconnected(&mut self, peer: DeviceId) -> Vec<RoomAction> {
        let actions = self.peer_lost(peer);
        if self.member_index(peer).is_none() {
            self.peer_caps.remove(&peer);
        }
        actions
    }

    /// The state change for a closed connection to `peer`.
    fn peer_lost(&mut self, peer: DeviceId) -> Vec<RoomAction> {
        match self.state {
            RoomState::Hosting => self.host_peer_lost(peer),
            _ if self.host != Some(peer) => Vec::new(),
            RoomState::Joined => {
                self.state = RoomState::Reconnecting;
                self.since_ms = self.clock.now_ms();
                vec![RoomAction::EmitNotice(Notice::ConnectionLostReconnecting)]
            }
            // The host went away before answering: report it as a lost
            // connection rather than a refusal.
            RoomState::Joining => self.fail(Notice::DisconnectedTimeout, false),
            _ => Vec::new(),
        }
    }

    /// Runs the timers; the engine calls this periodically.
    pub fn on_tick(&mut self) -> Vec<RoomAction> {
        let elapsed = self.clock.now_ms().saturating_sub(self.since_ms);
        match self.state {
            RoomState::Hosting => self.host_tick(),
            RoomState::Joining if elapsed >= JOIN_APPROVAL_TIMEOUT_MS => {
                self.fail(Notice::JoinTimedOut, true)
            }
            RoomState::Reconnecting if elapsed >= RECONNECT_GIVE_UP_MS => {
                self.fail(Notice::DisconnectedTimeout, false)
            }
            _ => Vec::new(),
        }
    }

    // ----- shared helpers -----

    /// Back to `Idle`, forgetting the room. The remembered set is kept.
    fn reset(&mut self) {
        let remembered = std::mem::take(&mut self.remembered);
        *self = Self::new(self.me.clone(), Arc::clone(&self.clock));
        self.remembered = remembered;
    }

    /// Member: back to `Idle` with a notice, optionally closing the host
    /// connection.
    fn fail(&mut self, notice: Notice, disconnect: bool) -> Vec<RoomAction> {
        let host = self.host;
        self.reset();
        let mut actions = vec![RoomAction::EmitNotice(notice)];
        if let (true, Some(peer)) = (disconnect, host) {
            actions.push(RoomAction::DisconnectPeer { peer });
        }
        actions
    }

    /// The position of `device` in the roster.
    fn member_index(&self, device: DeviceId) -> Option<usize> {
        self.roster.iter().position(|m| m.device_id == device)
    }

    /// Certificates of every roster member but this device.
    fn allow_fingerprints(&self) -> RoomAction {
        RoomAction::AllowSessionFingerprints(
            self.roster
                .iter()
                .filter(|m| m.device_id != self.me.id)
                .map(|m| m.cert_fp)
                .collect(),
        )
    }

    // ----- host side -----

    /// The current advert.
    fn advert(&self) -> RoomAction {
        RoomAction::StartAdvertising(RoomAdvert {
            room_id: self.room_id,
            room_name: self.room_name.clone(),
            member_count: u8::try_from(self.roster.len()).unwrap_or(u8::MAX),
            port: self.port,
        })
    }

    /// The roster as sent on the wire, within the protocol limits.
    fn wire_members(&self) -> Vec<WireMember> {
        self.roster
            .iter()
            .take(MAX_ROOM_DEVICES)
            .map(|m| WireMember {
                device: WireDeviceInfo {
                    id: m.device_id,
                    cert_fp: m.cert_fp,
                    name: m.name.clone(),
                },
                addrs: cap_addrs(&m.addrs, MAX_MEMBER_ADDRS),
                is_host: m.is_host,
                online: m.online,
            })
            .collect()
    }

    /// A `RosterSync` to every online member except `except`, each
    /// followed by the succession record for members that speak
    /// migration.
    fn roster_sync(&mut self, except: Option<DeviceId>) -> Vec<RoomAction> {
        self.refresh_succession();
        let members = self.wire_members();
        let targets: Vec<DeviceId> = self
            .roster
            .iter()
            .filter(|m| !m.is_host && m.online && Some(m.device_id) != except)
            .map(|m| m.device_id)
            .collect();
        let mut actions = Vec::new();
        for to in targets {
            actions.push(RoomAction::SendControl {
                to,
                msg: ControlMessage::RosterSync {
                    revision: self.revision,
                    room_id: self.room_id,
                    room_name: self.room_name.clone(),
                    members: members.clone(),
                },
            });
            actions.extend(self.succession_to(to));
        }
        actions
    }

    /// The approval sent to `to`, with the full roster, followed by the
    /// succession record if `to` speaks migration.
    fn approval(&mut self, to: DeviceId) -> Vec<RoomAction> {
        self.refresh_succession();
        let mut actions = vec![RoomAction::SendControl {
            to,
            msg: ControlMessage::JoinDecision(JoinDecision::Approved {
                room_id: self.room_id,
                room_name: self.room_name.clone(),
                revision: self.revision,
                members: self.wire_members(),
                remembered: self.remembered.contains(&to),
            }),
        }];
        actions.extend(self.succession_to(to));
        actions
    }

    /// Host: rebuilds the succession record for the current roster
    /// revision. The original host and the remembered devices carry over
    /// from the previous record; the first record names this device.
    fn refresh_succession(&mut self) {
        let (original_host, original_host_addrs, remembered) = match &self.succession {
            Some(record) => (
                record.original_host.clone(),
                record.original_host_addrs.clone(),
                record.remembered.clone(),
            ),
            None => (self.me.clone(), Vec::new(), Vec::new()),
        };
        let candidates = rank_order(&self.roster, original_host.id, &self.peer_caps);
        self.succession = Some(Succession {
            revision: self.revision,
            original_host,
            original_host_addrs,
            candidates,
            remembered,
        });
    }

    /// Host: the succession record for `to`, only if the negotiated
    /// capabilities include migration. A peer that does not must never
    /// receive it.
    fn succession_to(&self, to: DeviceId) -> Option<RoomAction> {
        let migrates = self
            .peer_caps
            .get(&to)
            .is_some_and(|caps| caps.contains(Capabilities::MIGRATION));
        let record = self.succession.as_ref().filter(|_| migrates)?;
        Some(RoomAction::SendControl {
            to,
            msg: ControlMessage::RoomSuccession(record.to_wire()),
        })
    }

    /// Handles a message while hosting. Only `JoinRequest` and `LeaveRoom`
    /// may be sent to a host.
    fn host_message(&mut self, from: DeviceId, msg: ControlMessage) -> Vec<RoomAction> {
        match msg {
            ControlMessage::JoinRequest { room_id, device } => {
                self.host_join_request(from, room_id, device)
            }
            ControlMessage::LeaveRoom => {
                if from == self.me.id {
                    return Vec::new();
                }
                if let Some(index) = self.member_index(from) {
                    let mut actions = self.drop_member(index);
                    actions.push(RoomAction::DisconnectPeer { peer: from });
                    actions
                } else if let Some(index) = self.pending.iter().position(|p| p.device_id == from) {
                    self.pending.remove(index);
                    vec![RoomAction::DisconnectPeer { peer: from }]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    /// Handles a `JoinRequest` while hosting.
    fn host_join_request(
        &mut self,
        from: DeviceId,
        room_id: RoomId,
        device: WireDeviceInfo,
    ) -> Vec<RoomAction> {
        // A sender may only ask for itself.
        if device.id != from || from == self.me.id {
            return Vec::new();
        }
        if room_id != self.room_id && room_id != ANY_ROOM {
            return deny(from, WireErrorCode::JoinDenied);
        }
        if let Some(index) = self.member_index(from) {
            if self.roster[index].cert_fp != device.cert_fp {
                return deny(from, WireErrorCode::DuplicateDevice);
            }
            return self.host_rejoin(index);
        }
        if self.pending.iter().any(|p| p.device_id == from) {
            return Vec::new();
        }
        if self.roster.len() >= MAX_ROOM_DEVICES || self.pending.len() >= MAX_ROOM_DEVICES {
            return deny(from, WireErrorCode::RoomFull);
        }
        let name = sanitize_name_or_default(&device.name, DEFAULT_DEVICE_NAME);
        if self.remembered.contains(&from) {
            return self.admit(from, device.cert_fp, name, false);
        }
        self.pending.push(PendingJoin {
            device_id: from,
            cert_fp: device.cert_fp,
            name: name.clone(),
            requested_at_ms: self.clock.now_ms(),
        });
        vec![RoomAction::EmitJoinRequested {
            device_id: from,
            name,
            fp_prefix: device.cert_fp.prefix_hex(),
        }]
    }

    /// A member with the right certificate asks again: a reconnect, or a
    /// new session replacing a stale one.
    fn host_rejoin(&mut self, index: usize) -> Vec<RoomAction> {
        let before = self.wire_members();
        let Some(member) = self.roster.get_mut(index) else {
            return Vec::new();
        };
        let device = member.device_id;
        member.online = true;
        if let Some(addrs) = self.peer_addrs.get(&device) {
            member.addrs = addrs.clone();
        }
        self.offline_since.remove(&device);
        let changed = self.wire_members() != before;
        if changed {
            self.revision += 1;
        }
        let mut actions = self.approval(device);
        if changed {
            actions.extend(self.roster_sync(Some(device)));
        }
        actions.push(self.allow_fingerprints());
        actions
    }

    /// Adds a member and tells everyone.
    fn admit(
        &mut self,
        device: DeviceId,
        cert_fp: CertFingerprint,
        name: String,
        remember: bool,
    ) -> Vec<RoomAction> {
        if remember {
            self.remembered.insert(device);
        }
        self.roster.push(MemberInfo {
            device_id: device,
            cert_fp,
            name,
            display_disambiguator: None,
            is_host: false,
            online: true,
            addrs: self.peer_addrs.get(&device).cloned().unwrap_or_default(),
            monitors: Vec::new(),
        });
        disambiguate(&mut self.roster);
        self.offline_since.remove(&device);
        self.revision += 1;
        let mut actions = self.approval(device);
        actions.extend(self.roster_sync(Some(device)));
        actions.push(self.allow_fingerprints());
        actions.push(self.advert());
        actions
    }

    /// Removes the member at `index` and tells the others.
    fn drop_member(&mut self, index: usize) -> Vec<RoomAction> {
        let member = self.roster.remove(index);
        self.offline_since.remove(&member.device_id);
        self.peer_addrs.remove(&member.device_id);
        self.peer_caps.remove(&member.device_id);
        self.roster_changed()
    }

    /// After members left: new revision, sync, pins and advert.
    fn roster_changed(&mut self) -> Vec<RoomAction> {
        disambiguate(&mut self.roster);
        self.revision += 1;
        let mut actions = self.roster_sync(None);
        actions.push(self.allow_fingerprints());
        actions.push(self.advert());
        actions
    }

    /// A peer's connection closed while hosting.
    fn host_peer_lost(&mut self, peer: DeviceId) -> Vec<RoomAction> {
        if let Some(index) = self.member_index(peer).filter(|_| peer != self.me.id) {
            let now = self.clock.now_ms();
            let Some(member) = self.roster.get_mut(index) else {
                return Vec::new();
            };
            if !member.online {
                return Vec::new();
            }
            member.online = false;
            self.offline_since.insert(peer, now);
            self.revision += 1;
            return self.roster_sync(None);
        }
        self.pending.retain(|p| p.device_id != peer);
        self.peer_addrs.remove(&peer);
        Vec::new()
    }

    /// Host timers: expire join requests, evict unreachable members.
    fn host_tick(&mut self) -> Vec<RoomAction> {
        let now = self.clock.now_ms();
        let mut actions = Vec::new();
        let (expired, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p| now.saturating_sub(p.requested_at_ms) >= JOIN_APPROVAL_TIMEOUT_MS);
        self.pending = waiting;
        for request in expired {
            actions.extend(deny(request.device_id, WireErrorCode::JoinTimedOut));
        }
        let evicted: Vec<DeviceId> = self
            .offline_since
            .iter()
            .filter(|(_, since)| now.saturating_sub(**since) >= MEMBER_UNREACHABLE_EVICT_MS)
            .map(|(device, _)| *device)
            .collect();
        if !evicted.is_empty() {
            for device in &evicted {
                self.offline_since.remove(device);
                self.peer_addrs.remove(device);
                self.peer_caps.remove(device);
            }
            self.roster.retain(|m| !evicted.contains(&m.device_id));
            actions.extend(self.roster_changed());
        }
        actions
    }

    // ----- member side -----

    /// Handles a message while joining or in a room. Only the host may
    /// send these; anything from another peer is ignored.
    fn member_message(&mut self, from: DeviceId, msg: ControlMessage) -> Vec<RoomAction> {
        if self.host != Some(from) {
            return Vec::new();
        }
        let waiting = matches!(self.state, RoomState::Joining | RoomState::Reconnecting);
        match msg {
            ControlMessage::JoinDecision(JoinDecision::Approved {
                room_id,
                room_name,
                revision,
                members,
                remembered,
            }) if waiting => {
                self.member_approved(room_id, &room_name, revision, &members, remembered)
            }
            ControlMessage::JoinDecision(JoinDecision::Denied { code })
            | ControlMessage::Error { code }
                if waiting =>
            {
                self.fail(Notice::from_wire_error(code), true)
            }
            ControlMessage::RosterSync {
                revision,
                room_id,
                room_name,
                members,
            } if self.state == RoomState::Joined => {
                if revision <= self.revision || room_id != self.room_id {
                    return Vec::new();
                }
                let Some(roster) = self.roster_from_wire(&members) else {
                    return Vec::new();
                };
                self.roster = roster;
                self.revision = revision;
                self.room_name = sanitize_name_or_default(&room_name, DEFAULT_ROOM_NAME);
                // The record belonged to the previous revision; the host
                // sends the new one right after.
                self.succession = None;
                vec![self.allow_fingerprints()]
            }
            ControlMessage::RoomSuccession(wire) if self.state == RoomState::Joined => {
                if wire.revision == self.revision
                    && let Some(record) = Succession::from_wire(&wire, &self.roster, from)
                {
                    self.succession = Some(record);
                }
                Vec::new()
            }
            ControlMessage::MemberRemoved { device, .. }
                if device == self.me.id && self.state != RoomState::Joining =>
            {
                self.fail(Notice::RemovedByHost, true)
            }
            ControlMessage::RoomClosed => self.fail(Notice::RoomClosedByHost, true),
            _ => Vec::new(),
        }
    }

    /// The host approved: enter the room.
    fn member_approved(
        &mut self,
        room_id: RoomId,
        room_name: &str,
        revision: u64,
        members: &[WireMember],
        remembered: bool,
    ) -> Vec<RoomAction> {
        if room_id == ANY_ROOM || (self.expected_room != ANY_ROOM && room_id != self.expected_room)
        {
            return Vec::new();
        }
        let Some(roster) = self.roster_from_wire(members) else {
            return Vec::new();
        };
        let Some(host) = roster.iter().find(|m| m.is_host).cloned() else {
            return Vec::new();
        };
        self.state = RoomState::Joined;
        self.room_id = room_id;
        self.room_name = sanitize_name_or_default(room_name, DEFAULT_ROOM_NAME);
        self.has_room = true;
        self.revision = revision;
        self.roster = roster;
        self.expected_room = room_id;
        self.succession = None;
        let saved = SavedRoom {
            room_id,
            room_name: self.room_name.clone(),
            host_device_id: host.device_id,
            host_cert_fp: host.cert_fp,
            host_name: host.name,
            last_addrs: cap_addrs(&host.addrs, MAX_SAVED_ADDRS),
            auto_rejoin: remembered,
        };
        vec![self.allow_fingerprints(), RoomAction::SaveRoom(saved)]
    }

    /// Builds the roster from the host's list, or `None` if the list is
    /// not a valid roster: too long, duplicate devices, a wrong host flag,
    /// or missing the host or this device.
    fn roster_from_wire(&self, members: &[WireMember]) -> Option<Vec<MemberInfo>> {
        let host = self.host?;
        if members.len() > MAX_ROOM_DEVICES {
            return None;
        }
        let mut seen = BTreeSet::new();
        let mut roster = Vec::with_capacity(members.len());
        for wire in members {
            let id = wire.device.id;
            if !seen.insert(id) || wire.is_host != (id == host) {
                return None;
            }
            let addrs = if wire.is_host {
                // The host does not know its own reachable addresses; use
                // the ones this device reached it at first.
                cap_addrs(self.host_addrs.iter().chain(&wire.addrs), MAX_MEMBER_ADDRS)
            } else {
                cap_addrs(&wire.addrs, MAX_MEMBER_ADDRS)
            };
            roster.push(MemberInfo {
                device_id: id,
                cert_fp: wire.device.cert_fp,
                name: sanitize_name_or_default(&wire.device.name, DEFAULT_DEVICE_NAME),
                display_disambiguator: None,
                is_host: wire.is_host,
                online: wire.online,
                addrs,
                monitors: Vec::new(),
            });
        }
        if !seen.contains(&host) || !seen.contains(&self.me.id) {
            return None;
        }
        disambiguate(&mut roster);
        Some(roster)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;
    use yoink_proto::{DEFAULT_ROOM_NAME, WireSuccession};
    use yoink_testkit::{FakeClock, SimNetwork};

    const PORT: u16 = 47100;
    const START_UNIX: u64 = 1_700_000_000;

    fn id(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }
    fn fp(n: u8) -> CertFingerprint {
        CertFingerprint([n; 32])
    }
    fn addr(n: u8, last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, n, last)), PORT)
    }
    fn dev(n: u8, name: &str) -> WireDeviceInfo {
        WireDeviceInfo {
            id: id(n),
            cert_fp: fp(n),
            name: name.into(),
        }
    }
    fn fps(ns: &[u8]) -> BTreeSet<CertFingerprint> {
        ns.iter().map(|&n| fp(n)).collect()
    }
    fn key(a: DeviceId, b: DeviceId) -> (DeviceId, DeviceId) {
        if a <= b { (a, b) } else { (b, a) }
    }

    /// What one device's engine would have observed.
    #[derive(Default)]
    struct Obs {
        notices: Vec<Notice>,
        prompts: Vec<(DeviceId, String, String)>,
        saved: Vec<SavedRoom>,
        allowed: Option<BTreeSet<CertFingerprint>>,
        advert: Option<RoomAdvert>,
        log: Vec<RoomAction>,
    }

    struct Node {
        m: RoomMachine,
        obs: Obs,
    }

    /// Several machines sharing one clock and one simulated network.
    struct Harness {
        clock: Arc<FakeClock>,
        net: SimNetwork,
        nodes: BTreeMap<DeviceId, Node>,
        conns: BTreeSet<(DeviceId, DeviceId)>,
        closing: VecDeque<(DeviceId, DeviceId)>,
        /// What each device advertises in its `Hello`.
        caps: BTreeMap<DeviceId, Capabilities>,
    }

    /// What a 1.2 device advertises.
    const MIGRATING: Capabilities = Capabilities(0b11);

    impl Harness {
        fn new() -> Self {
            Self {
                clock: Arc::new(FakeClock::new(START_UNIX)),
                net: SimNetwork::new(),
                nodes: BTreeMap::new(),
                conns: BTreeSet::new(),
                closing: VecDeque::new(),
                caps: BTreeMap::new(),
            }
        }

        /// A device that advertises layout sync only, as a 1.1 device
        /// does; the tests written before host migration use these.
        fn add(&mut self, n: u8, name: &str) -> DeviceId {
            self.add_device(dev(n, name))
        }

        /// A device advertising `caps`.
        fn add_with_caps(&mut self, n: u8, name: &str, caps: Capabilities) -> DeviceId {
            let id = self.add_device(dev(n, name));
            self.caps.insert(id, caps);
            id
        }

        fn add_device(&mut self, d: WireDeviceInfo) -> DeviceId {
            let id = d.id;
            self.net.register_node(id, vec![addr(id.0[0], 1)]);
            self.net.heal_partition(id);
            let clock: Arc<dyn Clock> = self.clock.clone();
            let m = RoomMachine::new(d, clock);
            self.caps.insert(id, Capabilities::LAYOUT);
            self.nodes.insert(
                id,
                Node {
                    m,
                    obs: Obs::default(),
                },
            );
            id
        }

        fn m(&self, id: DeviceId) -> &RoomMachine {
            &self.nodes[&id].m
        }
        fn mm(&mut self, id: DeviceId) -> &mut RoomMachine {
            &mut self.nodes.get_mut(&id).unwrap().m
        }
        fn obs(&self, id: DeviceId) -> &Obs {
            &self.nodes[&id].obs
        }
        fn state(&self, id: DeviceId) -> RoomState {
            self.m(id).state()
        }

        fn call(&mut self, id: DeviceId, f: impl FnOnce(&mut RoomMachine) -> Vec<RoomAction>) {
            let Some(node) = self.nodes.get_mut(&id) else {
                return;
            };
            let actions = f(&mut node.m);
            self.apply(id, actions);
            self.pump();
        }

        fn try_call(
            &mut self,
            id: DeviceId,
            f: impl FnOnce(&mut RoomMachine) -> Result<Vec<RoomAction>, Notice>,
        ) -> Result<(), Notice> {
            let actions = f(self.mm(id))?;
            self.apply(id, actions);
            self.pump();
            Ok(())
        }

        fn apply(&mut self, id: DeviceId, actions: Vec<RoomAction>) {
            for action in actions {
                let Some(node) = self.nodes.get_mut(&id) else {
                    return;
                };
                node.obs.log.push(action.clone());
                let obs = &mut node.obs;
                match action {
                    RoomAction::SendControl { to, msg } => {
                        assert!(msg.check_limits().is_ok(), "over limits: {msg:?}");
                        if self.conns.contains(&key(id, to)) {
                            self.net.enqueue(id, to, msg);
                        }
                    }
                    RoomAction::DisconnectPeer { peer } => self.closing.push_back((id, peer)),
                    RoomAction::EmitNotice(n) => obs.notices.push(n),
                    RoomAction::EmitJoinRequested {
                        device_id,
                        name,
                        fp_prefix,
                    } => obs.prompts.push((device_id, name, fp_prefix)),
                    RoomAction::SaveRoom(s) => obs.saved.push(s),
                    RoomAction::AllowSessionFingerprints(f) => obs.allowed = Some(f),
                    RoomAction::StartAdvertising(a) => obs.advert = Some(a),
                    RoomAction::StopAdvertising => obs.advert = None,
                }
            }
        }

        /// Delivers queued packets, then closes requested connections
        /// (a transport flushes before it closes).
        fn pump(&mut self) {
            loop {
                if let Some(p) = self.net.drain_next() {
                    if !self.conns.contains(&key(p.from, p.to)) {
                        continue;
                    }
                    let Some(node) = self.nodes.get_mut(&p.to) else {
                        continue;
                    };
                    let actions = node.m.on_control_message(p.from, p.msg);
                    self.apply(p.to, actions);
                } else if let Some((a, b)) = self.closing.pop_front() {
                    if self.conns.remove(&key(a, b)) {
                        self.notify_lost(b, a);
                    }
                } else {
                    break;
                }
            }
        }

        fn notify_lost(&mut self, who: DeviceId, peer: DeviceId) {
            if let Some(node) = self.nodes.get_mut(&who) {
                let actions = node.m.on_peer_disconnected(peer);
                self.apply(who, actions);
            }
        }

        /// Both sides learn about a connection loss.
        fn lose(&mut self, a: DeviceId, b: DeviceId) {
            if self.conns.remove(&key(a, b)) {
                self.notify_lost(a, b);
                self.notify_lost(b, a);
            }
        }

        fn connect(&mut self, member: DeviceId, host: DeviceId) -> bool {
            if !self.net.is_linked(member, host)
                || !self.nodes.contains_key(&host)
                || !self.nodes.contains_key(&member)
            {
                return false;
            }
            self.conns.insert(key(member, host));
            let (host_addrs, member_addrs) = (self.net.addrs(host), self.net.addrs(member));
            let shared = self.caps[&host].intersection(self.caps[&member]);
            let a = self
                .mm(host)
                .on_control_connected(member, member_addrs, shared);
            self.apply(host, a);
            let a = self
                .mm(member)
                .on_control_connected(host, host_addrs, shared);
            self.apply(member, a);
            self.pump();
            true
        }

        fn begin_join(&mut self, member: DeviceId, host: DeviceId) {
            self.try_call(member, |m| m.begin_join(None, host)).unwrap();
            assert_eq!(self.state(member), RoomState::Joining);
            assert!(self.connect(member, host));
        }

        fn join_approved(&mut self, member: DeviceId, host: DeviceId) {
            self.begin_join(member, host);
            self.try_call(host, |m| m.answer_join(member, true, false))
                .unwrap();
            assert_eq!(self.state(member), RoomState::Joined);
        }

        fn cut(&mut self, a: DeviceId, b: DeviceId) {
            self.net.drop_link(a, b);
            self.lose(a, b);
            self.pump();
        }

        fn reconnect(&mut self, member: DeviceId, host: DeviceId) {
            self.net.restore_link(member, host);
            assert!(self.connect(member, host));
        }

        fn conns_of(&self, id: DeviceId) -> Vec<(DeviceId, DeviceId)> {
            self.conns
                .iter()
                .filter(|(a, b)| *a == id || *b == id)
                .copied()
                .collect()
        }

        fn partition(&mut self, id: DeviceId) {
            self.net.partition(id);
            for (a, b) in self.conns_of(id) {
                self.lose(a, b);
            }
            self.pump();
        }

        /// The process dies: no goodbye, the peers see the link drop.
        fn kill(&mut self, id: DeviceId) {
            self.nodes.remove(&id);
            self.net.partition(id);
            for (a, b) in self.conns_of(id) {
                self.lose(a, b);
            }
            self.pump();
        }

        fn advance(&mut self, ms: u64) {
            self.clock.advance(Duration::from_millis(ms));
            let ids: Vec<_> = self.nodes.keys().copied().collect();
            for id in ids {
                self.call(id, RoomMachine::on_tick);
            }
        }

        /// (id, name, is_host, online) per roster entry.
        fn view(&self, id: DeviceId) -> Vec<(DeviceId, String, bool, bool)> {
            self.m(id)
                .roster()
                .iter()
                .map(|m| (m.device_id, m.name.clone(), m.is_host, m.online))
                .collect()
        }
        fn ids(&self, id: DeviceId) -> Vec<DeviceId> {
            self.m(id).roster().iter().map(|m| m.device_id).collect()
        }
        fn member(&self, on: DeviceId, who: DeviceId) -> MemberInfo {
            self.m(on)
                .roster()
                .iter()
                .find(|m| m.device_id == who)
                .cloned()
                .unwrap()
        }
        fn sent(&self, from: DeviceId, to: DeviceId) -> Vec<ControlMessage> {
            self.obs(from)
                .log
                .iter()
                .filter_map(|a| match a {
                    RoomAction::SendControl { to: t, msg } if *t == to => Some(msg.clone()),
                    _ => None,
                })
                .collect()
        }
        fn logged(&self, on: DeviceId, action: &RoomAction) -> bool {
            self.obs(on).log.contains(action)
        }
    }

    fn denied(code: WireErrorCode) -> ControlMessage {
        ControlMessage::JoinDecision(JoinDecision::Denied { code })
    }

    /// Host 1 ("Host") hosting "Room", members 2.. approved in order.
    fn room_with(members: u8) -> (Harness, DeviceId, Vec<DeviceId>) {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let ms = (2..2 + members)
            .map(|n| {
                let d = h.add(n, &format!("PC-{n}"));
                h.join_approved(d, host);
                d
            })
            .collect();
        (h, host, ms)
    }

    #[test]
    fn idle_create_room_transitions_to_hosting_and_advertises() {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        assert_eq!(h.state(host), RoomState::Idle);
        assert_eq!(h.m(host).room_id(), None);
        assert_eq!(h.m(host).room_name(), None);
        assert!(h.m(host).roster().is_empty());

        let actions = h
            .mm(host)
            .create_room("  Living\u{202E} room\n", PORT)
            .unwrap();
        assert_eq!(h.state(host), RoomState::Hosting);
        let room_id = h.m(host).room_id().unwrap();
        assert_ne!(room_id, ANY_ROOM);
        assert_eq!(h.m(host).room_name(), Some("Living room"));
        assert_eq!(
            actions,
            vec![RoomAction::StartAdvertising(RoomAdvert {
                room_id,
                room_name: "Living room".into(),
                member_count: 1,
                port: PORT,
            })]
        );
        assert_eq!(
            h.m(host).roster(),
            &[MemberInfo {
                device_id: host,
                cert_fp: fp(1),
                name: "Host".into(),
                display_disambiguator: None,
                is_host: true,
                online: true,
                addrs: vec![],
                monitors: vec![],
            }]
        );
        assert!(h.m(host).pending_joins().is_empty());

        // An empty name falls back to the default; ids are random.
        let other = h.add(2, "Other");
        h.try_call(other, |m| m.create_room(" \t ", PORT)).unwrap();
        assert_eq!(h.m(other).room_name(), Some(DEFAULT_ROOM_NAME));
        assert_ne!(h.m(other).room_id(), Some(room_id));
    }

    #[test]
    fn hosting_leave_room_notifies_members_and_returns_all_to_idle() {
        let (mut h, host, ms) = room_with(2);
        let pending = h.add(9, "Pending");
        h.begin_join(pending, host);
        assert_eq!(h.m(host).pending_joins().len(), 1);

        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(host), RoomState::Idle);
        assert!(h.m(host).roster().is_empty());
        assert!(h.m(host).pending_joins().is_empty());
        assert_eq!(h.m(host).room_id(), None);
        assert!(h.logged(host, &RoomAction::StopAdvertising));
        assert_eq!(h.obs(host).advert, None);
        for &m in &ms {
            assert_eq!(h.sent(host, m).last(), Some(&ControlMessage::RoomClosed));
            assert!(h.logged(host, &RoomAction::DisconnectPeer { peer: m }));
            assert_eq!(h.state(m), RoomState::Idle);
            assert_eq!(h.obs(m).notices, vec![Notice::RoomClosedByHost]);
            assert!(h.m(m).roster().is_empty());
        }
        assert_eq!(h.state(pending), RoomState::Idle);
        assert_eq!(h.obs(pending).notices, vec![Notice::RoomClosedByHost]);
        assert!(h.conns.is_empty());
    }

    #[test]
    fn member_leave_room_returns_to_idle_and_host_updates_roster() {
        let (mut h, host, ms) = room_with(2);
        let (a, b) = (ms[0], ms[1]);
        h.call(a, RoomMachine::leave_room);
        assert_eq!(h.state(a), RoomState::Idle);
        assert!(h.obs(a).notices.is_empty());
        assert_eq!(
            h.sent(a, host),
            vec![
                ControlMessage::JoinRequest {
                    room_id: ANY_ROOM,
                    device: dev(2, "PC-2")
                },
                ControlMessage::LeaveRoom
            ]
        );
        assert!(h.logged(a, &RoomAction::DisconnectPeer { peer: host }));
        assert!(h.m(a).roster().is_empty());

        assert_eq!(h.state(host), RoomState::Hosting);
        assert_eq!(h.ids(host), vec![host, b]);
        assert_eq!(h.ids(b), vec![host, b]);
        assert_eq!(h.obs(host).advert.as_ref().unwrap().member_count, 2);
        assert_eq!(h.obs(host).allowed, Some(fps(&[3])));
        assert_eq!(h.obs(b).allowed, Some(fps(&[1])));

        // Leaving while idle does nothing.
        assert!(h.mm(a).leave_room().is_empty());
    }

    #[test]
    fn join_approved_syncs_roster_across_host_and_three_members() {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let room_id = h.m(host).room_id().unwrap();
        let a = h.add(2, "PC-2");
        h.begin_join(a, host);
        assert_eq!(
            h.sent(a, host),
            vec![ControlMessage::JoinRequest {
                room_id: ANY_ROOM,
                device: dev(2, "PC-2")
            }]
        );
        assert_eq!(
            h.obs(host).prompts,
            vec![(a, "PC-2".into(), fp(2).prefix_hex())]
        );
        assert_eq!(h.m(host).pending_joins()[0].device_id, a);
        assert_eq!(h.m(host).pending_joins()[0].cert_fp, fp(2));
        assert_eq!(h.state(a), RoomState::Joining);
        h.try_call(host, |m| m.answer_join(a, true, false)).unwrap();
        assert!(h.m(host).pending_joins().is_empty());
        let b = h.add(3, "PC-3");
        h.join_approved(b, host);
        let c = h.add(4, "PC-4");
        h.join_approved(c, host);

        let expected = h.view(host);
        assert_eq!(expected.len(), 4);
        assert!(expected.iter().all(|e| e.3));
        assert_eq!(h.ids(host), vec![host, a, b, c]);
        for (n, &m) in [a, b, c].iter().enumerate() {
            assert_eq!(h.state(m), RoomState::Joined);
            assert_eq!(h.view(m), expected);
            assert_eq!(h.m(m).room_id(), Some(room_id));
            assert_eq!(h.m(m).room_name(), Some("Room"));
            let others: Vec<u8> = (1..=4).filter(|&x| x != n as u8 + 2).collect();
            assert_eq!(h.obs(m).allowed, Some(fps(&others)));
            assert_eq!(
                h.obs(m).saved.last(),
                Some(&SavedRoom {
                    room_id,
                    room_name: "Room".into(),
                    host_device_id: host,
                    host_cert_fp: fp(1),
                    host_name: "Host".into(),
                    last_addrs: vec![addr(1, 1)],
                    auto_rejoin: false,
                })
            );
            // The host fills in the member's addresses.
            assert_eq!(h.member(host, m).addrs, vec![addr(n as u8 + 2, 1)]);
            assert_eq!(h.member(a, m).addrs, vec![addr(n as u8 + 2, 1)]);
        }
        assert_eq!(h.obs(host).allowed, Some(fps(&[2, 3, 4])));
        assert_eq!(h.obs(host).advert.as_ref().unwrap().member_count, 4);
        assert_eq!(h.obs(host).prompts.len(), 3);
    }

    #[test]
    fn join_denied_returns_joiner_to_idle_with_notice() {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let a = h.add(2, "PC-2");
        h.begin_join(a, host);
        h.try_call(host, |m| m.answer_join(a, false, false))
            .unwrap();
        assert_eq!(h.sent(host, a), vec![denied(WireErrorCode::JoinDenied)]);
        assert!(h.logged(host, &RoomAction::DisconnectPeer { peer: a }));
        assert_eq!(h.state(a), RoomState::Idle);
        assert_eq!(h.obs(a).notices, vec![Notice::JoinDenied]);
        assert!(h.obs(a).saved.is_empty());
        assert!(h.m(host).pending_joins().is_empty());
        assert_eq!(h.ids(host), vec![host]);
        assert_eq!(
            h.mm(host).answer_join(a, true, false),
            Err(Notice::ProtocolError)
        );
    }

    #[test]
    fn join_wrong_code_returns_joiner_to_idle_with_notice() {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let room_id = h.m(host).room_id();
        let a = h.add(2, "PC-2");
        h.try_call(a, |m| m.begin_join(room_id, host)).unwrap();
        h.call(a, |m| m.on_pair_failed(WireErrorCode::PairingFailed));
        assert_eq!(h.state(a), RoomState::Idle);
        assert_eq!(h.obs(a).notices, vec![Notice::PairingFailed]);

        h.try_call(a, |m| m.begin_join(room_id, host)).unwrap();
        h.call(a, |m| {
            m.on_pair_failed(WireErrorCode::PairingLockedOut {
                retry_after_secs: 30,
            })
        });
        assert_eq!(h.state(a), RoomState::Idle);
        assert_eq!(
            h.obs(a).notices.last(),
            Some(&Notice::PairingLockedOut { seconds: 30 })
        );
        // A late failure while idle changes nothing.
        assert!(
            h.mm(a)
                .on_pair_failed(WireErrorCode::PairingFailed)
                .is_empty()
        );
        assert!(h.m(host).pending_joins().is_empty());
        assert!(h.obs(host).prompts.is_empty());
    }

    #[test]
    fn join_request_times_out_after_60s_returning_joiner_to_idle() {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let a = h.add(2, "PC-2");
        h.begin_join(a, host);
        h.advance(JOIN_APPROVAL_TIMEOUT_MS - 1);
        assert_eq!(h.state(a), RoomState::Joining);
        assert_eq!(h.m(host).pending_joins().len(), 1);
        h.advance(1);
        assert_eq!(h.state(a), RoomState::Idle);
        assert_eq!(h.obs(a).notices, vec![Notice::JoinTimedOut]);
        assert!(h.m(host).pending_joins().is_empty());
        assert_eq!(h.ids(host), vec![host]);
        assert!(h.conns.is_empty());

        // The joiner's own timer fires even if the host never answers.
        let b = h.add(3, "PC-3");
        h.try_call(b, |m| m.begin_join(None, host)).unwrap();
        h.advance(JOIN_APPROVAL_TIMEOUT_MS);
        assert_eq!(h.state(b), RoomState::Idle);
        assert_eq!(h.obs(b).notices, vec![Notice::JoinTimedOut]);
        assert!(h.logged(b, &RoomAction::DisconnectPeer { peer: host }));
    }

    #[test]
    fn joined_connection_lost_enters_reconnecting_and_restores_within_30s() {
        let (mut h, host, ms) = room_with(2);
        let (a, b) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        h.cut(a, host);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert_eq!(h.obs(a).notices, vec![Notice::ConnectionLostReconnecting]);
        assert!(!h.member(host, a).online);
        assert!(!h.member(b, a).online);

        h.advance(RECONNECT_GIVE_UP_MS - 1_000);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert_eq!(h.ids(host).len(), 3);

        h.reconnect(a, host);
        assert_eq!(h.state(a), RoomState::Joined);
        assert_eq!(
            h.sent(a, host).last(),
            Some(&ControlMessage::JoinRequest {
                room_id,
                device: dev(2, "PC-2")
            })
        );
        assert!(h.member(host, a).online);
        assert!(h.member(b, a).online);
        assert_eq!(h.view(a), h.view(host));
        assert_eq!(h.obs(host).prompts.len(), 2);

        // Both timers were cleared.
        h.advance(RECONNECT_GIVE_UP_MS);
        assert_eq!(h.state(a), RoomState::Joined);
        assert_eq!(h.ids(host).len(), 3);
        assert_eq!(h.obs(a).notices, vec![Notice::ConnectionLostReconnecting]);
    }

    #[test]
    fn reconnecting_exceeding_30s_returns_member_to_idle_and_host_evicts_member() {
        let (mut h, host, ms) = room_with(2);
        let (a, b) = (ms[0], ms[1]);
        h.cut(a, host);
        h.advance(RECONNECT_GIVE_UP_MS - 1);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert_eq!(h.ids(host).len(), 3);
        h.advance(1);
        assert_eq!(h.state(a), RoomState::Idle);
        assert_eq!(
            h.obs(a).notices,
            vec![
                Notice::ConnectionLostReconnecting,
                Notice::DisconnectedTimeout
            ]
        );
        assert!(h.m(a).roster().is_empty());
        assert_eq!(h.ids(host), vec![host, b]);
        assert_eq!(h.ids(b), vec![host, b]);
        assert_eq!(h.obs(host).advert.as_ref().unwrap().member_count, 2);
        assert_eq!(h.obs(host).allowed, Some(fps(&[3])));
        assert_eq!(h.obs(b).allowed, Some(fps(&[1])));
    }

    #[test]
    fn member_sleep_resume_short_recovers_and_long_sleep_returns_to_idle() {
        let (mut h, host, ms) = room_with(2);
        let (a, b) = (ms[0], ms[1]);
        h.partition(a);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        h.advance(20_000);
        h.net.heal_partition(a);
        assert!(h.connect(a, host));
        assert_eq!(h.state(a), RoomState::Joined);
        assert!(h.member(b, a).online);

        h.partition(a);
        h.advance(31_000);
        assert_eq!(h.state(a), RoomState::Idle);
        assert_eq!(h.obs(a).notices.last(), Some(&Notice::DisconnectedTimeout));
        assert_eq!(h.ids(host), vec![host, b]);
        assert_eq!(h.ids(b), vec![host, b]);
    }

    #[test]
    fn host_killed_causes_members_to_return_to_idle_with_notice() {
        let (mut h, host, ms) = room_with(2);
        h.kill(host);
        for &m in &ms {
            assert_eq!(h.state(m), RoomState::Reconnecting);
            assert_eq!(h.obs(m).notices, vec![Notice::ConnectionLostReconnecting]);
        }
        h.advance(RECONNECT_GIVE_UP_MS);
        for &m in &ms {
            assert_eq!(h.state(m), RoomState::Idle);
            assert_eq!(
                h.obs(m).notices,
                vec![
                    Notice::ConnectionLostReconnecting,
                    Notice::DisconnectedTimeout
                ]
            );
        }

        // The host restarts with no room: the rejoin is refused at once.
        let (mut h, host, ms) = room_with(1);
        let a = ms[0];
        h.kill(host);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        h.add(1, "Host");
        assert!(h.connect(a, host));
        assert_eq!(h.state(host), RoomState::Idle);
        assert_eq!(
            h.sent(host, a),
            vec![denied(WireErrorCode::RoomClosedByHost)]
        );
        assert_eq!(h.state(a), RoomState::Idle);
        assert_eq!(
            h.obs(a).notices,
            vec![Notice::ConnectionLostReconnecting, Notice::RoomClosedByHost]
        );
    }

    #[test]
    fn remove_member_disconnects_target_and_updates_remaining_roster() {
        let (mut h, host, ms) = room_with(3);
        let (a, b, c) = (ms[0], ms[1], ms[2]);
        h.try_call(host, |m| m.remove_member(b)).unwrap();
        assert_eq!(
            h.sent(host, b).last(),
            Some(&ControlMessage::MemberRemoved {
                device: b,
                reason: WireErrorCode::RemovedByHost
            })
        );
        assert!(h.logged(host, &RoomAction::DisconnectPeer { peer: b }));
        assert_eq!(h.state(b), RoomState::Idle);
        assert_eq!(h.obs(b).notices, vec![Notice::RemovedByHost]);
        for on in [host, a, c] {
            assert_eq!(h.ids(on), vec![host, a, c]);
        }
        assert_eq!(h.obs(host).advert.as_ref().unwrap().member_count, 3);
        assert_eq!(h.obs(host).allowed, Some(fps(&[2, 4])));
        assert_eq!(h.obs(a).allowed, Some(fps(&[1, 4])));

        assert_eq!(h.mm(host).remove_member(b), Err(Notice::ProtocolError));
        assert_eq!(h.mm(host).remove_member(host), Err(Notice::ProtocolError));
        assert_eq!(h.mm(a).remove_member(c), Err(Notice::ProtocolError));
        assert_eq!(h.ids(host), vec![host, a, c]);
    }

    #[test]
    fn five_device_limit_accepts_fifth_and_refuses_sixth_with_room_full() {
        let (mut h, host, _) = room_with(3);
        let d = h.add(5, "PC-5");
        let e = h.add(6, "PC-6");
        h.begin_join(d, host);
        h.begin_join(e, host);
        assert_eq!(h.m(host).pending_joins().len(), 2);
        h.try_call(host, |m| m.answer_join(d, true, false)).unwrap();
        assert_eq!(h.state(d), RoomState::Joined);
        assert_eq!(h.ids(host).len(), MAX_ROOM_DEVICES);
        assert_eq!(h.ids(d).len(), MAX_ROOM_DEVICES);
        assert_eq!(h.obs(host).advert.as_ref().unwrap().member_count, 5);

        // Approved too late: the room filled up while it was pending.
        h.try_call(host, |m| m.answer_join(e, true, false)).unwrap();
        assert_eq!(h.state(e), RoomState::Idle);
        assert_eq!(h.obs(e).notices, vec![Notice::RoomFull]);
        assert!(h.m(host).pending_joins().is_empty());

        // A request to a full room is refused without a prompt.
        let f = h.add(7, "PC-7");
        h.begin_join(f, host);
        assert_eq!(h.sent(host, f), vec![denied(WireErrorCode::RoomFull)]);
        assert_eq!(h.state(f), RoomState::Idle);
        assert_eq!(h.obs(f).notices, vec![Notice::RoomFull]);
        assert_eq!(h.obs(host).prompts.len(), 5);
        assert_eq!(h.ids(host).len(), MAX_ROOM_DEVICES);
        assert!(!h.ids(host).contains(&e) && !h.ids(host).contains(&f));
    }

    #[test]
    fn create_or_join_rejected_when_not_idle() {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let joining = h.add(2, "PC-2");
        h.try_call(joining, |m| m.begin_join(None, host)).unwrap();
        let joined = h.add(3, "PC-3");
        h.join_approved(joined, host);
        let reconnecting = h.add(4, "PC-4");
        h.join_approved(reconnecting, host);
        h.cut(reconnecting, host);

        for (dev, state) in [
            (host, RoomState::Hosting),
            (joining, RoomState::Joining),
            (joined, RoomState::Joined),
            (reconnecting, RoomState::Reconnecting),
        ] {
            assert_eq!(h.state(dev), state);
            let room = h.m(dev).room_id();
            assert_eq!(
                h.mm(dev).create_room("Other", PORT),
                Err(Notice::AlreadyInRoom)
            );
            assert_eq!(
                h.mm(dev).begin_join(None, id(9)),
                Err(Notice::AlreadyInRoom)
            );
            assert_eq!(h.state(dev), state);
            assert_eq!(h.m(dev).room_id(), room);
        }
    }

    #[test]
    fn duplicate_device_join_replaces_stale_session_or_rejects_cleanly() {
        let (mut h, host, ms) = room_with(1);
        let a = ms[0];
        // The member noticed the drop; the host still has the stale session.
        h.conns.remove(&key(a, host));
        h.call(a, |m| m.on_peer_disconnected(host));
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert!(h.member(host, a).online);
        assert!(h.connect(a, host));
        assert_eq!(h.state(a), RoomState::Joined);
        assert_eq!(h.ids(host), vec![host, a]);
        assert!(h.member(host, a).online);
        assert_eq!(h.obs(host).prompts.len(), 1);

        // Same id, different certificate: refused, roster untouched.
        let clock: Arc<dyn Clock> = h.clock.clone();
        let impostor_dev = WireDeviceInfo {
            id: a,
            cert_fp: fp(99),
            name: "Impostor".into(),
        };
        let mut impostor = RoomMachine::new(impostor_dev.clone(), clock);
        impostor.begin_join(None, host).unwrap();
        let req = impostor.on_control_connected(host, vec![addr(1, 1)], Capabilities::LAYOUT);
        let [RoomAction::SendControl { msg, .. }] = req.as_slice() else {
            panic!("{req:?}")
        };
        let reply = h.mm(host).on_control_message(a, msg.clone());
        assert_eq!(
            reply,
            vec![
                RoomAction::SendControl {
                    to: a,
                    msg: denied(WireErrorCode::DuplicateDevice)
                },
                RoomAction::DisconnectPeer { peer: a }
            ]
        );
        assert_eq!(h.ids(host), vec![host, a]);
        assert_eq!(h.member(host, a).cert_fp, fp(2));
        let out = impostor.on_control_message(host, denied(WireErrorCode::DuplicateDevice));
        assert!(out.contains(&RoomAction::EmitNotice(Notice::DuplicateDeviceSession)));
        assert_eq!(impostor.state(), RoomState::Idle);

        // A repeated request while pending gives one prompt.
        let p = h.add(3, "PC-3");
        h.begin_join(p, host);
        h.call(p, |m| {
            m.on_control_connected(host, vec![addr(1, 1)], Capabilities::LAYOUT)
        });
        assert_eq!(h.sent(p, host).len(), 2);
        assert_eq!(h.m(host).pending_joins().len(), 1);
        assert_eq!(h.obs(host).prompts.iter().filter(|x| x.0 == p).count(), 1);
    }

    #[test]
    fn same_name_devices_receive_short_id_disambiguators() {
        let mut h = Harness::new();
        let host = h.add(1, "Office");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let a = h.add(2, "Laptop");
        h.join_approved(a, host);
        let b = h.add(3, "laptop");
        h.join_approved(b, host);
        let c = h.add(4, "Desk");
        h.join_approved(c, host);
        for on in [host, a, b, c] {
            assert_eq!(h.member(on, a).display_disambiguator, Some(a.short_hex()));
            assert_eq!(h.member(on, b).display_disambiguator, Some(b.short_hex()));
            assert_eq!(h.member(on, host).display_disambiguator, None);
            assert_eq!(h.member(on, c).display_disambiguator, None);
        }
        h.call(b, RoomMachine::leave_room);
        for on in [host, a, c] {
            assert_eq!(h.member(on, a).display_disambiguator, None);
        }
    }

    #[test]
    fn remembered_trusted_member_rejoins_without_manual_approval() {
        let mut h = Harness::new();
        let host = h.add(1, "Host");
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let a = h.add(2, "PC-2");
        h.mm(host).set_remembered(BTreeSet::from([a]));
        h.begin_join(a, host);
        assert_eq!(h.state(a), RoomState::Joined);
        assert!(h.obs(host).prompts.is_empty());
        assert!(h.obs(a).saved.last().unwrap().auto_rejoin);
        assert!(matches!(
            h.sent(host, a).last(),
            Some(ControlMessage::JoinDecision(JoinDecision::Approved {
                remembered: true,
                ..
            }))
        ));

        // Approved with "remember": the next join needs no prompt.
        let b = h.add(3, "PC-3");
        h.begin_join(b, host);
        h.try_call(host, |m| m.answer_join(b, true, true)).unwrap();
        assert!(h.obs(b).saved.last().unwrap().auto_rejoin);
        h.call(b, RoomMachine::leave_room);
        assert_eq!(h.ids(host), vec![host, a]);
        h.begin_join(b, host);
        assert_eq!(h.state(b), RoomState::Joined);
        assert_eq!(h.obs(host).prompts.len(), 1);
        assert_eq!(h.ids(host), vec![host, a, b]);
    }

    #[test]
    fn messages_from_wrong_sender_are_ignored() {
        let (mut h, host, ms) = room_with(2);
        let (a, b) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        let roster_a = h.m(a).roster().to_vec();
        let members: Vec<WireMember> = roster_a
            .iter()
            .map(|m| WireMember {
                device: WireDeviceInfo {
                    id: m.device_id,
                    cert_fp: m.cert_fp,
                    name: m.name.clone(),
                },
                addrs: vec![],
                is_host: m.is_host,
                online: false,
            })
            .collect();
        let forged = [
            ControlMessage::RoomClosed,
            ControlMessage::RosterSync {
                revision: 999,
                room_id,
                room_name: "Evil".into(),
                members: members.clone(),
            },
            ControlMessage::MemberRemoved {
                device: a,
                reason: WireErrorCode::RemovedByHost,
            },
            denied(WireErrorCode::RoomFull),
            ControlMessage::Error {
                code: WireErrorCode::ProtocolViolation,
            },
        ];
        for msg in forged {
            assert!(h.mm(a).on_control_message(b, msg).is_empty());
            assert_eq!(h.state(a), RoomState::Joined);
            assert_eq!(h.m(a).roster(), roster_a.as_slice());
        }
        // A stale revision from the real host is ignored too.
        let stale = ControlMessage::RosterSync {
            revision: 1,
            room_id,
            room_name: "Room".into(),
            members,
        };
        assert!(h.mm(a).on_control_message(host, stale).is_empty());
        assert_eq!(h.m(a).roster(), roster_a.as_slice());

        // A JoinRequest claiming another device's identity.
        let roster_host = h.m(host).roster().to_vec();
        let spoof = ControlMessage::JoinRequest {
            room_id,
            device: dev(3, "PC-3"),
        };
        assert!(h.mm(host).on_control_message(a, spoof).is_empty());
        let stranger_spoof = ControlMessage::JoinRequest {
            room_id,
            device: dev(2, "PC-2"),
        };
        assert!(
            h.mm(host)
                .on_control_message(id(9), stranger_spoof)
                .is_empty()
        );
        // A stranger cannot leave or push rosters.
        assert!(
            h.mm(host)
                .on_control_message(id(9), ControlMessage::LeaveRoom)
                .is_empty()
        );
        assert!(
            h.mm(host)
                .on_control_message(a, ControlMessage::RoomClosed)
                .is_empty()
        );
        assert_eq!(h.m(host).roster(), roster_host.as_slice());
        assert!(h.m(host).pending_joins().is_empty());
    }

    #[test]
    fn host_address_change_reconnect_updates_member_addrs() {
        let (mut h, host, ms) = room_with(2);
        let (a, b) = (ms[0], ms[1]);
        let new_host = vec![addr(1, 50), addr(1, 51)];
        h.net.rebind_addrs(host, new_host.clone());
        h.cut(a, host);
        h.reconnect(a, host);
        assert_eq!(h.state(a), RoomState::Joined);
        assert_eq!(h.member(a, host).addrs, new_host);
        assert_eq!(h.obs(a).saved.last().unwrap().last_addrs, new_host);

        let new_a = vec![addr(2, 77)];
        h.net.rebind_addrs(a, new_a.clone());
        h.cut(a, host);
        h.reconnect(a, host);
        assert_eq!(h.member(host, a).addrs, new_a);
        assert_eq!(h.member(b, a).addrs, new_a);
    }

    // ----- succession record (host migration, HM-T1) -----

    fn is_migration_variant(msg: &ControlMessage) -> bool {
        matches!(
            msg,
            ControlMessage::RoomSuccession(_)
                | ControlMessage::HostHandover { .. }
                | ControlMessage::HostIs { .. }
        )
    }

    /// Host 1 hosting "Room" with members approved in order; each entry
    /// of `caps` is one member's capabilities.
    fn room_with_caps(caps: &[Capabilities]) -> (Harness, DeviceId, Vec<DeviceId>) {
        let mut h = Harness::new();
        let host = h.add_with_caps(1, "Host", MIGRATING);
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let ms = caps
            .iter()
            .zip(2u8..)
            .map(|(&c, n)| {
                let d = h.add_with_caps(n, &format!("PC-{n}"), c);
                h.join_approved(d, host);
                d
            })
            .collect();
        (h, host, ms)
    }

    /// The record `on` holds, as candidates and revision.
    fn record_of(h: &Harness, on: DeviceId) -> Option<(Vec<DeviceId>, u64)> {
        h.m(on)
            .succession()
            .map(|s| (s.candidates.clone(), s.revision))
    }

    /// A `RoomSuccession` built from `on`'s own record.
    fn succession_msg(
        h: &Harness,
        on: DeviceId,
        change: impl FnOnce(&mut WireSuccession),
    ) -> ControlMessage {
        let mut wire = h.m(on).succession().unwrap().to_wire();
        change(&mut wire);
        ControlMessage::RoomSuccession(wire)
    }

    #[test]
    fn host_sends_succession_only_to_migration_members() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, Capabilities::LAYOUT, MIGRATING]);
        let (a, old, c) = (ms[0], ms[1], ms[2]);
        // A member advertising nothing at all is treated like a 1.1 one.
        let bare = h.add_with_caps(5, "PC-5", Capabilities::default());
        h.join_approved(bare, host);

        // Every Approved and RosterSync to a migration member is followed
        // at once by the record for the same revision.
        for &m in &[a, c] {
            let sent = h.sent(host, m);
            assert!(!sent.is_empty());
            for (i, msg) in sent.iter().enumerate() {
                let revision = match msg {
                    ControlMessage::JoinDecision(JoinDecision::Approved { revision, .. })
                    | ControlMessage::RosterSync { revision, .. } => *revision,
                    _ => continue,
                };
                let Some(ControlMessage::RoomSuccession(record)) = sent.get(i + 1) else {
                    panic!("no record after {msg:?}");
                };
                assert_eq!(record.revision, revision);
            }
        }
        // Nothing new ever reaches the others.
        for &m in &[old, bare] {
            let sent = h.sent(host, m);
            assert!(!sent.is_empty());
            assert!(!sent.iter().any(is_migration_variant), "{sent:?}");
            assert_eq!(h.m(m).succession(), None);
        }
        // Candidates: migration members only, in join order; everyone
        // holds the record for the current revision.
        let revision = h.m(host).revision;
        let expected = Some((vec![a, c], revision));
        assert_eq!(record_of(&h, host), expected);
        assert_eq!(record_of(&h, a), expected);
        assert_eq!(record_of(&h, c), expected);
        let record = h.m(a).succession().unwrap().clone();
        assert_eq!(record.original_host, dev(1, "Host"));
        assert!(record.remembered.is_empty());

        // An offline member keeps its place; a member that left does not.
        h.cut(a, host);
        let revision = h.m(host).revision;
        assert_eq!(record_of(&h, c), Some((vec![a, c], revision)));
        h.call(c, RoomMachine::leave_room);
        assert_eq!(record_of(&h, host).unwrap().0, vec![a]);
        assert!(!h.sent(host, old).iter().any(is_migration_variant));

        // A host whose own Hello lacks migration never sends a record,
        // even to members that speak it.
        let mut h = Harness::new();
        let host = h.add_with_caps(1, "Host", Capabilities::LAYOUT);
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let a = h.add_with_caps(2, "PC-2", MIGRATING);
        h.join_approved(a, host);
        let b = h.add_with_caps(3, "PC-3", MIGRATING);
        h.join_approved(b, host);
        for m in [a, b] {
            assert!(!h.sent(host, m).iter().any(is_migration_variant));
            assert_eq!(h.m(m).succession(), None);
        }
    }

    #[test]
    fn member_keeps_succession_only_for_current_roster_revision() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let a = ms[0];
        let revision = h.m(a).revision;
        let held = h.m(a).succession().cloned().unwrap();
        assert_eq!(held.revision, revision);

        // Older and newer revisions are ignored.
        for other in [revision - 1, revision + 1, 0, u64::MAX] {
            let msg = succession_msg(&h, a, |w| w.revision = other);
            assert!(h.mm(a).on_control_message(host, msg).is_empty());
            assert_eq!(h.m(a).succession(), Some(&held));
        }

        // A newer roster drops the old record until the host's next one.
        let next = ControlMessage::RosterSync {
            revision: revision + 1,
            room_id: h.m(host).room_id().unwrap(),
            room_name: "Room".into(),
            members: h.m(host).wire_members(),
        };
        let stale = succession_msg(&h, a, |_| {});
        assert!(!h.mm(a).on_control_message(host, next).is_empty());
        assert_eq!(h.m(a).succession(), None);
        // The old record does not come back.
        assert!(h.mm(a).on_control_message(host, stale).is_empty());
        assert_eq!(h.m(a).succession(), None);
        let fresh = {
            let mut wire = held.to_wire();
            wire.revision = revision + 1;
            ControlMessage::RoomSuccession(wire)
        };
        assert!(h.mm(a).on_control_message(host, fresh).is_empty());
        assert_eq!(
            record_of(&h, a),
            Some((held.candidates.clone(), revision + 1))
        );

        // A record is only taken while in the room.
        let b = ms[1];
        h.cut(b, host);
        assert_eq!(h.state(b), RoomState::Reconnecting);
        let before = h.m(b).succession().cloned();
        let msg = succession_msg(&h, b, |_| {});
        assert!(h.mm(b).on_control_message(host, msg).is_empty());
        assert_eq!(h.m(b).succession().cloned(), before);
        // Leaving forgets it.
        h.call(a, RoomMachine::leave_room);
        assert_eq!(h.m(a).succession(), None);
    }

    #[test]
    fn succession_with_candidate_order_not_matching_roster_rank_ignored() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (a, b, c) = (ms[0], ms[1], ms[2]);
        let held = h.m(a).succession().cloned().unwrap();
        assert_eq!(held.candidates, vec![a, b, c]);

        let with_candidates =
            |h: &Harness, ids: Vec<DeviceId>| succession_msg(h, a, |w| w.candidates = ids);
        let forged = [
            // Reordered.
            with_candidates(&h, vec![c, b, a]),
            with_candidates(&h, vec![b, a]),
            // Naming the host.
            with_candidates(&h, vec![host, a, b]),
            // Naming a device outside the roster.
            with_candidates(&h, vec![a, id(9)]),
            // The original host with another certificate.
            succession_msg(&h, a, |w| w.original_host.cert_fp = fp(0xee)),
        ];
        for msg in forged {
            assert!(h.mm(a).on_control_message(host, msg).is_empty());
            assert_eq!(h.m(a).succession(), Some(&held));
        }
        // A subset in rank order is consistent (the others may simply not
        // speak migration) and replaces the record.
        let msg = succession_msg(&h, a, |w| w.candidates = vec![a, c]);
        assert!(h.mm(a).on_control_message(host, msg).is_empty());
        assert_eq!(h.m(a).succession().unwrap().candidates, vec![a, c]);
    }

    #[test]
    fn succession_from_non_host_ignored() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (a, b) = (ms[0], ms[1]);
        let held = h.m(a).succession().cloned().unwrap();
        // A valid record, but from another member.
        let msg = succession_msg(&h, b, |w| w.candidates = vec![b]);
        assert!(h.mm(a).on_control_message(b, msg.clone()).is_empty());
        assert!(h.mm(a).on_control_message(id(9), msg.clone()).is_empty());
        assert_eq!(h.m(a).succession(), Some(&held));
        // The host ignores records sent to it.
        let host_record = h.m(host).succession().cloned();
        assert!(h.mm(host).on_control_message(a, msg.clone()).is_empty());
        assert_eq!(h.m(host).succession().cloned(), host_record);
        // A joiner waiting for approval ignores one too, even from its host.
        let joiner = h.add_with_caps(9, "PC-9", MIGRATING);
        h.begin_join(joiner, host);
        assert_eq!(h.state(joiner), RoomState::Joining);
        assert!(h.mm(joiner).on_control_message(host, msg).is_empty());
        assert_eq!(h.m(joiner).succession(), None);
        // HostHandover and HostIs change nothing yet.
        let handover = ControlMessage::HostHandover {
            successor: a,
            revision: h.m(a).revision,
        };
        let host_is = ControlMessage::HostIs {
            room_id: h.m(host).room_id().unwrap(),
            host: b,
        };
        for msg in [handover, host_is] {
            assert!(h.mm(a).on_control_message(host, msg.clone()).is_empty());
            assert!(h.mm(host).on_control_message(a, msg).is_empty());
        }
        assert_eq!(h.state(a), RoomState::Joined);
        assert_eq!(h.state(host), RoomState::Hosting);
    }

    #[test]
    fn roster_order_is_append_only_across_rejoin_and_eviction() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (a, b, c) = (ms[0], ms[1], ms[2]);
        let agree = |h: &Harness, order: &[DeviceId]| {
            for on in std::iter::once(host).chain(order.iter().copied().skip(1)) {
                if h.state(on) == RoomState::Joined || on == host {
                    assert_eq!(h.ids(on), order, "roster on {on:?}");
                }
            }
            let candidates: Vec<DeviceId> = order.iter().copied().skip(1).collect();
            assert_eq!(record_of(h, host).unwrap().0, candidates);
        };
        agree(&h, &[host, a, b, c]);

        // A reconnect within 30 s keeps its place.
        h.cut(b, host);
        h.advance(MEMBER_UNREACHABLE_EVICT_MS - 1);
        h.reconnect(b, host);
        assert_eq!(h.state(b), RoomState::Joined);
        agree(&h, &[host, a, b, c]);

        // Leaving and joining again goes to the back of the line.
        h.call(a, RoomMachine::leave_room);
        agree(&h, &[host, b, c]);
        h.join_approved(a, host);
        agree(&h, &[host, b, c, a]);

        // So does a member evicted after 30 s away.
        h.partition(b);
        h.advance(MEMBER_UNREACHABLE_EVICT_MS);
        assert_eq!(h.state(b), RoomState::Idle);
        agree(&h, &[host, c, a]);
        h.net.heal_partition(b);
        h.join_approved(b, host);
        agree(&h, &[host, c, a, b]);
    }
}
