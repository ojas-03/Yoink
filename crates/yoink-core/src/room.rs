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
//! With a succession record (host migration, ADR 0009 §1.6) a lost host
//! starts a walk instead of a plain 30 s wait: after
//! [`SUCCESSION_GRACE_MS`] the member promotes itself when next in line,
//! retargets to the next candidate giving it [`CANDIDATE_WINDOW_MS`], or
//! goes `Idle` when no candidate is left. A `HostIs` answer redirects
//! the walk, capped at [`MAX_HOST_IS_HOPS`] hops.
//!
//! A host that leaves with a migration member online hands the room
//! over instead of closing it (ADR 0009 §1.11): it names the next-ranked
//! member in a `HostHandover` — that successor promotes at once, the
//! others retarget to it inside one candidate window — while
//! `close_room` keeps the old behaviour: `RoomClosed` for everyone, no
//! fallbacks walked.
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
    DeviceId, JoinDecision, MAX_MEMBER_ADDRS, MAX_ROOM_DEVICES, MAX_SUCCESSION_CANDIDATES, RoomId,
    WireDeviceInfo, WireErrorCode, WireMember, WireRememberedDevice, sanitize_name_or_default,
};

use crate::contract::{Notice, RoomState};
use crate::persistence::{MAX_SAVED_ADDRS, SavedHost, SavedRoom};
use crate::succession::{Succession, cap_remembered, next_host, rank_order};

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

/// The grace a member gives the old host to return before it walks the
/// succession candidates (ADR 0009 §1.6). Covers the spread of
/// idle-timeout detection across the room, so the first-ranked member
/// usually wins the promotion.
pub const SUCCESSION_GRACE_MS: u64 = 2_000;

/// How long one succession candidate gets to answer a knocked member
/// before the walk moves to the next (ADR 0009 §1.6).
pub const CANDIDATE_WINDOW_MS: u64 = 8_000;

/// The most `HostIs` redirects one walk follows (ADR 0009 §1.6): beyond
/// that a hint counts as "not hosting" for its sender.
pub const MAX_HOST_IS_HOPS: usize = 4;

/// An acting host probes each device that outranks it at this interval
/// (ADR 0009 §1.8): two co-hosts of one room merge within about a probe
/// interval, the higher rank winning.
pub const RANK_PROBE_INTERVAL_MS: u64 = 5_000;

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
    /// Whether the member has paused its sharing, as it last said itself.
    /// Members of an older minor never say: for them this stays false.
    pub sharing_paused: bool,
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
/// Port note: the room machine never learns its listen port, so a
/// self-promoted host advertises `port: 0`; the engine patches in the
/// real `listen_port` before broadcasting.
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
    /// Send `to` the layout catch-up a fresh member needs: the current
    /// `LayoutSync`, then every stored display report (ADR 0009 §1.9 —
    /// the reclaiming original host must hold revision N before its
    /// `HostHandover` lands; the engine post-pass never sees it because
    /// the step-down has already left `Hosting`).
    SendLayoutCatchup {
        /// The member to catch up.
        to: DeviceId,
    },
    /// The machine promoted this device to host (ADR 0009 §1.7): the
    /// engine opens a host pairing gate, keeps the layout machine's
    /// history and writes the layout it already holds.
    Promoted,
    /// This device goes back into that room only if its user wants it to: he
    /// has left it, or it has ended, or he is not wanted there (ADR 0025).
    StayAway {
        /// The room.
        room_id: RoomId,
    },
    /// Drop the saved-room entry for `room_id` — the reclaim marker a
    /// host writes for the room it hosts (ADR 0009 §1.9) is cleared when
    /// the room ends for good: "Close room for everyone", or a leave no
    /// migration member can survive. A leave that hands the room over
    /// keeps the marker.
    ForgetSavedRoom {
        /// The room whose entry is dropped.
        room_id: RoomId,
    },
    /// Point the host link at `host` — the old host again, a succession
    /// candidate or a `HostIs` hint (ADR 0009 §1.6). The redialer pins
    /// `cert_fp` and dials `addrs`.
    RetargetHost {
        /// The device to dial.
        host: DeviceId,
        /// The certificate it must prove, taken from the roster or the
        /// succession record — never from a message.
        cert_fp: CertFingerprint,
        /// Where it was last reachable.
        addrs: Vec<SocketAddr>,
    },
}

/// Member: a walk down the succession candidates after losing the host
/// (ADR 0009 §1.6). While a walk runs the 30 s give-up does not apply;
/// the current target — `host` — gets its own window.
struct Walk {
    /// The host that was lost, the walk's first target; it is also the
    /// first entry of `tried`.
    origin: DeviceId,
    /// The dead host plus every candidate already tried: unreachable,
    /// refused, or answered "not hosting".
    tried: BTreeSet<DeviceId>,
    /// `HostIs` redirects followed so far; capped at [`MAX_HOST_IS_HOPS`].
    hops: usize,
    /// When the current target's window ends, in [`Clock::now_ms`] time:
    /// [`SUCCESSION_GRACE_MS`] while still targeting `origin`, then a
    /// fresh [`CANDIDATE_WINDOW_MS`] per retarget.
    deadline_ms: u64,
    /// The successor a graceful `HostHandover` named (ADR 0009 §1.11):
    /// it is retried until its window ends instead of being skipped.
    /// `None` on the crash path.
    graceful: Option<DeviceId>,
}

/// A device an acting host probes to learn whether a higher-ranked
/// device hosts the same room (ADR 0009 §1.8). The engine dials it once
/// per [`RANK_PROBE_INTERVAL_MS`] until the merge resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    /// The device.
    pub device: DeviceId,
    /// The certificate it must prove — from the roster or the
    /// succession record, never from a message.
    pub cert_fp: CertFingerprint,
    /// Where it was last reachable.
    pub addrs: Vec<SocketAddr>,
}

/// A device a saved-room join may knock on (ADR 0009 §1.9): the recorded
/// host or one of its `fallback_hosts`, each with the certificate and
/// addresses the saved room proved for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinTarget {
    /// The device.
    pub device: DeviceId,
    /// The certificate it must prove.
    pub cert_fp: CertFingerprint,
    /// Where it was last reached.
    pub addrs: Vec<SocketAddr>,
}

/// Member: the walk down a saved room's host chain (ADR 0009 §1.9). Each
/// target gets [`CANDIDATE_WINDOW_MS`]; a refusal or a dead `HostIs`
/// marks it tried and the walk moves on.
struct JoinWalk {
    /// Every target the saved room knows, in rank order — the recorded
    /// host first. `HostIs` hints are checked against this list; a
    /// certificate is never taken from a message (§1.4).
    known: Vec<JoinTarget>,
    /// The targets already tried: unreachable, refused, or answered
    /// "not hosting".
    tried: BTreeSet<DeviceId>,
    /// `HostIs` redirects followed so far; capped at [`MAX_HOST_IS_HOPS`].
    hops: usize,
    /// A quiet attempt — a startup reclaim or an automatic rejoin —
    /// ends silently instead of showing a notice (§1.9).
    quiet: bool,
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
    /// Host: devices admitted without a prompt, and the certificate
    /// each must connect with (the trust store's "remember for rooms"
    /// list). Kept across rooms.
    remembered: BTreeMap<DeviceId, CertFingerprint>,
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
    /// Member: when the join started or the connection was lost. While a
    /// walk runs, `Walk::deadline_ms` is the clock instead.
    since_ms: u64,
    /// Member: the succession walk after losing a host that left a
    /// record; `None` on the plain redial path.
    walk: Option<Walk>,
    /// Member: the saved-room join walk — the recorded host, then each
    /// fallback in order (ADR 0009 §1.9); `None` on a plain join.
    join_walk: Option<JoinWalk>,
    /// Member: the `remembered` flag of the last `Approved` or
    /// `RosterSync`, kept so a saved-room rewrite after a record arrives
    /// does not lose it.
    saved_remembered: bool,
    /// as its link registry reports it. The early-promotion rule (ADR
    /// 0009 §1.6.5) counts only a link that is really down.
    host_link_up: bool,
    /// The capabilities negotiated with each connected peer, kept while
    /// the peer is in the roster so an offline member keeps its rank.
    peer_caps: BTreeMap<DeviceId, Capabilities>,
    /// Host: the record last sent. Member: the host's record for the
    /// current roster revision, if one arrived and checked out.
    succession: Option<Succession>,
    /// Host: the remembered-device set the previous host handed on (ADR
    /// 0009 §1.10): its certificates are session-pinned and its devices
    /// admitted without a prompt, only while this device hosts.
    inherited_remembered: Vec<WireRememberedDevice>,
    /// The last original host named by a succession record, kept for
    /// display across the gap until the host's new record arrives.
    last_original_host: Option<DeviceId>,
    /// Acting host: devices a probe answer redirected to via `HostIs`
    /// (ADR 0009 §1.8); folded into [`RoomMachine::probe_targets`].
    probe_hints: BTreeSet<DeviceId>,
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
            remembered: BTreeMap::new(),
            peer_addrs: BTreeMap::new(),
            offline_since: BTreeMap::new(),
            host: None,
            host_addrs: Vec::new(),
            expected_room: ANY_ROOM,
            since_ms: 0,
            walk: None,
            join_walk: None,
            saved_remembered: false,
            host_link_up: false,
            peer_caps: BTreeMap::new(),
            succession: None,
            inherited_remembered: Vec::new(),
            last_original_host: None,
            probe_hints: BTreeSet::new(),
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

    /// The device that created the room and takes it back when it
    /// returns (ADR 0009 §1.2): the succession record's original host,
    /// or this device while it hosts a room whose first record has not
    /// been built yet (a room it just created). `None` outside a room
    /// and under a host that does not speak migration.
    pub fn original_host(&self) -> Option<DeviceId> {
        if !self.has_room {
            return None;
        }
        match &self.succession {
            Some(record) => Some(record.original_host.id),
            // Between `Approved`/`RosterSync` and the host's next record
            // the last known original host still applies.
            None => self
                .last_original_host
                .or_else(|| (self.state == RoomState::Hosting).then_some(self.me.id)),
        }
    }

    /// Who hosts the room if the current host leaves now: the first
    /// candidate of the succession record still online in the roster
    /// (ADR 0009 §1.2). `None` without a record or a live candidate.
    pub fn next_host(&self) -> Option<DeviceId> {
        next_host(self.succession.as_ref()?, &self.roster, &BTreeSet::new())
    }

    /// Acting host: the devices that outrank it and are not online
    /// members of its room, in rank order — each gets one probe dial
    /// every [`RANK_PROBE_INTERVAL_MS`] (ADR 0009 §1.8). The original
    /// host leads, then the candidates sitting ahead of this device in
    /// the roster. Empty while not hosting, for the original host
    /// (rank 0 never probes) and without a succession record.
    pub fn probe_targets(&self) -> Vec<ProbeTarget> {
        if self.state != RoomState::Hosting {
            return Vec::new();
        }
        let Some(record) = &self.succession else {
            return Vec::new();
        };
        if record.original_host.id == self.me.id {
            return Vec::new();
        }
        let mut targets: Vec<ProbeTarget> = Vec::new();
        let push = |targets: &mut Vec<ProbeTarget>, target: ProbeTarget| {
            if !targets.iter().any(|t| t.device == target.device) {
                targets.push(target);
            }
        };
        // The original host outranks everyone, wherever — or whether —
        // it still sits in the roster. Skip it while it is an online
        // member: by then it already joined, or the hand-back is due.
        let original = record.original_host.id;
        let seen_addrs = self.peer_addrs.get(&original).into_iter().flatten();
        match self.roster.iter().find(|m| m.device_id == original) {
            Some(member) if member.online => {}
            Some(member) => push(
                &mut targets,
                ProbeTarget {
                    device: original,
                    cert_fp: member.cert_fp,
                    addrs: cap_addrs(
                        member
                            .addrs
                            .iter()
                            .chain(seen_addrs)
                            .chain(&record.original_host_addrs),
                        MAX_MEMBER_ADDRS,
                    ),
                },
            ),
            None => push(
                &mut targets,
                ProbeTarget {
                    device: original,
                    cert_fp: record.original_host.cert_fp,
                    addrs: cap_addrs(
                        record.original_host_addrs.iter().chain(seen_addrs),
                        MAX_MEMBER_ADDRS,
                    ),
                },
            ),
        }
        // Then every candidate ahead of this device in the roster.
        let my_index = self.member_index(self.me.id);
        for member in self.roster.iter().take(my_index.unwrap_or(0)) {
            if member.online || member.is_host || member.device_id == original {
                continue;
            }
            if !record.candidates.contains(&member.device_id) {
                continue;
            }
            let seen = self.peer_addrs.get(&member.device_id);
            push(
                &mut targets,
                ProbeTarget {
                    device: member.device_id,
                    cert_fp: member.cert_fp,
                    addrs: cap_addrs(
                        member.addrs.iter().chain(seen.into_iter().flatten()),
                        MAX_MEMBER_ADDRS,
                    ),
                },
            );
        }
        // The probe set is bounded by what the roster still knows: a
        // candidate evicted after [`MEMBER_UNREACHABLE_EVICT_MS`] leaves
        // it (its certificate is unpinnable anyway), so two hosts split
        // for longer than the eviction window can stay partitioned —
        // the intended bound in §1.8, not "every device that ever
        // outranked this one".
        // `HostIs` redirects collected while probing (§1.8): the named
        // device outranked this one when the hint arrived; it is probed
        // next like any other higher rank.
        for &hint in &self.probe_hints {
            if self.roster.iter().any(|m| m.device_id == hint && m.online) {
                continue;
            }
            // A hint is validated once more at probe time: a device
            // that has since stopped outranking this one (evicted and
            // re-admitted at the roster tail) is not a merge target —
            // stepping down into it would merge the wrong way.
            if !self.outranks_me(hint) {
                continue;
            }
            if let Some((cert_fp, addrs)) = self.known_device(hint) {
                push(
                    &mut targets,
                    ProbeTarget {
                        device: hint,
                        cert_fp,
                        addrs,
                    },
                );
            }
        }
        targets
    }

    /// Host: the devices that may join without a prompt, each with the
    /// certificate it must connect with (the trust store's "remember for
    /// rooms" list). Kept across rooms.
    pub fn set_remembered(&mut self, devices: BTreeMap<DeviceId, CertFingerprint>) {
        self.remembered = devices;
    }

    /// Host: the remembered-device set the previous host handed on in its
    /// succession record (ADR 0009 §1.10); empty otherwise. Its
    /// certificates are session-pinned while this device hosts and dropped
    /// with the room — never written to the trust store.
    pub fn inherited_remembered(&self) -> &[WireRememberedDevice] {
        &self.inherited_remembered
    }

    /// Whether the engine currently holds a control link to `host`. Only
    /// the link registry knows for sure — a timer alone never counts —
    /// and the early-promotion rule (ADR 0009 §1.6.5) relies on it.
    pub fn set_host_link_up(&mut self, up: bool) {
        self.host_link_up = up;
    }

    /// Creates a room hosted by this device. Refused unless `Idle` — a
    /// quiet reclaim attempt still running is cancelled instead of
    /// raising `AlreadyInRoom` (ADR 0009 §1.9).
    pub fn create_room(&mut self, name: &str, port: u16) -> Result<Vec<RoomAction>, Notice> {
        let mut actions = self.cancel_quiet_join();
        if self.state != RoomState::Idle {
            return Err(Notice::AlreadyInRoom);
        }
        let mut id: [u8; 16] = rand::random();
        if RoomId(id) == ANY_ROOM {
            // Odds of 2^-128, but the sentinel must never be a real room.
            id[0] = 1;
        }
        actions.extend(self.open_room(RoomId(id), name, port));
        Ok(actions)
    }

    /// Opens the room again that this device has made, as nobody else has it
    /// (ADR 0025): the same id and name, with nobody else in it yet. Nothing
    /// happens unless `Idle`.
    pub fn reopen_room(&mut self, room: &SavedRoom, port: u16) -> Vec<RoomAction> {
        if self.state != RoomState::Idle || !room.made_here {
            return Vec::new();
        }
        self.open_room(room.room_id, &room.room_name, port)
    }

    /// Hosts a room with only this device in it.
    fn open_room(&mut self, id: RoomId, name: &str, port: u16) -> Vec<RoomAction> {
        self.state = RoomState::Hosting;
        self.room_id = id;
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
            sharing_paused: false,
        }];
        vec![self.advert(), RoomAction::SaveRoom(self.self_marker())]
    }

    /// Starts joining the room hosted by `host`; `room_id` is `None` when
    /// joining by address. The engine then dials and pairs, and calls
    /// [`RoomMachine::on_control_connected`]. Refused unless `Idle` — a
    /// quiet reclaim attempt still running is cancelled instead of
    /// raising `AlreadyInRoom` (ADR 0009 §1.9).
    pub fn begin_join(
        &mut self,
        room_id: Option<RoomId>,
        host: DeviceId,
    ) -> Result<Vec<RoomAction>, Notice> {
        let actions = self.cancel_quiet_join();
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
        Ok(actions)
    }

    /// Starts joining a saved room through its host chain (ADR 0009
    /// §1.9): the recorded host first, then each `fallback_hosts` entry
    /// in order, each getting [`CANDIDATE_WINDOW_MS`]. This device is
    /// never a target — a marker written while hosting means "I was
    /// hosting", and a click on it is a reclaim attempt through the
    /// fallbacks, not a self-join. `quiet` marks an automatic attempt —
    /// a startup reclaim or auto-rejoin — that ends silently instead of
    /// raising a notice and yields to a `create_room`/`begin_join`.
    ///
    /// The returned [`RoomAction::RetargetHost`] points the host link at
    /// the first target; the engine pins `cert_fp` for the dial exactly
    /// as it does on the succession walk.
    pub fn begin_saved_join(&mut self, room: &SavedRoom, quiet: bool) -> Vec<RoomAction> {
        let mut actions = self.cancel_quiet_join();
        if self.state != RoomState::Idle {
            return actions;
        }
        let mut known: Vec<JoinTarget> = Vec::new();
        let mut push = |device: DeviceId, cert_fp: CertFingerprint, addrs: &[SocketAddr]| {
            if known.len() > MAX_SUCCESSION_CANDIDATES
                || device == self.me.id
                || known.iter().any(|t| t.device == device)
            {
                return;
            }
            known.push(JoinTarget {
                device,
                cert_fp,
                addrs: cap_addrs(addrs, MAX_SAVED_ADDRS),
            });
        };
        push(room.host_device_id, room.host_cert_fp, &room.last_addrs);
        for host in &room.fallback_hosts {
            push(host.device_id, host.cert_fp, &host.last_addrs);
        }
        let Some(first) = known.first().cloned() else {
            // Nobody to dial: a self-marker with no fallbacks, or a
            // saved room reduced to this device alone.
            return actions;
        };
        self.state = RoomState::Joining;
        self.expected_room = room.room_id;
        self.join_walk = Some(JoinWalk {
            known,
            tried: BTreeSet::new(),
            hops: 0,
            quiet,
        });
        actions.extend(self.join_retarget(first));
        actions
    }

    /// A quiet reclaim attempt still running is cancelled silently —
    /// `create_room`/`begin_join` while it runs go ahead (ADR 0009 §1.9).
    /// The host link it was using is closed.
    fn cancel_quiet_join(&mut self) -> Vec<RoomAction> {
        if self.state != RoomState::Joining || !self.join_walk.as_ref().is_some_and(|w| w.quiet) {
            return Vec::new();
        }
        let host = self.host;
        self.reset();
        host.map_or_else(Vec::new, |peer| vec![RoomAction::DisconnectPeer { peer }])
    }

    /// Whether the current `Joining` state is a quiet saved-room walk —
    /// the engine uses it to stop its reclaim attempt bookkeeping.
    pub fn quiet_join_active(&self) -> bool {
        self.state == RoomState::Joining && self.join_walk.as_ref().is_some_and(|w| w.quiet)
    }

    /// The room a saved-room join walk is dialling into; `None` when no
    /// walk runs. The engine matches live adverts against it.
    pub fn saved_join_room(&self) -> Option<RoomId> {
        (self.state == RoomState::Joining && self.join_walk.is_some()).then_some(self.expected_room)
    }

    /// A live advert for the room being joined refreshed one target's
    /// addresses (ADR 0009 §1.9): the advert names the host only by
    /// fingerprint prefix, so it can update a target the saved room
    /// already proved, never add one. A target already tried gets
    /// another chance — its saved addresses may simply have been stale.
    pub fn refresh_join_addrs(
        &mut self,
        host_fp_prefix: &str,
        addrs: &[SocketAddr],
    ) -> Vec<RoomAction> {
        let fresh = cap_addrs(addrs, MAX_SAVED_ADDRS);
        if fresh.is_empty() {
            return Vec::new();
        }
        let Some(walk) = &mut self.join_walk else {
            return Vec::new();
        };
        let Some(index) = walk
            .known
            .iter()
            .position(|t| t.cert_fp.prefix_hex() == host_fp_prefix)
        else {
            return Vec::new();
        };
        if walk.known[index].addrs == fresh {
            return Vec::new();
        }
        walk.known[index].addrs = fresh;
        let target = walk.known[index].clone();
        if target.device != self.me.id {
            walk.tried.remove(&target.device);
        }
        if self.host != Some(target.device) {
            return Vec::new();
        }
        self.host_addrs = cap_addrs(&target.addrs, MAX_MEMBER_ADDRS);
        vec![RoomAction::RetargetHost {
            host: target.device,
            cert_fp: target.cert_fp,
            addrs: self.host_addrs.clone(),
        }]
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
        if peer != self.me.id && self.has_room {
            self.peer_caps.insert(peer, caps);
            // Applied to the roster when the peer's JoinRequest is
            // accepted. Recorded outside the Hosting arm too: a member
            // may knock while the future successor is still
            // Reconnecting and promote on that knock.
            self.peer_addrs
                .insert(peer, cap_addrs(&addrs, MAX_MEMBER_ADDRS));
        }
        match self.state {
            RoomState::Hosting if peer != self.me.id => {
                // A probe link came up: ask the target to take this
                // device in (ADR 0009 §1.8). If it hosts the room the
                // `Approved` steps this host down into it; any other
                // answer — denial, `HostIs`, silence — is ignored and
                // the next probe interval tries again.
                if self.is_probe_target(peer) {
                    vec![RoomAction::SendControl {
                        to: peer,
                        msg: ControlMessage::JoinRequest {
                            room_id: self.room_id,
                            device: self.me.clone(),
                        },
                    }]
                } else {
                    Vec::new()
                }
            }
            RoomState::Joining | RoomState::Reconnecting if self.host == Some(peer) => {
                self.host_addrs = cap_addrs(&addrs, MAX_MEMBER_ADDRS);
                self.host_link_up = true;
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
            // Not hosting: a roster member that lost its host may knock
            // here (ADR 0009 §1.6.5). So may the lost host itself, when
            // it was started again after a crash: whoever knocks does not
            // host, so waiting for it is over. A knock from any other
            // target of ours means both sides are looking for a host.
            _ if matches!(msg, ControlMessage::JoinRequest { .. }) => {
                let lost_host = self.state == RoomState::Reconnecting
                    && self
                        .walk
                        .as_ref()
                        .is_some_and(|w| w.origin == from && w.graceful.is_none());
                if lost_host {
                    self.host_link_up = false;
                }
                if self.host == Some(from) && !lost_host {
                    Vec::new()
                } else {
                    self.member_join_request(from, msg)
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

    /// Leaves the room. A member just drops off; a host hands the room
    /// over to the next-ranked migration member (ADR 0009 §1.11): every
    /// online migration member gets `HostHandover` naming the successor,
    /// every other member `RoomClosed`, pending joins are denied, and the
    /// device goes `Idle` with its reclaim marker kept. With no migration
    /// member in the roster the room cannot survive — the host leaves
    /// exactly as [`RoomMachine::close_room`] does and the marker is
    /// cleared. No-op when `Idle`.
    pub fn leave_room(&mut self) -> Vec<RoomAction> {
        self.leave(false)
    }

    /// The same because this program ends. The next one goes back into the
    /// room (ADR 0025), so every marker is kept.
    pub fn leave_for_now(&mut self) -> Vec<RoomAction> {
        self.leave(true)
    }

    fn leave(&mut self, comes_back: bool) -> Vec<RoomAction> {
        let mut actions = Vec::new();
        match self.state {
            RoomState::Idle => return actions,
            RoomState::Hosting => {
                self.refresh_succession();
                let successor = self.succession.as_ref().and_then(|record| {
                    next_host(record, &self.roster, &BTreeSet::from([self.me.id]))
                });
                // The room outlives this host only if a migration member
                // can still take over — an offline one may yet promote
                // via the crash path. Otherwise the marker is cleared:
                // the room ended, nothing can be reclaimed (§1.9).
                let survives = self
                    .succession
                    .as_ref()
                    .is_some_and(|r| !r.candidates.is_empty());
                for member in self.roster.iter().filter(|m| !m.is_host && m.online) {
                    let msg = match successor {
                        Some(successor)
                            if self
                                .peer_caps
                                .get(&member.device_id)
                                .is_some_and(|c| c.contains(Capabilities::MIGRATION)) =>
                        {
                            ControlMessage::HostHandover {
                                successor,
                                revision: self.revision,
                            }
                        }
                        _ => ControlMessage::RoomClosed,
                    };
                    actions.push(RoomAction::SendControl {
                        to: member.device_id,
                        msg,
                    });
                    actions.push(RoomAction::DisconnectPeer {
                        peer: member.device_id,
                    });
                }
                for request in &self.pending {
                    actions.extend(deny(request.device_id, WireErrorCode::RoomClosedByHost));
                }
                actions.push(RoomAction::StopAdvertising);
                if !survives && !comes_back {
                    actions.push(RoomAction::ForgetSavedRoom {
                        room_id: self.room_id,
                    });
                }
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
        if !comes_back {
            actions.extend(self.stay_away());
        }
        self.reset();
        actions
    }

    /// Nothing goes back by itself into the room this device is in, or was
    /// about to join (ADR 0025).
    fn stay_away(&self) -> Option<RoomAction> {
        let room_id = if self.has_room {
            self.room_id
        } else {
            self.expected_room
        };
        (room_id != ANY_ROOM).then_some(RoomAction::StayAway { room_id })
    }

    /// Closes the hosted room for everyone (ADR 0009 §1.11 — the
    /// pre-migration `leave_room` host behaviour): every member gets
    /// `RoomClosed` and goes `Idle` without walking the fallbacks,
    /// pending joins are denied, and the reclaim marker is cleared.
    /// No-op unless `Hosting`.
    pub fn close_room(&mut self) -> Vec<RoomAction> {
        if self.state != RoomState::Hosting {
            return Vec::new();
        }
        let mut actions = Vec::new();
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
        actions.push(RoomAction::ForgetSavedRoom {
            room_id: self.room_id,
        });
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
                let now = self.clock.now_ms();
                self.state = RoomState::Reconnecting;
                self.since_ms = now;
                self.host_link_up = false;
                // A host that left a record gets a grace period, then the
                // member walks the candidates (ADR 0009 §1.6). Without a
                // record the plain 30 s redial path runs.
                if self.succession.is_some() {
                    self.walk = Some(Walk {
                        origin: peer,
                        tried: BTreeSet::from([peer]),
                        hops: 0,
                        deadline_ms: now + SUCCESSION_GRACE_MS,
                        graceful: None,
                    });
                }
                vec![RoomAction::EmitNotice(Notice::ConnectionLostReconnecting)]
            }
            // While walking, a dropped link to the current target ends
            // its window early; any other peer's link is irrelevant.
            RoomState::Reconnecting if self.walk.is_some() && self.host == Some(peer) => {
                self.host_link_up = false;
                // A link to the named successor dropping means "not
                // promoted yet", not a failure (ADR 0009 §1.11): it is
                // not counted tried and the next tick re-dials it while
                // the window runs.
                if self.walk.as_ref().is_some_and(|w| w.graceful == Some(peer)) {
                    return Vec::new();
                }
                if let Some(walk) = &mut self.walk
                    && walk.tried.insert(peer)
                {
                    return self.walk_step();
                }
                Vec::new()
            }
            // The saved-room join's current target dropped its link: a
            // dead end; the walk moves to the next fallback. A past
            // target's stale link — targets disconnect after refusing —
            // is filtered by the `host != peer` guard above (§1.9).
            RoomState::Joining if self.join_walk.is_some() => {
                self.join_target_failed(peer, Notice::DisconnectedTimeout)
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
            // A saved-room join target gets one candidate window to
            // answer before the walk moves on (ADR 0009 §1.9).
            RoomState::Joining if self.join_walk.is_some() => {
                if elapsed >= CANDIDATE_WINDOW_MS {
                    match self.host {
                        Some(target) => self.join_target_failed(target, Notice::JoinTimedOut),
                        None => self.join_step(Notice::JoinTimedOut),
                    }
                } else {
                    Vec::new()
                }
            }
            RoomState::Joining if elapsed >= JOIN_APPROVAL_TIMEOUT_MS => {
                self.fail(Notice::JoinTimedOut, true)
            }
            RoomState::Reconnecting => {
                if let Some(walk) = &self.walk {
                    if self.clock.now_ms() >= walk.deadline_ms {
                        // The target's window — grace or candidate — ran
                        // out; it counts as tried and the walk moves on.
                        if let Some(target) = self.host {
                            self.walk_target_failed(target)
                        } else {
                            self.walk_step()
                        }
                    } else if walk.graceful.is_some()
                        && walk.graceful == self.host
                        && !self.host_link_up
                    {
                        // The named successor has not promoted yet: keep
                        // dialling it until the handover window ends
                        // (ADR 0009 §1.11). The engine's redialer does
                        // this on its own; the tick just re-points it.
                        let Some(target) = self.host else {
                            return Vec::new();
                        };
                        match self.known_device(target) {
                            Some((cert_fp, _)) => vec![RoomAction::RetargetHost {
                                host: target,
                                cert_fp,
                                addrs: self.host_addrs.clone(),
                            }],
                            None => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    }
                } else if elapsed >= RECONNECT_GIVE_UP_MS {
                    self.fail(Notice::DisconnectedTimeout, false)
                } else {
                    Vec::new()
                }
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

    /// The same, and it does not come back by itself.
    fn sent_away(&mut self, notice: Notice) -> Vec<RoomAction> {
        let stay_away = self.stay_away();
        let mut actions = self.fail(notice, true);
        actions.extend(stay_away);
        actions
    }

    /// The position of `device` in the roster.
    fn member_index(&self, device: DeviceId) -> Option<usize> {
        self.roster.iter().position(|m| m.device_id == device)
    }

    /// Certificates of every roster member but this device, plus — while
    /// hosting — the remembered devices the previous host handed on (ADR
    /// 0009 §1.10). The transport pins sessions to exactly this set.
    fn allow_fingerprints(&self) -> RoomAction {
        let mut fps: BTreeSet<CertFingerprint> = self
            .roster
            .iter()
            .filter(|m| m.device_id != self.me.id)
            .map(|m| m.cert_fp)
            .collect();
        if self.state == RoomState::Hosting {
            fps.extend(self.inherited_remembered.iter().map(|r| r.cert_fp));
        }
        RoomAction::AllowSessionFingerprints(fps)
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
        // The host chain may have changed with the roster: keep the
        // reclaim marker's `fallback_hosts` current (ADR 0009 §1.9).
        actions.push(RoomAction::SaveRoom(self.self_marker()));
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
                remembered: self.is_remembered(to),
            }),
        }];
        actions.extend(self.succession_to(to));
        actions
    }

    /// Host: rebuilds the succession record for the current roster
    /// revision. The original host carries over from the previous record;
    /// the first record names this device. The remembered set is the
    /// inherited list followed by this host's own remembered devices,
    /// capped deterministically (ADR 0009 §1.10).
    fn refresh_succession(&mut self) {
        let (original_host, original_host_addrs) = match &self.succession {
            Some(record) => (
                record.original_host.clone(),
                record.original_host_addrs.clone(),
            ),
            None => (self.me.clone(), Vec::new()),
        };
        let candidates = rank_order(&self.roster, original_host.id, &self.peer_caps);
        self.last_original_host = Some(original_host.id);
        self.succession = Some(Succession {
            revision: self.revision,
            original_host,
            original_host_addrs,
            candidates,
            remembered: cap_remembered(&self.inherited_remembered, &self.remembered),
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
    /// may be sent to a host; a probe answer is the exception (ADR 0009
    /// §1.8): `Approved` from a higher-ranked target steps this host
    /// down into it, `HostIs` redirects the probe, and a refusal is
    /// ignored until the next interval.
    fn host_message(&mut self, from: DeviceId, msg: ControlMessage) -> Vec<RoomAction> {
        match msg {
            ControlMessage::JoinRequest { room_id, device } => {
                self.host_join_request(from, room_id, device)
            }
            ControlMessage::JoinDecision(JoinDecision::Approved { room_id, .. }) => {
                // A probe answer from a higher-ranked device hosting
                // this room: step down into it.
                if room_id == self.room_id && self.is_probe_target(from) {
                    self.step_down(from)
                } else {
                    Vec::new()
                }
            }
            ControlMessage::HostIs { room_id, host } => {
                // The probe target does not host but knows who does;
                // probe that device next if it outranks this one (the
                // certificate and addrs come from the roster or the
                // record, never the message — §1.4).
                if room_id == self.room_id
                    && host != self.me.id
                    && host != from
                    && self.is_probe_target(from)
                    && self.outranks_me(host)
                    && self.known_device(host).is_some()
                {
                    self.probe_hints.insert(host);
                }
                Vec::new()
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
            ControlMessage::MemberStatus {
                device,
                sharing_paused,
            } => {
                // The state never rides the roster on the wire, so it goes
                // round as relays of this same message. The host takes it
                // only from the online member it names and answers with
                // relays to the rest.
                if device != from || device == self.me.id {
                    return Vec::new();
                }
                let Some(index) = self
                    .member_index(from)
                    .filter(|&index| self.roster[index].online)
                else {
                    return Vec::new();
                };
                if self.roster[index].sharing_paused == sharing_paused {
                    return Vec::new();
                }
                self.roster[index].sharing_paused = sharing_paused;
                self.relay_status(device, sharing_paused)
            }
            _ => Vec::new(),
        }
    }

    /// The host tells every member but `device` itself of its pause state.
    /// Only peers that advertise the STATUS capability ever hear it — a
    /// peer of an older minor could not even parse the message.
    fn relay_status(&self, device: DeviceId, sharing_paused: bool) -> Vec<RoomAction> {
        let hears = |m: &MemberInfo| {
            m.device_id != device
                && m.device_id != self.me.id
                && m.online
                && self
                    .peer_caps
                    .get(&m.device_id)
                    .is_some_and(|caps| caps.contains(Capabilities::STATUS))
        };
        self.roster
            .iter()
            .filter(|m| hears(m))
            .map(|m| RoomAction::SendControl {
                to: m.device_id,
                msg: ControlMessage::MemberStatus {
                    device,
                    sharing_paused,
                },
            })
            .collect()
    }

    /// What a member that just came online has missed: the pause state of
    /// everyone paused, said to it alone. States of members it has never
    /// heard of start unpaused in its roster, so only the paused are said.
    fn status_catchup(&self, member: DeviceId) -> Vec<RoomAction> {
        let hears = self
            .peer_caps
            .get(&member)
            .is_some_and(|caps| caps.contains(Capabilities::STATUS));
        if !hears {
            return Vec::new();
        }
        self.roster
            .iter()
            .filter(|m| m.sharing_paused && m.device_id != member)
            .map(|m| RoomAction::SendControl {
                to: member,
                msg: ControlMessage::MemberStatus {
                    device: m.device_id,
                    sharing_paused: true,
                },
            })
            .collect()
    }

    /// This device's own pause state, for the roster: the host writes it
    /// into its own entry and tells the room; a member's entry belongs to
    /// the host, so nothing is changed here — the member tells the host
    /// with a `MemberStatus`, and the relay answers.
    pub fn set_sharing_paused(&mut self, paused: bool) -> Vec<RoomAction> {
        if self.state != RoomState::Hosting {
            return Vec::new();
        }
        let Some(index) = self.member_index(self.me.id) else {
            return Vec::new();
        };
        if self.roster[index].sharing_paused == paused {
            return Vec::new();
        };
        self.roster[index].sharing_paused = paused;
        self.relay_status(self.me.id, paused)
    }

    /// Host: whether `device` is remembered — the local trust store's
    /// list or the set inherited from the previous host (ADR 0009 §1.10).
    /// Drives the `remembered` flag in `Approved`.
    fn is_remembered(&self, device: DeviceId) -> bool {
        self.remembered.contains_key(&device)
            || self.inherited_remembered.iter().any(|r| r.id == device)
    }

    /// Host: whether `device` connecting with `cert_fp` joins without a
    /// prompt. The certificate must match the remembered one — the local
    /// trust store's, or the inherited record's (§1.10).
    fn remembered_admits(&self, device: DeviceId, cert_fp: CertFingerprint) -> bool {
        self.remembered.get(&device) == Some(&cert_fp)
            || self
                .inherited_remembered
                .iter()
                .any(|r| r.id == device && r.cert_fp == cert_fp)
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
        // The original host coming back (ADR 0009 §1.9): the id and the
        // proven certificate must match the succession record's, and it
        // must speak migration — the hand-back is a `HostHandover`,
        // which a 1.1 device cannot decode. It is admitted without a
        // prompt and the room is handed straight back.
        let reclaims = self.succession.as_ref().is_some_and(|r| {
            r.original_host.id == from && r.original_host.cert_fp == device.cert_fp
        }) && self
            .peer_caps
            .get(&from)
            .is_some_and(|c| c.contains(Capabilities::MIGRATION));
        if let Some(index) = self.member_index(from) {
            if self.roster[index].cert_fp != device.cert_fp {
                return deny(from, WireErrorCode::DuplicateDevice);
            }
            let mut actions = self.host_rejoin(index);
            if reclaims {
                actions.push(RoomAction::SendLayoutCatchup { to: from });
                actions.extend(self.step_down(from));
            }
            return actions;
        }
        if self.pending.iter().any(|p| p.device_id == from) && !reclaims {
            return Vec::new();
        }
        if self.roster.len() >= MAX_ROOM_DEVICES || self.pending.len() >= MAX_ROOM_DEVICES {
            return deny(from, WireErrorCode::RoomFull);
        }
        let name = sanitize_name_or_default(&device.name, DEFAULT_DEVICE_NAME);
        // Remembered devices join without a prompt: the local trust
        // store's list plus, while hosting, the set the previous host
        // handed on (ADR 0009 §1.10). The certificate must be the
        // remembered one.
        if reclaims || self.remembered_admits(from, device.cert_fp) {
            // A prompt already sitting for the reclaimer is moot once
            // it is admitted; `answer_join` would only report it gone.
            self.pending.retain(|p| p.device_id != from);
            let mut actions = self.admit(from, device.cert_fp, name, false);
            if reclaims {
                actions.push(RoomAction::SendLayoutCatchup { to: from });
                actions.extend(self.step_down(from));
            }
            return actions;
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
        actions.extend(self.status_catchup(device));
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
            self.remembered.insert(device, cert_fp);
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
            sharing_paused: false,
        });
        disambiguate(&mut self.roster);
        self.offline_since.remove(&device);
        self.revision += 1;
        let mut actions = self.approval(device);
        actions.extend(self.roster_sync(Some(device)));
        actions.extend(self.status_catchup(device));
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
                // A walk target that refuses to host is a dead end: mark
                // it tried and move on (ADR 0009 §1.6). The named
                // successor of a graceful handover is only retried (§1.11).
                if self.walk.is_some() {
                    self.walk_answer_useless(from)
                } else if self.join_walk.is_some() {
                    self.join_target_failed(from, Notice::from_wire_error(code))
                } else {
                    self.fail(Notice::from_wire_error(code), true)
                }
            }
            ControlMessage::HostIs { room_id, host } if self.walk.is_some() => {
                self.host_is(from, room_id, host)
            }
            ControlMessage::HostIs { room_id, host } if self.join_walk.is_some() => {
                self.join_host_is(from, room_id, host)
            }
            // `revision` is carried for forward use; the checks below
            // bind the handover to the sender, the roster and the
            // current record, so a stale revision cannot misdirect.
            ControlMessage::MemberStatus {
                device,
                sharing_paused,
            } if self.state == RoomState::Joined => {
                let Some(index) = self.member_index(device) else {
                    return Vec::new();
                };
                if self.roster[index].sharing_paused != sharing_paused {
                    self.roster[index].sharing_paused = sharing_paused;
                }
                Vec::new()
            }
            ControlMessage::HostHandover { successor, .. } if self.state == RoomState::Joined => {
                self.host_handover(from, successor)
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
                    self.last_original_host = Some(record.original_host.id);
                    self.succession = Some(record);
                    // Members save `fallback_hosts` from each new record
                    // (ADR 0009 §1.9): rewrite the saved-room entry.
                    return self
                        .saved_room()
                        .map_or_else(Vec::new, |saved| vec![RoomAction::SaveRoom(saved)]);
                }
                Vec::new()
            }
            // A target of a saved-room join answering `RoomClosed` is a
            // dead end like any other refusal (ADR 0009 §1.9).
            ControlMessage::RoomClosed if self.join_walk.is_some() && waiting => {
                self.join_target_failed(from, Notice::RoomClosedByHost)
            }
            ControlMessage::MemberRemoved { device, .. }
                if device == self.me.id && self.state != RoomState::Joining =>
            {
                self.sent_away(Notice::RemovedByHost)
            }
            ControlMessage::RoomClosed => self.sent_away(Notice::RoomClosedByHost),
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
        self.saved_remembered = remembered;
        // The walk landed: decide the banner while the record that names
        // the original host is still here (ADR 0009 §1.9).
        let reclaim = self
            .succession
            .as_ref()
            .is_some_and(|r| r.original_host.id == host.device_id);
        // The saved entry is written before the record is cleared: its
        // `fallback_hosts` come from it, and clearing first would clobber
        // the on-disk chain with an empty list until the next record
        // arrives — exactly the window a crash loses the chain in.
        let saved = self.saved_room();
        self.succession = None;
        self.host_link_up = true;
        // A walk that landed under a different host is announced; landing
        // back on the lost host is just the plain reconnect it was.
        let walk = self.walk.take();
        // A saved-room walk that landed: the banner names a host that is
        // not the recorded one; a quiet attempt stays silent (§1.9).
        let join_walk = self.join_walk.take();
        let mut actions = vec![self.allow_fingerprints()];
        if let Some(saved) = saved {
            actions.push(RoomAction::SaveRoom(saved));
        }
        let walked_elsewhere = walk.is_some_and(|w| host.device_id != w.origin)
            || join_walk.as_ref().is_some_and(|w| {
                !w.quiet && w.known.first().is_some_and(|t| host.device_id != t.device)
            });
        if walked_elsewhere {
            actions.push(RoomAction::EmitNotice(if reclaim {
                Notice::HostReclaimed {
                    host_name: host.name,
                }
            } else {
                Notice::HostChanged {
                    host_name: host.name,
                }
            }));
        }
        actions
    }

    // ----- succession walk and promotion (ADR 0009 §1.6, §1.7) -----

    /// A `JoinRequest` while this device is not the host (ADR 0009
    /// §1.6.5): a room member that lost its host knocks here, or that
    /// host itself. A member that is next in line and really lost its
    /// host link promotes early
    /// and answers the request; a member holding a live link to the host
    /// names it to a migration asker; everything else is denied as before.
    fn member_join_request(&mut self, from: DeviceId, msg: ControlMessage) -> Vec<RoomAction> {
        let ControlMessage::JoinRequest { room_id, device } = msg else {
            return Vec::new();
        };
        if device.id != from || from == self.me.id {
            return Vec::new();
        }
        let known = self
            .roster
            .iter()
            .any(|m| m.device_id == from && m.cert_fp == device.cert_fp);
        if !self.has_room || !known || (room_id != self.room_id && room_id != ANY_ROOM) {
            return deny(from, WireErrorCode::RoomClosedByHost);
        }
        // Next in line with its own host link really down: promote at
        // once, then answer the request as the new host.
        if self.state == RoomState::Reconnecting
            && !self.host_link_up
            && let (Some(record), Some(walk)) = (&self.succession, &self.walk)
            && next_host(record, &self.roster, &walk.tried) == Some(self.me.id)
        {
            // Promotion forgets the lost host, which may be the one that
            // asks: what this link told about it still holds.
            let caps = self.peer_caps.get(&from).copied();
            let addrs = self.peer_addrs.get(&from).cloned();
            let mut actions = self.promote_self();
            if let Some(caps) = caps {
                self.peer_caps.insert(from, caps);
            }
            if let Some(addrs) = addrs {
                self.peer_addrs.insert(from, addrs);
            }
            actions.extend(self.host_join_request(from, room_id, device));
            return actions;
        }
        // Joined under a live host: a migration asker is told who hosts,
        // then the link closes as it would after a deny.
        if self.state == RoomState::Joined
            && self.host_link_up
            && let Some(host) = self.host
            && self
                .peer_caps
                .get(&from)
                .is_some_and(|caps| caps.contains(Capabilities::MIGRATION))
        {
            return vec![
                RoomAction::SendControl {
                    to: from,
                    msg: ControlMessage::HostIs {
                        room_id: self.room_id,
                        host,
                    },
                },
                RoomAction::DisconnectPeer { peer: from },
            ];
        }
        deny(from, WireErrorCode::RoomClosedByHost)
    }

    /// A `HostIs` hint from the walk's current target (ADR 0009 §1.6.3).
    /// The named host's certificate is looked up in the roster or the
    /// succession record, never taken from the message (§1.4).
    fn host_is(&mut self, from: DeviceId, room_id: RoomId, hinted: DeviceId) -> Vec<RoomAction> {
        let Some(walk) = &self.walk else {
            return Vec::new();
        };
        let (origin, hops_spent, dead_end, graceful) = (
            walk.origin,
            walk.hops >= MAX_HOST_IS_HOPS,
            walk.tried.contains(&hinted),
            walk.graceful.is_some(),
        );
        // The room must be the one being joined, and the hint must not
        // name this device or the sender.
        if room_id != self.expected_room || hinted == self.me.id || hinted == from {
            return self.walk_answer_useless(from);
        }
        // Checked before the hop cap on purpose: a live origin is a
        // success outcome (§1.6.3), not a spent hop.
        if hinted == origin {
            if graceful {
                // The old host provably left — it sent the handover — so
                // this is "not promoted yet" when the named successor
                // says it, and just a stale answer otherwise (§1.11).
                return self.walk_answer_useless(from);
            }
            // The old host is alive; only this member lost it. Back to
            // the plain redial path with a fresh 30 s budget (§1.6.3).
            self.walk = None;
            self.since_ms = self.clock.now_ms();
            let Some((cert_fp, addrs)) = self.known_device(hinted) else {
                // The origin is a roster member; always known.
                return Vec::new();
            };
            self.host = Some(hinted);
            self.host_addrs = cap_addrs(&addrs, MAX_MEMBER_ADDRS);
            return vec![RoomAction::RetargetHost {
                host: hinted,
                cert_fp,
                addrs: self.host_addrs.clone(),
            }];
        }
        // The hop cap is spent, or the hint points back into the dead:
        // "not hosting" counts against the sender.
        if hops_spent || dead_end {
            return self.walk_answer_useless(from);
        }
        let Some((cert_fp, addrs)) = self.known_device(hinted) else {
            return self.walk_answer_useless(from);
        };
        if let Some(walk) = &mut self.walk {
            walk.hops += 1;
        }
        self.retarget(hinted, cert_fp, addrs)
    }

    /// A `HostHandover` from the host that is leaving (ADR 0009 §1.11):
    /// the named successor promotes at once — no grace period; every
    /// other member retargets to it inside a [`CANDIDATE_WINDOW_MS`]
    /// window during which a "not promoted yet" answer is retried
    /// rather than counted. A handover naming a device that is neither
    /// a candidate, the original host nor this device is ignored (§1.4).
    fn host_handover(&mut self, from: DeviceId, successor: DeviceId) -> Vec<RoomAction> {
        let Some(record) = self.succession.clone() else {
            return Vec::new();
        };
        let named = successor == record.original_host.id || record.candidates.contains(&successor);
        if successor == from || (successor != self.me.id && !named) {
            return Vec::new();
        }
        let now = self.clock.now_ms();
        self.state = RoomState::Reconnecting;
        self.since_ms = now;
        self.host_link_up = false;
        self.walk = Some(Walk {
            origin: from,
            tried: BTreeSet::from([from]),
            hops: 0,
            deadline_ms: now + CANDIDATE_WINDOW_MS,
            graceful: Some(successor),
        });
        if successor == self.me.id {
            return self.promote_self();
        }
        match self.known_device(successor) {
            Some((cert_fp, addrs)) => self.retarget(successor, cert_fp, addrs),
            // The record is checked against the roster, so a named
            // candidate is known; the original host may have left the
            // roster. Walk on rather than stall.
            None => self.walk_step(),
        }
    }

    /// A walk target gave a dead-end answer: the named successor of a
    /// graceful handover is retried instead — "not promoted yet" is not
    /// a failure (ADR 0009 §1.11); the link it drops drives the redial.
    /// Any other answerer counts as tried and the walk moves on.
    fn walk_answer_useless(&mut self, peer: DeviceId) -> Vec<RoomAction> {
        if self.walk.as_ref().is_some_and(|w| w.graceful == Some(peer)) {
            return Vec::new();
        }
        self.walk_target_failed(peer)
    }

    /// The walk's current target `peer` answered "not hosting", dropped
    /// its link or let its window end: it joins `tried` and the walk
    /// moves on.
    fn walk_target_failed(&mut self, peer: DeviceId) -> Vec<RoomAction> {
        if let Some(walk) = &mut self.walk {
            walk.tried.insert(peer);
        }
        self.walk_step()
    }

    /// Picks the next walk target (ADR 0009 §1.6): this device promotes
    /// when it is next in line, retargets to the next candidate, or gives
    /// up when nobody is left.
    fn walk_step(&mut self) -> Vec<RoomAction> {
        if self.state != RoomState::Reconnecting || self.walk.is_none() {
            return Vec::new();
        }
        let Some(record) = self.succession.clone() else {
            return self.fail(Notice::DisconnectedTimeout, false);
        };
        loop {
            let next = {
                let Some(walk) = &mut self.walk else {
                    return Vec::new();
                };
                match next_host(&record, &self.roster, &walk.tried) {
                    Some(next) => next,
                    None => return self.fail(Notice::DisconnectedTimeout, false),
                }
            };
            if next == self.me.id {
                return self.promote_self();
            }
            if self.host == Some(next) {
                // Already knocking here; its window keeps running.
                return Vec::new();
            }
            match self.known_device(next) {
                Some((cert_fp, addrs)) => return self.retarget(next, cert_fp, addrs),
                // The record is checked against the roster, so every
                // candidate is known; skip it just in case.
                None => {
                    if let Some(walk) = &mut self.walk {
                        walk.tried.insert(next);
                    }
                }
            }
        }
    }

    /// Member: points the host link at `host` — a succession candidate
    /// or a `HostIs` hint — giving it a fresh [`CANDIDATE_WINDOW_MS`]
    /// (ADR 0009 §1.6).
    fn retarget(
        &mut self,
        host: DeviceId,
        cert_fp: CertFingerprint,
        addrs: Vec<SocketAddr>,
    ) -> Vec<RoomAction> {
        self.host = Some(host);
        self.host_addrs = cap_addrs(&addrs, MAX_MEMBER_ADDRS);
        if let Some(walk) = &mut self.walk {
            walk.deadline_ms = self.clock.now_ms() + CANDIDATE_WINDOW_MS;
        }
        vec![RoomAction::RetargetHost {
            host,
            cert_fp,
            addrs: self.host_addrs.clone(),
        }]
    }

    /// The certificate and addresses this room knows `host` by: its
    /// roster entry, or the succession record's original host (ADR 0009
    /// §1.4). Never taken from a message.
    fn known_device(&self, host: DeviceId) -> Option<(CertFingerprint, Vec<SocketAddr>)> {
        if let Some(member) = self.roster.iter().find(|m| m.device_id == host) {
            return Some((member.cert_fp, member.addrs.clone()));
        }
        let record = self.succession.as_ref()?;
        (record.original_host.id == host).then(|| {
            (
                record.original_host.cert_fp,
                record.original_host_addrs.clone(),
            )
        })
    }

    /// Whether `device` outranks this device in its own succession
    /// record (ADR 0009 §1.2): the original host always does; any other
    /// device only if it is a candidate sitting ahead of this device in
    /// the roster.
    fn outranks_me(&self, device: DeviceId) -> bool {
        let Some(record) = &self.succession else {
            return false;
        };
        if device == record.original_host.id {
            return device != self.me.id;
        }
        let (Some(me), Some(them)) = (self.member_index(self.me.id), self.member_index(device))
        else {
            return false;
        };
        them < me && record.candidates.contains(&device)
    }

    /// Whether `peer` is a device this hosting device may probe right
    /// now (ADR 0009 §1.8): it outranks this device and is not an online
    /// member of the room.
    fn is_probe_target(&self, peer: DeviceId) -> bool {
        self.probe_targets().iter().any(|t| t.device == peer)
    }

    /// Member: this device is next in line and takes over the room (ADR
    /// 0009 §1.7). The lost host is removed from the roster, every other
    /// member is marked offline with [`MEMBER_UNREACHABLE_EVICT_MS`] to
    /// rejoin, the roster revision rises by one and the succession record
    /// is rebuilt for the new reign — the original host stays the
    /// original host. The layout keeps its history; the engine persists
    /// what it already holds.
    fn promote_self(&mut self) -> Vec<RoomAction> {
        let now = self.clock.now_ms();
        let record = self.succession.clone();
        let origin = self.walk.as_ref().map(|w| w.origin);
        // A reclaim promotion (ADR 0009 §1.9): the walk's origin is the
        // acting host that just handed the room back — it stepped down
        // and rejoins at once, so it stays in the roster as an offline
        // member. On the crash and plain-leave paths the origin is gone
        // for good and comes out of the roster as before.
        let reclaim = record
            .as_ref()
            .is_some_and(|r| r.original_host.id == self.me.id);
        if let Some(origin) = origin {
            if reclaim {
                // It spoke migration to send the handover; make sure the
                // new record reaches it on rejoin even though the link
                // that carried its `Hello` may be gone.
                self.peer_caps
                    .entry(origin)
                    .or_insert(Capabilities::MIGRATION);
            } else {
                if let Some(index) = self.member_index(origin) {
                    self.roster.remove(index);
                    disambiguate(&mut self.roster);
                }
                self.peer_addrs.remove(&origin);
                self.peer_caps.remove(&origin);
            }
        }
        if let Some(record) = &record {
            // The candidates spoke migration with the old host; the
            // links they make to this device restate their capabilities.
            for candidate in &record.candidates {
                self.peer_caps
                    .entry(*candidate)
                    .or_insert(Capabilities::MIGRATION);
            }
            // The acting host inherits the original host's remembered
            // devices for this room only (§1.10): session-pinned and
            // prompt-free while hosting, dropped with the room. They are
            // kept out of `self.remembered`, which mirrors the local
            // trust store; `is_remembered`/`remembered_admits` consult
            // both.
            self.inherited_remembered = record.remembered.clone();
        }
        let hosting_again = record
            .as_ref()
            .is_some_and(|r| r.original_host.id == self.me.id);
        for member in &mut self.roster {
            if member.device_id == self.me.id {
                member.is_host = true;
                member.online = true;
                member.addrs = Vec::new();
            } else {
                member.is_host = false;
                member.online = false;
                self.offline_since.insert(member.device_id, now);
            }
        }
        self.state = RoomState::Hosting;
        self.host = None;
        self.host_addrs = Vec::new();
        self.host_link_up = false;
        self.walk = None;
        self.since_ms = now;
        self.revision += 1;
        // `roster_sync` rebuilds the record for the new reign; it reaches
        // nobody yet — every other member was just marked offline and
        // gets its copy when it rejoins.
        let mut actions = self.roster_sync(None);
        actions.push(self.allow_fingerprints());
        actions.push(self.advert());
        // Hosting again or newly hosting: write the reclaim marker (§1.9)
        // — the room this device now hosts, pointing at itself.
        actions.push(RoomAction::SaveRoom(self.self_marker()));
        actions.push(RoomAction::EmitNotice(if hosting_again {
            Notice::HostingAgain
        } else {
            Notice::NowHosting
        }));
        actions.push(RoomAction::Promoted);
        actions
    }

    /// Host: the room moves to the higher-ranked `successor` — the
    /// reverse of [`RoomMachine::promote_self`] (ADR 0009 §1.8 merge,
    /// §1.9 hand-back). Every online migration member learns where the
    /// room went (`HostHandover`), including the successor when it is a
    /// member here; members that cannot decode one are closed out as on
    /// a normal leave. Pending joins are denied and advertising stops.
    /// Then this device joins the successor as a member: the link to it
    /// usually already exists — a probe link or the reclaim join — and
    /// the member path rejoins on it.
    fn step_down(&mut self, successor: DeviceId) -> Vec<RoomAction> {
        if self.state != RoomState::Hosting || successor == self.me.id {
            return Vec::new();
        }
        let Some((cert_fp, addrs)) = self.known_device(successor) else {
            return Vec::new();
        };
        let reclaim = self
            .succession
            .as_ref()
            .is_some_and(|r| r.original_host.id == successor);
        let name = self
            .roster
            .iter()
            .find(|m| m.device_id == successor)
            .map(|m| m.name.clone())
            .or_else(|| {
                self.succession
                    .as_ref()
                    .filter(|r| r.original_host.id == successor)
                    .map(|r| r.original_host.name.clone())
            })
            .unwrap_or_default();
        let mut actions = Vec::new();
        for member in self.roster.iter().filter(|m| !m.is_host && m.online) {
            let to = member.device_id;
            let migration = self
                .peer_caps
                .get(&to)
                .is_some_and(|c| c.contains(Capabilities::MIGRATION));
            if to == successor {
                // The successor needs no retarget — it already hosts —
                // only the hand-over that promotes it, which a 1.1
                // successor cannot use anyway. Its link stays: it is
                // this device's new host link.
                if migration {
                    actions.push(RoomAction::SendControl {
                        to,
                        msg: ControlMessage::HostHandover {
                            successor,
                            revision: self.revision,
                        },
                    });
                }
                continue;
            }
            actions.push(RoomAction::SendControl {
                to,
                msg: if migration {
                    ControlMessage::HostHandover {
                        successor,
                        revision: self.revision,
                    }
                } else {
                    ControlMessage::RoomClosed
                },
            });
            actions.push(RoomAction::DisconnectPeer { peer: to });
        }
        for request in std::mem::take(&mut self.pending) {
            actions.extend(deny(request.device_id, WireErrorCode::RoomClosedByHost));
        }
        actions.push(RoomAction::StopAdvertising);
        // The inherited remembered set exists only while hosting (§1.10).
        self.inherited_remembered.clear();
        self.probe_hints.clear();
        self.offline_since.clear();
        self.state = RoomState::Reconnecting;
        self.host = None;
        self.host_addrs = Vec::new();
        self.host_link_up = false;
        // Seed the walk so a successor that dies before its second
        // `Approved` is walked past, not waited out for 30 s: `origin`
        // names the promised host so `member_approved` does not repeat
        // the banner `step_down` just emitted, `graceful` makes a
        // dropped link a retry-until-window rather than an instant miss.
        self.walk = Some(Walk {
            origin: successor,
            tried: BTreeSet::from([successor]),
            hops: 0,
            deadline_ms: self.clock.now_ms() + CANDIDATE_WINDOW_MS,
            graceful: Some(successor),
        });
        self.expected_room = self.room_id;
        self.since_ms = self.clock.now_ms();
        // Re-pin for the member role now, not only when the successor's
        // `Approved` lands: the inherited certs stop being valid the
        // moment this device stops hosting.
        actions.push(self.allow_fingerprints());
        // The step-down answers "who hosts now" for this device's user,
        // as the members' own banner does for them.
        actions.push(RoomAction::EmitNotice(if reclaim {
            Notice::HostReclaimed { host_name: name }
        } else {
            Notice::HostChanged { host_name: name }
        }));
        actions.extend(self.retarget(successor, cert_fp, addrs));
        actions
    }

    /// The saved-room entry this device writes for the room it hosts —
    /// the reclaim marker (ADR 0009 §1.9). The engine fills in the bound
    /// address.
    /// T4 note: this marker shows up in `saved_rooms`, so
    /// `resolve_target(Saved)` must skip entries with
    /// `host_device_id == me` (a manual click should drive a reclaim
    /// through the fallback hosts, not a join denied as a self-link),
    /// and `startup_reclaim` decides who may act on it — the marker only
    /// means "I was hosting".
    fn self_marker(&self) -> SavedRoom {
        SavedRoom {
            room_id: self.room_id,
            room_name: self.room_name.clone(),
            host_device_id: self.me.id,
            host_cert_fp: self.me.cert_fp,
            host_name: self.me.name.clone(),
            last_addrs: Vec::new(),
            auto_rejoin: true,
            fallback_hosts: self.fallback_hosts(),
            made_here: self.succession.is_none() || self.has_made_it(),
        }
    }

    /// This device has made the room, whoever hosts it now.
    fn has_made_it(&self) -> bool {
        let record = self.succession.as_ref();
        record.is_some_and(|record| record.original_host.id == self.me.id)
    }

    /// The saved-room entry this room is worth: the recorded host plus
    /// its host chain (ADR 0009 §1.9). `None` outside a member's room.
    fn saved_room(&self) -> Option<SavedRoom> {
        let host_id = self.host?;
        let host = self.roster.iter().find(|m| m.device_id == host_id)?;
        Some(SavedRoom {
            room_id: self.room_id,
            room_name: self.room_name.clone(),
            host_device_id: host.device_id,
            host_cert_fp: host.cert_fp,
            host_name: host.name.clone(),
            last_addrs: cap_addrs(&host.addrs, MAX_SAVED_ADDRS),
            auto_rejoin: self.saved_remembered,
            fallback_hosts: self.fallback_hosts(),
            made_here: self.has_made_it(),
        })
    }

    /// The room's host chain after the current host, for the saved-room
    /// entry (ADR 0009 §1.9): the original host first — it outranks every
    /// successor — then the record's other candidates in rank order. This
    /// device and the recorded host are never listed.
    fn fallback_hosts(&self) -> Vec<SavedHost> {
        let Some(record) = &self.succession else {
            return Vec::new();
        };
        let primary = self.host.unwrap_or(self.me.id);
        let mut fallbacks: Vec<SavedHost> = Vec::new();
        let mut push = |device: DeviceId| {
            if fallbacks.len() >= MAX_SUCCESSION_CANDIDATES
                || device == self.me.id
                || device == primary
                || fallbacks.iter().any(|f| f.device_id == device)
            {
                return;
            }
            if let Some((cert_fp, name, addrs)) = self.known_named(device) {
                fallbacks.push(SavedHost {
                    device_id: device,
                    cert_fp,
                    name,
                    last_addrs: cap_addrs(&addrs, MAX_SAVED_ADDRS),
                });
            }
        };
        push(record.original_host.id);
        for &candidate in &record.candidates {
            push(candidate);
        }
        fallbacks
    }

    /// The certificate, name and addresses this room knows `device` by:
    /// its roster entry, or the succession record's original host (ADR
    /// 0009 §1.4). Never taken from a message.
    fn known_named(&self, device: DeviceId) -> Option<(CertFingerprint, String, Vec<SocketAddr>)> {
        if let Some(member) = self.roster.iter().find(|m| m.device_id == device) {
            return Some((member.cert_fp, member.name.clone(), member.addrs.clone()));
        }
        let record = self.succession.as_ref()?;
        (record.original_host.id == device).then(|| {
            (
                record.original_host.cert_fp,
                record.original_host.name.clone(),
                record.original_host_addrs.clone(),
            )
        })
    }

    // ----- saved-room join walk (ADR 0009 §1.9) -----

    /// Member: `peer` — the saved-room join's current target — refused,
    /// dropped its link or let its window end: it joins `tried` and the
    /// walk moves on to the next fallback.
    fn join_target_failed(&mut self, peer: DeviceId, notice: Notice) -> Vec<RoomAction> {
        if let Some(walk) = &mut self.join_walk {
            walk.tried.insert(peer);
        }
        self.join_step(notice)
    }

    /// Picks the next join target, skipping every tried device, or ends
    /// the join when the list ran out.
    fn join_step(&mut self, notice: Notice) -> Vec<RoomAction> {
        let next = self.join_walk.as_ref().and_then(|w| {
            w.known
                .iter()
                .find(|t| !w.tried.contains(&t.device))
                .cloned()
        });
        match next {
            Some(target) => self.join_retarget(target),
            None => self.join_fail(notice),
        }
    }

    /// Member: points the host link at the next join target with a fresh
    /// [`CANDIDATE_WINDOW_MS`] (ADR 0009 §1.9).
    fn join_retarget(&mut self, target: JoinTarget) -> Vec<RoomAction> {
        self.host = Some(target.device);
        self.host_addrs = cap_addrs(&target.addrs, MAX_MEMBER_ADDRS);
        self.since_ms = self.clock.now_ms();
        if let Some(walk) = &mut self.join_walk {
            walk.tried.insert(target.device);
        }
        vec![RoomAction::RetargetHost {
            host: target.device,
            cert_fp: target.cert_fp,
            addrs: self.host_addrs.clone(),
        }]
    }

    /// A `HostIs` hint from the join's current target (ADR 0009 §1.9 —
    /// the same checks as the succession walk's, §1.4): the named host's
    /// certificate is looked up in the saved room's own targets, never
    /// taken from the message.
    fn join_host_is(
        &mut self,
        from: DeviceId,
        room_id: RoomId,
        hinted: DeviceId,
    ) -> Vec<RoomAction> {
        let Some(walk) = &self.join_walk else {
            return Vec::new();
        };
        let (hops_spent, dead_end) = (walk.hops >= MAX_HOST_IS_HOPS, walk.tried.contains(&hinted));
        // The room must be the one being joined, and the hint must not
        // name this device, the sender, or a known dead end.
        if room_id != self.expected_room
            || hinted == self.me.id
            || hinted == from
            || hops_spent
            || dead_end
        {
            return self.join_target_failed(from, Notice::RoomClosedByHost);
        }
        let Some(target) = walk.known.iter().find(|t| t.device == hinted).cloned() else {
            return self.join_target_failed(from, Notice::RoomClosedByHost);
        };
        if let Some(walk) = &mut self.join_walk {
            walk.hops += 1;
        }
        self.join_retarget(target)
    }

    /// The saved-room join found no host: a quiet attempt ends silently,
    /// a manual join tells the user (ADR 0009 §1.9).
    fn join_fail(&mut self, notice: Notice) -> Vec<RoomAction> {
        if self.join_walk.as_ref().is_some_and(|w| w.quiet) {
            let host = self.host;
            self.reset();
            return host.map_or_else(Vec::new, |peer| vec![RoomAction::DisconnectPeer { peer }]);
        }
        self.fail(notice, true)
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
                sharing_paused: self
                    .roster
                    .iter()
                    .find(|m| m.device_id == id)
                    .is_some_and(|m| m.sharing_paused),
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
        /// Redialer targets the machines asked for, delivered by `pump`
        /// when the link is up — a dead or cut candidate never connects.
        dials: VecDeque<(DeviceId, DeviceId)>,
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
                dials: VecDeque::new(),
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
                    // `obs.saved` models the engine's list: one entry
                    // per room id, newest last.
                    RoomAction::SaveRoom(s) => {
                        obs.saved.retain(|r| r.room_id != s.room_id);
                        obs.saved.push(s);
                    }
                    RoomAction::StayAway { .. } => {}
                    RoomAction::ForgetSavedRoom { room_id } => {
                        obs.saved.retain(|r| r.room_id != room_id);
                    }
                    RoomAction::AllowSessionFingerprints(f) => obs.allowed = Some(f),
                    RoomAction::StartAdvertising(a) => obs.advert = Some(a),
                    RoomAction::StopAdvertising => obs.advert = None,
                    RoomAction::Promoted => {}
                    // An engine-side effect; `obs.log` already records it.
                    RoomAction::SendLayoutCatchup { .. } => {}
                    RoomAction::RetargetHost { host, .. } => self.dials.push_back((id, host)),
                }
            }
        }

        /// Delivers queued packets, then closes requested connections
        /// (a transport flushes before it closes), then answers the
        /// redialers' dials where the link is up.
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
                } else if let Some((a, b)) = self.dials.pop_front() {
                    self.connect(a, b);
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
            vec![
                RoomAction::StartAdvertising(RoomAdvert {
                    room_id,
                    room_name: "Living room".into(),
                    member_count: 1,
                    port: PORT,
                }),
                // The host writes its own reclaim marker (§1.9).
                RoomAction::SaveRoom(SavedRoom {
                    room_id,
                    room_name: "Living room".into(),
                    host_device_id: host,
                    host_cert_fp: fp(1),
                    host_name: "Host".into(),
                    last_addrs: vec![],
                    auto_rejoin: true,
                    fallback_hosts: vec![],
                    made_here: true,
                }),
            ]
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
                sharing_paused: false,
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
                    made_here: false,
                    // No migration speakers here: the record has no
                    // candidates, so the chain has no fallbacks.
                    fallback_hosts: vec![],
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

    /// Members of a host that does not speak migration hold no record,
    /// so a dropped host keeps the phase-1 path: `Reconnecting`, a 30 s
    /// redial, then `Idle` (ADR 0009 §1.6).
    #[test]
    fn member_without_record_keeps_phase1_behaviour() {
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
        h.mm(host).set_remembered(BTreeMap::from([(a, fp(2))]));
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
        // An accepted record rewrites the saved room's fallback hosts
        // (§1.9): every candidate but this device, after the recorded
        // host.
        assert_eq!(
            h.mm(a).on_control_message(host, fresh),
            vec![RoomAction::SaveRoom(SavedRoom {
                room_id: h.m(a).room_id().unwrap(),
                room_name: "Room".into(),
                host_device_id: host,
                host_cert_fp: fp(1),
                host_name: "Host".into(),
                last_addrs: vec![addr(1, 1)],
                auto_rejoin: false,
                made_here: false,
                fallback_hosts: vec![SavedHost {
                    device_id: ms[1],
                    cert_fp: fp(3),
                    name: "PC-3".into(),
                    last_addrs: vec![addr(3, 1)],
                }],
            })]
        );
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
        // speak migration) and replaces the record — the saved room's
        // fallback hosts follow it (§1.9).
        let msg = succession_msg(&h, a, |w| w.candidates = vec![a, c]);
        assert_eq!(
            h.mm(a).on_control_message(host, msg),
            vec![RoomAction::SaveRoom(SavedRoom {
                room_id: h.m(a).room_id().unwrap(),
                room_name: "Room".into(),
                host_device_id: host,
                host_cert_fp: fp(1),
                host_name: "Host".into(),
                last_addrs: vec![addr(1, 1)],
                auto_rejoin: false,
                made_here: false,
                fallback_hosts: vec![SavedHost {
                    device_id: c,
                    cert_fp: fp(4),
                    name: "PC-4".into(),
                    last_addrs: vec![addr(4, 1)],
                }],
            })]
        );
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
        // A HostHandover naming a non-candidate and a HostIs outside a
        // walk change nothing either; valid ones act (HM-T3 tests).
        let handover = ControlMessage::HostHandover {
            successor: id(9),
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

        // A member out of reach for 30 s is evicted — and under host
        // migration a partitioned member promotes itself meanwhile: it
        // is next in line with its host link down (ADR 0009; merging the
        // two rooms is HM-T4 work). It leaves its own room to rejoin.
        h.partition(b);
        h.advance(MEMBER_UNREACHABLE_EVICT_MS);
        assert_eq!(h.state(b), RoomState::Hosting);
        agree(&h, &[host, c, a]);
        h.net.heal_partition(b);
        h.call(b, RoomMachine::leave_room);
        h.join_approved(b, host);
        agree(&h, &[host, c, a, b]);
    }

    // ----- crash succession (host migration, HM-T2; ADR 0009 §1.6) -----

    /// The `RetargetHost` targets `on` asked for, in order.
    fn retargets(h: &Harness, on: DeviceId) -> Vec<DeviceId> {
        h.obs(on)
            .log
            .iter()
            .filter_map(|a| match a {
                RoomAction::RetargetHost { host, .. } => Some(*host),
                _ => None,
            })
            .collect()
    }

    /// A `JoinRequest` as `n` would send it to the room's host.
    fn join_request(n: u8, room_id: RoomId) -> ControlMessage {
        ControlMessage::JoinRequest {
            room_id,
            device: dev(n, &format!("PC-{n}")),
        }
    }

    #[test]
    fn host_crash_first_candidate_promotes_after_grace() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        h.kill(host);
        // Inside the grace window nobody acts.
        h.advance(SUCCESSION_GRACE_MS - 1);
        assert_eq!(h.state(b), RoomState::Reconnecting);
        assert!(!h.logged(b, &RoomAction::Promoted));

        h.advance(1);
        assert_eq!(h.state(b), RoomState::Hosting);
        assert!(h.logged(b, &RoomAction::Promoted));
        assert!(h.obs(b).notices.contains(&Notice::NowHosting));
        assert_eq!(h.obs(b).advert.as_ref().unwrap().member_count, 2);
        // The lost host is out of the roster; b heads it.
        assert_eq!(h.ids(b), vec![b, c]);
        assert!(h.member(b, b).is_host);
        // The new record keeps the same original host; c is the only
        // candidate now.
        let record = h.m(b).succession().unwrap();
        assert_eq!(record.original_host.id, host);
        assert_eq!(record.candidates, vec![c]);
    }

    #[test]
    fn host_crash_other_members_retarget_and_rejoin_successor() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        h.kill(host);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(b), RoomState::Hosting);

        // c walked to the first candidate — roster cert and addrs —
        // and its knock was answered as a rejoin.
        assert!(h.logged(
            c,
            &RoomAction::RetargetHost {
                host: b,
                cert_fp: fp(2),
                addrs: vec![addr(2, 1)],
            }
        ));
        assert_eq!(h.state(c), RoomState::Joined);
        assert_eq!(h.ids(c), vec![b, c]);
        assert!(h.member(c, b).is_host);
        assert_eq!(
            h.obs(c).notices.last(),
            Some(&Notice::HostChanged {
                host_name: "PC-2".into()
            })
        );
        // The saved room points at the successor now.
        assert_eq!(h.obs(c).saved.last().unwrap().host_device_id, b);
        // c got the successor's record: it keeps walking if b dies.
        assert_eq!(record_of(&h, c).unwrap().0, vec![c]);
        assert!(h.sent(b, c).iter().any(is_migration_variant));
    }

    #[test]
    fn host_back_within_grace_cancels_succession() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let a = ms[0];
        h.cut(a, host);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        h.advance(SUCCESSION_GRACE_MS - 1);
        h.reconnect(a, host);
        assert_eq!(h.state(a), RoomState::Joined);
        // Past the grace end nothing promotes and nothing retargets:
        // the walk died with the approval.
        h.advance(SUCCESSION_GRACE_MS * 2);
        assert_eq!(h.state(a), RoomState::Joined);
        assert!(!h.logged(a, &RoomAction::Promoted));
        assert!(retargets(&h, a).is_empty());
        assert!(
            !h.obs(a)
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostChanged { .. } | Notice::NowHosting)),
            "{:?}",
            h.obs(a).notices
        );
    }

    #[test]
    fn two_device_room_lone_member_becomes_host() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let a = ms[0];
        h.kill(host);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(a), RoomState::Hosting);
        assert_eq!(h.ids(a), vec![a]);
        assert!(h.obs(a).notices.contains(&Notice::NowHosting));
        assert_eq!(h.obs(a).advert.as_ref().unwrap().member_count, 1);
        assert!(h.m(a).succession().unwrap().candidates.is_empty());
        // The join-time save is replaced by the new host's own marker.
        assert_eq!(h.obs(a).saved.len(), 1);
        assert_eq!(h.obs(a).saved[0].host_device_id, a);
    }

    #[test]
    fn unreachable_candidate_skipped_after_window() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (b, c, a) = (ms[0], ms[1], ms[2]);
        h.kill(host);
        h.kill(b);
        h.advance(SUCCESSION_GRACE_MS);
        // a knocks at the dead first candidate; the window holds.
        assert!(h.logged(
            a,
            &RoomAction::RetargetHost {
                host: b,
                cert_fp: fp(2),
                addrs: vec![addr(2, 1)],
            }
        ));
        h.advance(CANDIDATE_WINDOW_MS - 1);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert_eq!(retargets(&h, a), vec![b]);
        // The window ends: b is tried and the walk moves to c — which
        // promoted itself in the meantime and lets a back in.
        h.advance(1);
        assert_eq!(h.state(c), RoomState::Hosting);
        assert_eq!(h.state(a), RoomState::Joined);
        assert_eq!(retargets(&h, a), vec![b, c]);
        assert!(h.member(a, c).is_host);
    }

    #[test]
    fn last_ranked_member_promotes_after_all_candidates_dead() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING; 4]);
        let (m1, m2, m3, a) = (ms[0], ms[1], ms[2], ms[3]);
        h.kill(host);
        for &m in &[m1, m2, m3] {
            h.kill(m);
        }
        h.advance(SUCCESSION_GRACE_MS);
        // Each dead candidate holds exactly its own window: the give-up
        // clock is per walk target, never across the walk.
        for (i, target) in [m1, m2, m3].iter().enumerate() {
            let n = (i + 2) as u8;
            assert_eq!(h.state(a), RoomState::Reconnecting);
            assert!(h.logged(
                a,
                &RoomAction::RetargetHost {
                    host: *target,
                    cert_fp: fp(n),
                    addrs: vec![addr(n, 1)],
                }
            ));
            h.advance(CANDIDATE_WINDOW_MS - 1);
            assert_eq!(h.state(a), RoomState::Reconnecting);
            h.advance(1);
        }
        // 26 s after the loss in pure time (the plan's 31 s adds 5 s of
        // QUIC idle detection the harness does not model) — and never
        // an `Idle` on the way.
        assert_eq!(h.state(a), RoomState::Hosting);
        assert!(h.obs(a).notices.contains(&Notice::NowHosting));
        assert!(!h.obs(a).notices.contains(&Notice::DisconnectedTimeout));
        // The dead members keep their slots, offline, for 30 s.
        assert_eq!(h.ids(a), vec![m1, m2, m3, a]);
        assert!(h.member(a, a).is_host);
    }

    #[test]
    fn candidate_promotes_early_only_when_own_host_link_down() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (b, _x, a) = (ms[0], ms[1], ms[2]);
        h.kill(host);
        // a's grace ends and it knocks on b — still inside b's grace
        // window, as when b's clock runs a little behind. b is next in
        // line and its host link is down, so it promotes at once and
        // answers the request as the new host.
        assert_eq!(h.state(b), RoomState::Reconnecting);
        h.call(a, RoomMachine::walk_step);
        assert_eq!(h.state(b), RoomState::Hosting);
        assert!(h.logged(b, &RoomAction::Promoted));
        assert_eq!(h.state(a), RoomState::Joined);
        assert!(h.sent(b, a).iter().any(|m| matches!(
            m,
            ControlMessage::JoinDecision(JoinDecision::Approved { .. })
        )));
    }

    #[test]
    fn candidate_with_live_host_link_never_promotes_early() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (b, _x, a) = (ms[0], ms[1], ms[2]);
        let room_id = h.m(host).room_id().unwrap();
        h.cut(b, host);
        assert_eq!(h.state(b), RoomState::Reconnecting);
        assert!(h.connect(a, b));
        // The engine reports b's host link back up (a reconnected link
        // still waiting for its approval): b must not promote — it
        // cannot vouch for the old host, so it denies.
        h.mm(b).set_host_link_up(true);
        h.call(b, |m| m.on_control_message(a, join_request(4, room_id)));
        assert_eq!(h.state(b), RoomState::Reconnecting);
        assert!(!h.logged(b, &RoomAction::Promoted));
        assert_eq!(
            h.sent(b, a).last(),
            Some(&denied(WireErrorCode::RoomClosedByHost))
        );
    }

    #[test]
    fn member_retargets_to_host_named_by_host_is() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (b, x, a) = (ms[0], ms[1], ms[2]);
        let room_id = h.m(host).room_id().unwrap();
        h.kill(host);
        h.kill(b);
        h.kill(x);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(retargets(&h, a), vec![b]);
        // b's answer names another member: a follows the hint, taking
        // the certificate and addresses from its roster — never from
        // the message (§1.4).
        h.call(a, |m| {
            m.on_control_message(b, ControlMessage::HostIs { room_id, host: x })
        });
        assert_eq!(retargets(&h, a), vec![b, x]);
        assert!(h.logged(
            a,
            &RoomAction::RetargetHost {
                host: x,
                cert_fp: fp(3),
                addrs: vec![addr(3, 1)],
            }
        ));
        // The redirect spent no candidate budget — b was never marked
        // tried, it only hinted. Once x's window ends a knocks at b
        // again, and only when that window too ends does a promote.
        h.advance(CANDIDATE_WINDOW_MS);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert_eq!(retargets(&h, a), vec![b, x, b]);
        h.advance(CANDIDATE_WINDOW_MS);
        assert_eq!(h.state(a), RoomState::Hosting);
    }

    #[test]
    fn host_is_naming_old_host_returns_to_redial_with_fresh_budget() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, a) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        // Only a loses the host; b stays in the room.
        h.cut(a, host);
        h.advance(SUCCESSION_GRACE_MS);
        // a knocked at the first candidate; b still holds a live host
        // link and named the old host, sending a back to it.
        assert_eq!(retargets(&h, a), vec![b, host]);
        assert!(h.sent(b, a).iter().any(|m| matches!(
            m,
            ControlMessage::HostIs { room_id: r, host: h }
                if *r == room_id && *h == host
        )));
        // a is back on the plain redial path — a fresh 30 s budget,
        // not a candidate window — and survives it to rejoin.
        assert!(h.logged(
            a,
            &RoomAction::RetargetHost {
                host,
                cert_fp: fp(1),
                addrs: vec![addr(1, 1)],
            }
        ));
        h.advance(CANDIDATE_WINDOW_MS);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        h.reconnect(a, host);
        assert_eq!(h.state(a), RoomState::Joined);
        assert!(
            !h.obs(a)
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostChanged { .. } | Notice::NowHosting)),
            "{:?}",
            h.obs(a).notices
        );
    }

    #[test]
    fn host_is_with_unknown_host_or_wrong_room_ignored() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (b, x, a) = (ms[0], ms[1], ms[2]);
        let room_id = h.m(host).room_id().unwrap();
        h.kill(host);
        h.kill(b);
        h.kill(x);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(retargets(&h, a), vec![b]);
        // A hint for another room counts as "not hosting" for the
        // sender; the walk moves to the next candidate.
        h.call(a, |m| {
            m.on_control_message(
                b,
                ControlMessage::HostIs {
                    room_id: ANY_ROOM,
                    host: x,
                },
            )
        });
        assert_eq!(retargets(&h, a), vec![b, x]);
        // A hint naming the sender is no better: nobody is left and a
        // promotes rather than looping.
        h.call(a, |m| {
            m.on_control_message(x, ControlMessage::HostIs { room_id, host: x })
        });
        assert_eq!(h.state(a), RoomState::Hosting);

        // The same for a hint naming this device or one nobody knows.
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (b, x, a) = (ms[0], ms[1], ms[2]);
        let room_id = h.m(host).room_id().unwrap();
        h.kill(host);
        h.kill(b);
        h.kill(x);
        h.advance(SUCCESSION_GRACE_MS);
        h.call(a, |m| {
            m.on_control_message(b, ControlMessage::HostIs { room_id, host: a })
        });
        assert_eq!(retargets(&h, a), vec![b, x]);
        h.call(a, |m| {
            m.on_control_message(
                x,
                ControlMessage::HostIs {
                    room_id,
                    host: id(9),
                },
            )
        });
        assert_eq!(h.state(a), RoomState::Hosting);
        assert!(!retargets(&h, a).contains(&id(9)));
    }

    #[test]
    fn host_is_hops_capped() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING; 4]);
        let (m1, m2, m3, a) = (ms[0], ms[1], ms[2], ms[3]);
        let room_id = h.m(host).room_id().unwrap();
        h.kill(host);
        for &m in &ms[..3] {
            h.kill(m);
        }
        h.advance(SUCCESSION_GRACE_MS);
        let hint = |_from: DeviceId, to: DeviceId| ControlMessage::HostIs { room_id, host: to };
        // Four redirects are followed...
        for (from, to) in [(m1, m2), (m2, m3), (m3, m1), (m1, m2)] {
            h.call(a, |m| m.on_control_message(from, hint(from, to)));
        }
        assert_eq!(retargets(&h, a), vec![m1, m2, m3, m1, m2]);
        // ...then the cap is spent and every hint counts as "not
        // hosting" for its sender instead of being followed.
        for from in [m2, m1, m3] {
            h.call(a, |m| m.on_control_message(from, hint(from, m3)));
        }
        assert_eq!(retargets(&h, a), vec![m1, m2, m3, m1, m2, m1, m3]);
        assert_eq!(h.state(a), RoomState::Hosting);
        assert!(h.obs(a).notices.contains(&Notice::NowHosting));
    }

    #[test]
    fn member_sends_host_is_only_to_migration_asker() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, Capabilities::LAYOUT, MIGRATING]);
        let (a, old, b) = (ms[0], ms[1], ms[2]);
        let room_id = h.m(host).room_id().unwrap();
        // b is joined under a live host. Its answers go over links the
        // askers opened to it.
        assert!(h.connect(a, b));
        assert!(h.connect(old, b));
        h.call(b, |m| m.on_control_message(a, join_request(2, room_id)));
        assert_eq!(
            h.sent(b, a).last(),
            Some(&ControlMessage::HostIs { room_id, host })
        );
        // A 1.1 asker is denied as before and never learns the host.
        h.call(b, |m| m.on_control_message(old, join_request(3, room_id)));
        assert_eq!(
            h.sent(b, old).last(),
            Some(&denied(WireErrorCode::RoomClosedByHost))
        );
        assert!(!h.sent(b, old).iter().any(is_migration_variant));
    }

    #[test]
    fn promoted_host_evicts_members_absent_30s() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        h.partition(c);
        h.kill(host);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(b), RoomState::Hosting);
        // Every other member starts offline and gets the same 30 s to
        // rejoin that any unreachable member gets.
        assert_eq!(h.ids(b), vec![b, c]);
        h.advance(MEMBER_UNREACHABLE_EVICT_MS - 1);
        assert_eq!(h.ids(b), vec![b, c]);
        h.advance(1);
        assert_eq!(h.ids(b), vec![b]);
        assert_eq!(h.obs(b).advert.as_ref().unwrap().member_count, 1);
        assert!(h.m(b).succession().unwrap().candidates.is_empty());
    }

    // ----- graceful handover (host migration, HM-T3; ADR 0009 §1.11) -----

    #[test]
    fn graceful_leave_sends_handover_to_migration_and_closed_to_old() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, Capabilities::LAYOUT, MIGRATING]);
        let (a, old, c) = (ms[0], ms[1], ms[2]);
        let revision = h.m(host).revision;
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(host), RoomState::Idle);
        // The next-ranked migration member is named in every online
        // migration member's handover; a 1.1 member is closed out.
        let handover = ControlMessage::HostHandover {
            successor: a,
            revision,
        };
        assert_eq!(h.sent(host, a).last(), Some(&handover));
        assert_eq!(h.sent(host, c).last(), Some(&handover));
        assert_eq!(h.sent(host, old).last(), Some(&ControlMessage::RoomClosed));
        // The named successor promoted at once and the other migration
        // member landed on it; the 1.1 device is out of the room.
        assert_eq!(h.state(a), RoomState::Hosting);
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, a).is_host);
        assert_eq!(h.state(old), RoomState::Idle);
        assert!(h.obs(old).notices.contains(&Notice::RoomClosedByHost));
        // A leave that hands over keeps the reclaim marker (§1.9).
        assert_eq!(h.obs(host).saved.len(), 1);
        assert_eq!(h.obs(host).saved[0].host_device_id, host);
    }

    #[test]
    fn handover_successor_promotes_without_grace() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        h.call(host, RoomMachine::leave_room);
        // No grace period at all: the named successor hosts as soon as
        // the handover lands, and the other member has already landed.
        assert_eq!(h.state(b), RoomState::Hosting);
        assert_eq!(h.ids(b), vec![b, c]);
        assert!(h.obs(b).notices.contains(&Notice::NowHosting));
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, b).is_host);
    }

    #[test]
    fn handover_retarget_retries_until_successor_promotes() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (s, c) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        let revision = h.m(host).revision;
        // s never receives the handover: its link to the host is gone
        // silently, so its machine still sees that link as up.
        h.conns.remove(&key(host, s));
        h.call(host, RoomMachine::leave_room);
        // c retargets s; s has not promoted and — still joined under the
        // old host — answers HostIs naming it. That reads as "not
        // promoted yet", not as a dead end: c retries inside its window
        // instead of skipping s.
        assert_eq!(retargets(&h, c), vec![s]);
        assert_eq!(
            h.sent(s, c).last(),
            Some(&ControlMessage::HostIs { room_id, host })
        );
        h.advance(1);
        assert_eq!(retargets(&h, c), vec![s, s]);
        h.advance(1);
        assert_eq!(retargets(&h, c), vec![s, s, s]);
        assert_eq!(h.state(c), RoomState::Reconnecting);
        // s finally gets the handover and promotes; the next retry lands.
        h.call(s, |m| {
            m.on_control_message(
                host,
                ControlMessage::HostHandover {
                    successor: s,
                    revision,
                },
            )
        });
        assert_eq!(h.state(s), RoomState::Hosting);
        h.advance(1);
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, s).is_host);
        assert_eq!(retargets(&h, c), vec![s, s, s, s]);
    }

    #[test]
    fn handover_naming_non_candidate_ignored() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (a, b) = (ms[0], ms[1]);
        let revision = h.m(a).revision;
        // Neither a stranger nor the leaving host itself may be named.
        let stray = h.add_with_caps(9, "PC-9", MIGRATING);
        for successor in [stray, host] {
            let msg = ControlMessage::HostHandover {
                successor,
                revision,
            };
            assert!(h.mm(a).on_control_message(host, msg).is_empty());
            assert_eq!(h.state(a), RoomState::Joined);
        }
        // A handover not sent by the host is ignored as well.
        let msg = ControlMessage::HostHandover {
            successor: a,
            revision,
        };
        assert!(h.mm(a).on_control_message(b, msg.clone()).is_empty());
        assert_eq!(h.state(a), RoomState::Joined);
        // And so is one that arrives while reconnecting (§1.4).
        h.cut(a, host);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert!(h.mm(a).on_control_message(host, msg).is_empty());
    }

    #[test]
    fn lost_handover_self_heals_via_host_is() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING, MIGRATING]);
        let (s, x, m) = (ms[0], ms[1], ms[2]);
        // s goes offline, then m drops its host link before s rejoins —
        // m's roster still shows s offline when the host leaves, so the
        // named successor is not where m looks first.
        h.cut(s, host);
        h.cut(m, host);
        assert_eq!(h.state(m), RoomState::Reconnecting);
        h.reconnect(s, host);
        assert_eq!(h.state(s), RoomState::Joined);
        h.call(host, RoomMachine::leave_room);
        // The handover named s and reached s and x: s hosts, x landed.
        assert_eq!(h.state(s), RoomState::Hosting);
        assert_eq!(h.state(x), RoomState::Joined);
        // m lost its handover with the link; after the grace window its
        // stale roster points at x — a member of the successor — which
        // answers HostIs.
        h.advance(SUCCESSION_GRACE_MS);
        let room_id = h.m(s).room_id().unwrap();
        assert_eq!(
            h.sent(x, m).last(),
            Some(&ControlMessage::HostIs { room_id, host: s })
        );
        // Following the hint lands m on the successor.
        assert_eq!(retargets(&h, m), vec![x, s]);
        assert_eq!(h.state(m), RoomState::Joined);
        assert!(h.member(m, s).is_host);
        assert_eq!(h.ids(s), vec![s, x, m]);
    }

    #[test]
    fn leave_without_migration_members_closes_room_as_before() {
        let (mut h, host, ms) = room_with(2);
        let (a, b) = (ms[0], ms[1]);
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(host), RoomState::Idle);
        for m in [a, b] {
            assert_eq!(h.sent(host, m).last(), Some(&ControlMessage::RoomClosed));
            assert_eq!(h.state(m), RoomState::Idle);
            assert!(h.obs(m).notices.contains(&Notice::RoomClosedByHost));
        }
        // The room ended for everyone — nobody can take over — so the
        // reclaim marker is cleared too (§1.9).
        assert!(h.obs(host).saved.is_empty());
    }

    #[test]
    fn close_room_for_everyone_sends_room_closed_and_clears_marker() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (a, b) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        // The marker written at create is there to clear.
        assert_eq!(h.obs(host).saved.len(), 1);
        h.call(host, RoomMachine::close_room);
        assert_eq!(h.state(host), RoomState::Idle);
        for m in [a, b] {
            assert_eq!(h.sent(host, m).last(), Some(&ControlMessage::RoomClosed));
            assert_eq!(h.state(m), RoomState::Idle);
            assert!(h.obs(m).notices.contains(&Notice::RoomClosedByHost));
            // Members holding a record do not walk the fallbacks: the
            // room is closed.
            assert!(retargets(&h, m).is_empty());
            assert!(!h.logged(m, &RoomAction::Promoted));
        }
        // And the reclaim marker is cleared (§1.9).
        assert!(h.logged(host, &RoomAction::ForgetSavedRoom { room_id }));
        assert!(h.obs(host).saved.is_empty());
    }

    #[test]
    fn pending_joins_denied_on_handover() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let a = ms[0];
        let joiner = h.add_with_caps(9, "PC-9", MIGRATING);
        h.begin_join(joiner, host);
        assert_eq!(h.state(joiner), RoomState::Joining);
        assert!(h.obs(host).prompts.iter().any(|(d, _, _)| *d == joiner));
        h.call(host, RoomMachine::leave_room);
        // A pending join is refused, not handed over (ADR 0009 (b)).
        assert_eq!(
            h.sent(host, joiner).last(),
            Some(&denied(WireErrorCode::RoomClosedByHost))
        );
        assert_eq!(h.state(joiner), RoomState::Idle);
        assert_eq!(h.state(a), RoomState::Hosting);
    }

    #[test]
    fn successor_admits_inherited_remembered_without_prompt() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let s = ms[0];
        // The original host remembered r; the set lands in the record
        // the members hold once the roster next changes.
        h.mm(host).set_remembered(BTreeMap::from([(id(9), fp(9))]));
        let r = h.add_with_caps(9, "PC-9", MIGRATING);
        h.begin_join(r, host);
        assert_eq!(h.state(r), RoomState::Joined); // remembered: no prompt
        h.call(r, RoomMachine::leave_room);
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(s), RoomState::Hosting);
        // The successor's own trust list knows nothing of r — admitting
        // it comes from the inherited set alone.
        h.begin_join(r, s);
        assert_eq!(h.state(r), RoomState::Joined);
        assert!(h.obs(s).prompts.is_empty());
        assert!(h.sent(s, r).iter().any(|msg| matches!(
            msg,
            ControlMessage::JoinDecision(JoinDecision::Approved {
                remembered: true,
                ..
            })
        )));
    }

    #[test]
    fn inherited_pins_dropped_on_step_down_and_leave() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (s, other) = (ms[0], ms[1]);
        h.mm(host).set_remembered(BTreeMap::from([(id(9), fp(9))]));
        // Refresh the record so the remembered set lands in it.
        let trigger = h.add_with_caps(4, "PC-4", MIGRATING);
        h.join_approved(trigger, host);
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(s), RoomState::Hosting);
        // While hosting, the inherited certificate is pinned.
        assert_eq!(h.m(s).inherited_remembered().len(), 1);
        assert!(h.obs(s).allowed.as_ref().unwrap().contains(&fp(9)));
        // Stepping down — leaving the room it was hosting — drops the
        // inherited set.
        h.call(s, RoomMachine::leave_room);
        assert_eq!(h.state(s), RoomState::Idle);
        assert_eq!(h.state(other), RoomState::Hosting);
        assert!(h.m(s).inherited_remembered().is_empty());
        // Joining another room, its session pins are that room's roster
        // only: the inherited certificate is gone.
        let host2 = h.add_with_caps(7, "Host-2", MIGRATING);
        h.try_call(host2, |m| m.create_room("Other", PORT)).unwrap();
        h.join_approved(s, host2);
        let allowed = h.obs(s).allowed.as_ref().unwrap();
        assert!(!allowed.contains(&fp(9)));
    }

    #[test]
    fn remembered_set_capped_deterministically() {
        let mut h = Harness::new();
        let host = h.add_with_caps(1, "Host", MIGRATING);
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        // 40 remembered devices — past the cap of 32.
        h.mm(host)
            .set_remembered((50..90).map(|n| (id(n), fp(n))).collect());
        let s = h.add_with_caps(2, "PC-2", MIGRATING);
        h.join_approved(s, host);
        // The original host's entries lead, sorted by id, capped at 32.
        let expected: Vec<DeviceId> = (50..82).map(id).collect();
        assert_eq!(
            h.m(s)
                .succession()
                .unwrap()
                .remembered
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            expected
        );
        // s takes over and inherits the capped set; its own locals —
        // smaller ids even — append after the originals and are the
        // ones the cap cuts.
        h.kill(host);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(s), RoomState::Hosting);
        assert_eq!(h.m(s).inherited_remembered().len(), 32);
        h.mm(s)
            .set_remembered((10..15).map(|n| (id(n), fp(n))).collect());
        let c = h.add_with_caps(3, "PC-3", MIGRATING);
        h.join_approved(c, s);
        assert_eq!(
            h.m(c)
                .succession()
                .unwrap()
                .remembered
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            expected
        );
    }

    // ----- merge: rank probes and hand-back (host migration, HM-T4; ADR 0009 §1.8, §1.9) -----

    /// The devices `on` would probe, in order.
    fn probes(h: &Harness, on: DeviceId) -> Vec<DeviceId> {
        h.m(on).probe_targets().iter().map(|t| t.device).collect()
    }

    /// The room split so `b` and `c` each host their own half: the
    /// host is unreachable and the members could not reach each other.
    /// Returns (h, a, b, c) with all three in `Hosting`.
    fn two_hosts() -> (Harness, DeviceId, DeviceId, DeviceId) {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        h.net.drop_link(b, c);
        h.partition(host);
        h.partition(c);
        // b promotes at the end of the grace; c's walk tries b first
        // and needs a whole candidate window to give up on it.
        h.advance(SUCCESSION_GRACE_MS);
        h.advance(CANDIDATE_WINDOW_MS);
        assert_eq!(h.state(host), RoomState::Hosting);
        assert_eq!(h.state(b), RoomState::Hosting);
        assert_eq!(h.state(c), RoomState::Hosting);
        (h, host, b, c)
    }

    /// A `JoinRequest` to `room_id` claiming `device`.
    fn join_request_for(device: WireDeviceInfo, room_id: RoomId) -> ControlMessage {
        ControlMessage::JoinRequest { room_id, device }
    }

    #[test]
    fn original_host_join_triggers_immediate_handover_back() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(host), RoomState::Idle);
        assert_eq!(h.state(b), RoomState::Hosting);
        assert_eq!(h.state(c), RoomState::Joined);
        let prompts_before = h.obs(b).prompts.len();

        // The original host joins the acting host's room again.
        h.try_call(host, |m| m.begin_join(Some(room_id), b))
            .unwrap();
        assert!(h.connect(host, b));

        // It was admitted with no prompt and handed the room at once:
        // an `Approved` followed by a `HostHandover` naming it.
        assert_eq!(h.obs(b).prompts.len(), prompts_before);
        let sent = h.sent(b, host);
        assert!(sent.iter().any(|m| matches!(
            m,
            ControlMessage::JoinDecision(JoinDecision::Approved { .. })
        )));
        assert!(sent.iter().any(|m| matches!(
            m,
            ControlMessage::HostHandover { successor, .. } if *successor == host
        )));

        // The original host took over; the acting host stepped down
        // and is a member again without ever needing approval.
        assert_eq!(h.state(host), RoomState::Hosting);
        assert!(h.obs(host).notices.contains(&Notice::HostingAgain));
        assert_eq!(h.state(b), RoomState::Joined);
        assert!(h.member(b, host).is_host);
        assert!(!h.member(b, b).is_host);
        // The other member was told where the room went and followed.
        assert!(h.sent(b, c).iter().any(|m| matches!(
            m,
            ControlMessage::HostHandover { successor, .. } if *successor == host
        )));
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, host).is_host);
        // One room, one host, one roster.
        for on in [host, b, c] {
            assert_eq!(h.ids(on), vec![b, c, host]);
        }
    }

    #[test]
    fn original_host_id_with_wrong_cert_not_recognised() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let b = ms[0];
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(b), RoomState::Hosting);
        let room_id = h.m(b).room_id().unwrap();

        // A knock naming the original host's id but claiming another
        // certificate is a stranger's, not a reclaim: it waits on a
        // prompt like any unknown device and nothing is handed over.
        let impostor = join_request_for(
            WireDeviceInfo {
                id: host,
                cert_fp: fp(0xee),
                name: "Host".into(),
            },
            room_id,
        );
        let actions = h.mm(b).on_control_message(host, impostor);
        assert!(actions.iter().any(|a| matches!(
            a,
            RoomAction::EmitJoinRequested { device_id, .. } if *device_id == host
        )));
        assert_eq!(h.state(b), RoomState::Hosting);
        assert!(h.m(b).pending_joins().iter().any(|p| p.device_id == host));
        assert!(
            !h.sent(b, host)
                .iter()
                .any(|m| matches!(m, ControlMessage::HostHandover { .. }))
        );
    }

    #[test]
    fn lower_rank_host_steps_down_into_higher_rank_on_probe() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let b = ms[0];
        // A blip drops b's host link; b takes over while the original
        // host keeps hosting on its own side.
        h.cut(b, host);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(b), RoomState::Hosting);
        assert_eq!(h.state(host), RoomState::Hosting);
        // Only the original host outranks b.
        assert_eq!(probes(&h, b), vec![host]);

        // The link is back: the probe finds the higher-ranked host and
        // b joins it as a member — no approval needed, it was on the
        // roster all along.
        h.net.restore_link(b, host);
        assert!(h.connect(b, host));
        assert_eq!(h.state(b), RoomState::Joined);
        assert_eq!(h.state(host), RoomState::Hosting);
        assert!(h.member(b, host).is_host);
        assert_eq!(h.ids(host), vec![host, b]);
        assert_eq!(h.ids(b), vec![host, b]);
        assert!(
            h.obs(b)
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostReclaimed { .. }))
        );
    }

    #[test]
    fn higher_rank_host_never_probes() {
        let (h, host, b, c) = two_hosts();
        // The original host has rank 0 and never probes; b outranks c,
        // so b probes only the original host and c probes both.
        assert!(probes(&h, host).is_empty());
        assert_eq!(probes(&h, b), vec![host]);
        assert_eq!(probes(&h, c), vec![host, b]);
        // Nobody probes a device ranked below it.
        assert!(!probes(&h, b).contains(&c));
    }

    #[test]
    fn probe_to_idle_or_other_room_ignored() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let b = ms[0];
        h.cut(b, host);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(b), RoomState::Hosting);
        assert_eq!(probes(&h, b), vec![host]);

        // The probe target is back but idle (it left for good): it
        // answers "room closed" and b carries on hosting.
        h.kill(host);
        h.add_with_caps(1, "Host", MIGRATING);
        h.net.restore_link(b, host);
        assert!(h.connect(b, host));
        assert_eq!(
            h.sent(host, b).last(),
            Some(&denied(WireErrorCode::RoomClosedByHost))
        );
        assert_eq!(h.state(b), RoomState::Hosting);
        assert_eq!(h.state(host), RoomState::Idle);

        // Or it hosts a different room: the join refusal is ignored
        // the same way; b waits for the next probe interval.
        h.try_call(host, |m| m.create_room("Other", PORT)).unwrap();
        let other = h.m(host).room_id().unwrap();
        assert_ne!(other, h.m(b).room_id().unwrap());
        assert!(h.connect(b, host));
        assert_eq!(
            h.sent(b, host).last(),
            Some(&ControlMessage::JoinRequest {
                room_id: h.m(b).room_id().unwrap(),
                device: dev(2, "PC-2"),
            })
        );
        assert_eq!(
            h.sent(host, b).last(),
            Some(&denied(WireErrorCode::JoinDenied))
        );
        assert_eq!(h.state(b), RoomState::Hosting);
    }

    #[test]
    fn partial_partition_two_hosts_merge_after_heal() {
        let (mut h, host, b, c) = two_hosts();
        // c's side heals; the original host is still unreachable, so c
        // merges into b, the highest-ranked host it can reach.
        h.net.heal_partition(c);
        h.net.restore_link(b, c);
        assert!(!h.connect(c, host));
        assert!(h.connect(c, b));
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, b).is_host);
        assert_eq!(h.ids(b), vec![b, c]);

        // The original host's side heals too; b's probe finds it and b
        // steps down into it, taking the merged room along.
        h.net.heal_partition(host);
        assert!(h.connect(b, host));
        assert_eq!(h.state(b), RoomState::Joined);
        assert_eq!(h.state(host), RoomState::Hosting);
        // c followed the hand-over to the original host.
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, host).is_host);
        for on in [host, b, c] {
            assert_eq!(h.ids(on), vec![host, b, c]);
            assert!(h.member(on, host).is_host);
        }
    }

    #[test]
    fn stale_roster_dual_promotion_converges() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        // Divergence: b saw c go offline while c's last roster still
        // had everyone online.
        h.cut(c, host);
        h.net.drop_link(b, c);
        h.partition(host);
        h.partition(c);
        h.advance(SUCCESSION_GRACE_MS);
        h.advance(CANDIDATE_WINDOW_MS);
        // Both promoted from their own last roster.
        assert_eq!(h.state(b), RoomState::Hosting);
        assert_eq!(h.state(c), RoomState::Hosting);

        // After the heal the lower-ranked host steps into the higher,
        // and the higher into the original host: exactly one remains.
        h.net.restore_link(b, c);
        h.net.restore_link(c, host);
        h.net.heal_partition(c);
        h.net.heal_partition(host);
        assert!(h.connect(c, b));
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, b).is_host);
        assert!(h.connect(b, host));
        assert_eq!(h.state(b), RoomState::Joined);
        assert_eq!(h.state(host), RoomState::Hosting);
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, host).is_host);
        for on in [host, b, c] {
            assert_eq!(h.ids(on), vec![host, b, c]);
        }
    }

    #[test]
    fn rank_consistent_across_diverged_rosters() {
        let (h, host, b, c) = two_hosts();
        // The diverged rosters still agree on relative rank: the
        // original host outranks everyone, b outranks c — each probes
        // exactly the set that beats it.
        assert!(probes(&h, host).is_empty());
        assert_eq!(probes(&h, b), vec![host]);
        assert_eq!(probes(&h, c), vec![host, b]);
        // The order is rank order, and targets carry the certificate
        // and addresses the room knows — never anything a message
        // claimed.
        let targets = h.m(c).probe_targets();
        assert_eq!(targets[0].device, host);
        assert_eq!(targets[0].cert_fp, fp(1));
        assert!(!targets[0].addrs.is_empty());
        assert_eq!(targets[1].device, b);
        assert_eq!(targets[1].cert_fp, fp(2));
    }

    #[test]
    fn reclaim_racing_second_successor_converges_to_original_host() {
        let (mut h, host, b, c) = two_hosts();
        let room_id = h.m(b).room_id().unwrap();
        // The original host comes back — restarted, so it rejoins as a
        // member — and reaches b first: it reclaims at once. c still
        // hosts its own half, and its probe of the original host lands
        // it under a too.
        h.kill(host);
        h.add_with_caps(1, "Host", MIGRATING);
        h.net.heal_partition(c);
        h.net.restore_link(b, c);
        h.try_call(host, |m| m.begin_join(Some(room_id), b))
            .unwrap();
        assert!(h.connect(host, b));
        assert_eq!(h.state(host), RoomState::Hosting);
        assert_eq!(h.state(b), RoomState::Joined);
        assert!(h.connect(c, host));
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, host).is_host);
        for on in [host, b, c] {
            assert_eq!(h.ids(on), vec![b, c, host]);
            assert!(h.member(on, host).is_host);
        }
    }

    #[test]
    fn acting_host_dying_mid_reclaim_members_pick_original_host() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (b, c) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(b), RoomState::Hosting);
        // c's link to b is dead before the reclaim reaches it: the
        // hand-over and the roster naming the original host never
        // arrive.
        h.net.drop_link(b, c);
        h.try_call(host, |m| m.begin_join(Some(room_id), b))
            .unwrap();
        assert!(h.connect(host, b));
        assert_eq!(h.state(host), RoomState::Hosting);
        assert_eq!(h.state(b), RoomState::Joined);

        // b dies mid-reclaim: c falls back to the crash path. Its walk
        // can only promote it, and its probe then finds the original
        // host — the room still converges to a (ADR 0009 §1.9).
        h.kill(b);
        assert_eq!(h.state(c), RoomState::Reconnecting);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(c), RoomState::Hosting);
        assert!(h.connect(c, host));
        assert_eq!(h.state(c), RoomState::Joined);
        assert!(h.member(c, host).is_host);
        assert_eq!(h.state(host), RoomState::Hosting);
    }

    // ----- saved-room join walk (ADR 0009 §1.9) -----

    /// A saved-room join tries the recorded host, then each fallback:
    /// a dead recorded host costs one candidate window, then the walk
    /// lands on the acting host (§1.9). The walker's own entry already
    /// holds the chain the host's records built.
    #[test]
    fn saved_join_walks_fallbacks_after_dead_host() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (a, b) = (ms[0], ms[1]);
        // b's saved entry names the host with `a` as its only fallback.
        let saved = h.obs(b).saved.last().unwrap().clone();
        assert_eq!(saved.host_device_id, host);
        assert_eq!(saved.fallback_hosts.len(), 1);
        assert_eq!(saved.fallback_hosts[0].device_id, a);

        // b leaves the room entirely; the host dies; `a` promotes.
        h.call(b, RoomMachine::leave_room);
        h.kill(host);
        h.advance(SUCCESSION_GRACE_MS);
        assert_eq!(h.state(a), RoomState::Hosting);

        // The dead recorded host gets its window, then the walk lands
        // on `a`. `b` left the roster when it quit, so `a` prompts its
        // user before letting it back in.
        h.call(b, |m| m.begin_saved_join(&saved, false));
        assert_eq!(h.state(b), RoomState::Joining);
        h.advance(CANDIDATE_WINDOW_MS);
        assert_eq!(h.state(b), RoomState::Joining);
        assert_eq!(h.obs(a).prompts.len(), 1);
        h.try_call(a, |m| m.answer_join(b, true, false)).unwrap();
        assert_eq!(h.state(b), RoomState::Joined);
        assert_eq!(h.m(b).host, Some(a));
        assert!(h.conns.contains(&key(a, b)));
        assert!(
            h.obs(b)
                .notices
                .iter()
                .any(|n| matches!(n, Notice::HostChanged { host_name } if host_name == "PC-2"))
        );
    }

    /// A join target that refuses is a dead end: the walk moves to the
    /// next fallback (§1.9).
    #[test]
    fn saved_join_denied_target_moves_to_next_and_lands() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let a = ms[0];
        let joiner = h.add_with_caps(9, "PC-9", MIGRATING);
        let room_id = h.m(host).room_id().unwrap();
        // The recorded "host" is member `a`: in the room but not
        // hosting, so it refuses the knock.
        let saved = SavedRoom {
            room_id,
            room_name: "Room".into(),
            host_device_id: a,
            host_cert_fp: fp(2),
            host_name: "PC-2".into(),
            last_addrs: vec![addr(2, 1)],
            auto_rejoin: false,
            made_here: false,
            fallback_hosts: vec![SavedHost {
                device_id: host,
                cert_fp: fp(1),
                name: "Host".into(),
                last_addrs: vec![addr(1, 1)],
            }],
        };
        h.call(joiner, |m| m.begin_saved_join(&saved, false));
        assert_eq!(h.state(joiner), RoomState::Joining);
        // `a` refused; the walk moved to `host`, whose user is prompted.
        // (`prompts` is cumulative: `a`'s own admission was the first.)
        assert!(h.obs(host).prompts.iter().any(|(d, _, _)| *d == joiner));
        assert!(h.obs(a).notices.is_empty());
        h.try_call(host, |m| m.answer_join(joiner, true, false))
            .unwrap();
        assert_eq!(h.state(joiner), RoomState::Joined);
        assert_eq!(h.m(joiner).host, Some(host));
        // Landing on a fallback, not the recorded host, is announced.
        assert_eq!(
            h.obs(joiner).notices,
            vec![Notice::HostChanged {
                host_name: "Host".into()
            }]
        );
    }

    /// A `HostIs` hint from the walk's current target is followed only
    /// when it names a device the saved room already proved (§1.4,
    /// §1.9); a wrong room, an unknown device or a tried one is a dead
    /// end for its sender.
    #[test]
    fn saved_join_host_is_hint_followed_for_known_target_only() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (a, b) = (ms[0], ms[1]);
        let room_id = h.m(host).room_id().unwrap();
        let joiner = h.add_with_caps(9, "PC-9", MIGRATING);
        // Chain: recorded host `a`, then `b`, then the real `host`.
        let saved = SavedRoom {
            room_id,
            room_name: "Room".into(),
            host_device_id: a,
            host_cert_fp: fp(2),
            host_name: "PC-2".into(),
            last_addrs: vec![addr(2, 1)],
            auto_rejoin: false,
            made_here: false,
            fallback_hosts: vec![
                SavedHost {
                    device_id: b,
                    cert_fp: fp(3),
                    name: "PC-3".into(),
                    last_addrs: vec![addr(3, 1)],
                },
                SavedHost {
                    device_id: host,
                    cert_fp: fp(1),
                    name: "Host".into(),
                    last_addrs: vec![addr(1, 1)],
                },
            ],
        };
        // Machine-level, no pump: the walk starts on `a` and each
        // injected `HostIs` is answered on the spot.
        let actions = h.mm(joiner).begin_saved_join(&saved, false);
        assert_eq!(
            actions,
            vec![RoomAction::RetargetHost {
                host: a,
                cert_fp: fp(2),
                addrs: vec![addr(2, 1)],
            }]
        );
        assert_eq!(h.m(joiner).host, Some(a));

        // A hint naming a device outside the saved chain dead-ends `a`;
        // the walk moves to `b`.
        let actions = h.mm(joiner).on_control_message(
            a,
            ControlMessage::HostIs {
                room_id,
                host: id(7),
            },
        );
        assert_eq!(
            actions,
            vec![RoomAction::RetargetHost {
                host: b,
                cert_fp: fp(3),
                addrs: vec![addr(3, 1)],
            }]
        );

        // A hint for another room id is ignored the same way: `b` is
        // spent, the walk moves to `host`.
        let actions = h.mm(joiner).on_control_message(
            b,
            ControlMessage::HostIs {
                room_id: RoomId([0x77; 16]),
                host,
            },
        );
        assert_eq!(
            actions,
            vec![RoomAction::RetargetHost {
                host,
                cert_fp: fp(1),
                addrs: vec![addr(1, 1)],
            }]
        );

        // The real host pointing back at a tried device is the last
        // dead end: a manual join fails with the refusal's notice.
        let actions = h
            .mm(joiner)
            .on_control_message(host, ControlMessage::HostIs { room_id, host: a });
        assert_eq!(
            actions,
            vec![
                RoomAction::EmitNotice(Notice::RoomClosedByHost),
                RoomAction::DisconnectPeer { peer: host },
            ]
        );
        assert_eq!(h.m(joiner).state(), RoomState::Idle);
    }

    /// A quiet attempt — the startup reclaim — ends silently and yields
    /// to a user action instead of raising `AlreadyInRoom` (§1.9).
    #[test]
    fn quiet_saved_join_fails_silently_and_yields_to_create_room() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let a = ms[0];
        let saved = h.obs(a).saved.last().unwrap().clone();
        h.call(a, RoomMachine::leave_room);
        h.kill(host);

        h.call(a, |m| m.begin_saved_join(&saved, true));
        assert_eq!(h.state(a), RoomState::Joining);
        h.advance(CANDIDATE_WINDOW_MS);
        assert_eq!(h.state(a), RoomState::Idle);
        assert!(h.obs(a).notices.is_empty());

        h.call(a, |m| m.begin_saved_join(&saved, true));
        assert_eq!(h.state(a), RoomState::Joining);
        assert!(h.m(a).quiet_join_active());
        let actions = h.mm(a).create_room("Mine", PORT).unwrap();
        assert_eq!(h.state(a), RoomState::Hosting);
        assert!(
            actions
                .iter()
                .any(|act| matches!(act, RoomAction::DisconnectPeer { peer } if *peer == host))
        );
        assert!(h.obs(a).notices.is_empty());
    }

    /// Leaving because the program ends keeps the way back, also for a host
    /// that is alone; leaving by hand does not (ADR 0025).
    #[test]
    fn whoever_leaves_by_hand_stays_away() {
        let away = |h: &Harness, on: DeviceId, room_id: RoomId| {
            h.logged(on, &RoomAction::StayAway { room_id })
        };
        for by_hand in [true, false] {
            let leave = if by_hand {
                RoomMachine::leave_room
            } else {
                RoomMachine::leave_for_now
            };
            let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
            let room_id = h.m(host).room_id().unwrap();
            h.call(ms[0], leave);
            assert_eq!(h.state(ms[0]), RoomState::Idle);
            assert_eq!(away(&h, ms[0], room_id), by_hand);
            // The host is alone now, so the room ends with it.
            h.call(host, leave);
            assert_eq!(h.state(host), RoomState::Idle);
            assert_eq!(away(&h, host, room_id), by_hand);
            let forgotten = h.logged(host, &RoomAction::ForgetSavedRoom { room_id });
            assert_eq!(forgotten, by_hand);
        }
    }

    /// Nobody goes back to where he was sent away from (ADR 0025).
    #[test]
    fn whoever_is_sent_away_stays_away() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let room_id = h.m(host).room_id().unwrap();
        h.try_call(host, |m| m.remove_member(ms[0])).unwrap();
        assert!(h.logged(ms[0], &RoomAction::StayAway { room_id }));
        assert!(!h.logged(ms[1], &RoomAction::StayAway { room_id }));
        h.call(host, RoomMachine::close_room);
        assert!(h.logged(ms[1], &RoomAction::StayAway { room_id }));
    }

    /// The one that has made the room opens the same one again. Whoever only
    /// hosted it for a while does not (ADR 0025).
    #[test]
    fn only_the_one_that_made_the_room_opens_it_again() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let room_id = h.m(host).room_id().unwrap();
        let made = h.obs(host).saved.last().unwrap().clone();
        assert!(made.made_here && !h.obs(ms[0]).saved.last().unwrap().made_here);
        h.call(host, RoomMachine::leave_for_now);
        assert_eq!(h.state(ms[0]), RoomState::Hosting);
        let acting = h.obs(ms[0]).saved.last().unwrap().clone();
        assert_eq!(acting.host_device_id, ms[0]);
        assert!(!acting.made_here);
        h.call(ms[0], RoomMachine::leave_for_now);
        assert!(h.mm(ms[0]).reopen_room(&acting, PORT).is_empty());
        assert_eq!(h.state(ms[0]), RoomState::Idle);
        h.call(host, |m| m.reopen_room(&made, PORT));
        assert_eq!(h.state(host), RoomState::Hosting);
        assert_eq!(h.m(host).room_id(), Some(room_id));
        assert_eq!(h.m(host).room_name(), Some(made.room_name.as_str()));
        assert_eq!(h.ids(host), vec![host]);
        assert!(h.obs(host).saved.last().unwrap().made_here);
    }

    /// The reclaim marker names the former host itself: the join skips
    /// it — a self-join is never dialed — and walks the saved chain
    /// straight to the acting host (§1.9), which admits it without a
    /// prompt and hands the room back.
    #[test]
    fn self_marker_saved_join_skips_self_and_walks_fallbacks() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING]);
        let a = ms[0];
        let marker = h.obs(host).saved.last().unwrap().clone();
        assert_eq!(marker.host_device_id, host);
        assert_eq!(marker.fallback_hosts.len(), 1);
        assert_eq!(marker.fallback_hosts[0].device_id, a);

        // The host leaves, `a` takes over at once; the former host's
        // restart walks the marker to `a`.
        h.call(host, RoomMachine::leave_room);
        assert_eq!(h.state(a), RoomState::Hosting);
        let actions = h.mm(host).begin_saved_join(&marker, true);
        assert_eq!(
            actions,
            vec![RoomAction::RetargetHost {
                host: a,
                cert_fp: fp(2),
                addrs: vec![addr(2, 1)],
            }]
        );
        assert_eq!(h.m(host).state(), RoomState::Joining);
        h.apply(host, actions);
        h.pump();
        // The acting host admits the original host unprompted and hands
        // the room straight back: the former host hosts again, `a`
        // stays a member, nobody was asked.
        assert!(h.obs(a).prompts.is_empty());
        assert_eq!(h.state(host), RoomState::Hosting);
        assert!(h.obs(host).notices.contains(&Notice::HostingAgain));
        assert_eq!(h.state(a), RoomState::Joined);
        assert!(h.member(a, host).is_host);
    }

    /// The host crashes and is started again before the members have
    /// given up on it. Its knock shows that nobody hosts the room: the
    /// next in line takes over at once and hands it straight back.
    #[test]
    fn a_host_started_again_right_after_a_crash_hosts_again() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (a, b) = (ms[0], ms[1]);
        let marker = h.obs(host).saved.last().unwrap().clone();
        h.kill(host);
        assert_eq!(h.state(a), RoomState::Reconnecting);
        assert_eq!(h.state(b), RoomState::Reconnecting);

        assert_eq!(h.add_with_caps(1, "Host", MIGRATING), host);
        h.call(host, |m| m.begin_saved_join(&marker, true));
        assert_eq!(h.state(host), RoomState::Hosting);
        assert_eq!(h.m(host).room_id(), Some(marker.room_id));
        assert_eq!(h.obs(host).notices, vec![Notice::HostingAgain]);
        assert_eq!(h.state(a), RoomState::Joined);
        assert!(h.member(a, host).is_host);
        assert!(h.obs(a).prompts.is_empty() && h.obs(host).prompts.is_empty());

        // The other member finds the way back by itself too.
        for _ in 0..12 {
            h.advance(1_000);
        }
        assert_eq!(h.state(b), RoomState::Joined);
        assert!(h.member(b, host).is_host);
        assert!(h.m(host).roster().iter().all(|m| m.online));
        assert_eq!(h.ids(host).len(), 3);
    }

    /// Members write `fallback_hosts` from each new succession record:
    /// the room's host chain after the recorded host — the original
    /// host first, then the other candidates in rank order — never
    /// themselves and never a non-migration member (§1.9).
    #[test]
    fn member_saved_room_tracks_host_chain_from_records() {
        let (mut h, host, ms) = room_with_caps(&[MIGRATING, MIGRATING]);
        let (a, b) = (ms[0], ms[1]);
        // The recorded host is primary, so each member's chain holds
        // only the other candidate.
        for (member, other) in [(a, b), (b, a)] {
            let saved = h.obs(member).saved.last().unwrap();
            assert_eq!(saved.host_device_id, host);
            assert_eq!(
                saved
                    .fallback_hosts
                    .iter()
                    .map(|f| f.device_id)
                    .collect::<Vec<_>>(),
                vec![other]
            );
        }
        // A member that does not speak migration is never a fallback
        // and gets no chain of its own.
        let old = h.add_with_caps(4, "PC-4", Capabilities::LAYOUT);
        h.join_approved(old, host);
        let saved = h.obs(a).saved.last().unwrap();
        assert_eq!(
            saved
                .fallback_hosts
                .iter()
                .map(|f| f.device_id)
                .collect::<Vec<_>>(),
            vec![b]
        );
        let saved = h.obs(old).saved.last().unwrap();
        assert_eq!(saved.host_device_id, host);
        assert!(saved.fallback_hosts.is_empty());
    }

    /// A room whose devices all advertise the STATUS capability, so the
    /// host's relays reach them.
    fn status_room(members: u8) -> (Harness, DeviceId, Vec<DeviceId>) {
        let caps = Capabilities(Capabilities::LAYOUT.0 | Capabilities::STATUS.0);
        let mut h = Harness::new();
        let host = h.add_with_caps(1, "Host", caps);
        h.try_call(host, |m| m.create_room("Room", PORT)).unwrap();
        let ms = (2..2 + members)
            .map(|n| {
                let d = h.add_with_caps(n, &format!("PC-{n}"), caps);
                h.join_approved(d, host);
                d
            })
            .collect();
        (h, host, ms)
    }

    /// A member says its sharing is paused: the host writes it into the
    /// roster and relays it; the other members write it into theirs.
    #[test]
    fn a_members_pause_reaches_everyone() {
        let (mut h, host, members) = status_room(2);
        let (one, two) = (members[0], members[1]);
        let say = |m: &mut RoomMachine, paused| {
            m.on_control_message(
                one,
                ControlMessage::MemberStatus {
                    device: one,
                    sharing_paused: paused,
                },
            )
        };
        h.call(host, |m| say(m, true));
        assert!(h.member(host, one).sharing_paused);
        assert!(h.member(two, one).sharing_paused);
        assert!(!h.member(two, two).sharing_paused);
        // And back again.
        h.call(host, |m| say(m, false));
        assert!(!h.member(two, one).sharing_paused);
    }

    /// Only the member itself may say its state, only while online, and
    /// the same state is not sent round again; a member believes nobody
    /// but the host.
    #[test]
    fn a_pause_is_checked_and_said_once() {
        let (mut h, host, members) = status_room(2);
        let (one, two) = (members[0], members[1]);
        let relays = |h: &Harness| {
            h.sent(host, two)
                .iter()
                .filter(|msg| matches!(msg, ControlMessage::MemberStatus { .. }))
                .count()
        };
        // A forged one names another member: nothing happens.
        h.call(host, |m| {
            m.on_control_message(
                one,
                ControlMessage::MemberStatus {
                    device: two,
                    sharing_paused: true,
                },
            )
        });
        assert_eq!(relays(&h), 0, "a forged sender is refused");
        assert!(!h.member(host, two).sharing_paused);
        // The real one goes round exactly once.
        let say = |m: &mut RoomMachine, paused| {
            m.on_control_message(
                one,
                ControlMessage::MemberStatus {
                    device: one,
                    sharing_paused: paused,
                },
            )
        };
        h.call(host, |m| say(m, true));
        assert_eq!(relays(&h), 1);
        h.call(host, |m| say(m, true));
        assert_eq!(relays(&h), 1, "the same is not sent again");
        // A member relays nothing, even as the host would.
        h.call(two, |m| {
            m.on_control_message(
                one,
                ControlMessage::MemberStatus {
                    device: host,
                    sharing_paused: true,
                },
            )
        });
        assert!(!h.member(two, host).sharing_paused, "not from the host");
    }

    /// The host's own pause is written into its own entry and relayed.
    #[test]
    fn the_hosts_own_pause_goes_round() {
        let (mut h, host, members) = status_room(1);
        let one = members[0];
        h.call(host, |m| m.set_sharing_paused(true));
        assert!(h.member(host, host).sharing_paused);
        assert!(h.member(one, host).sharing_paused);
    }

    /// A member that joins while another is paused hears of it after the
    /// roster, because the state never rides the wire roster.
    #[test]
    fn a_joiner_hears_of_pauses() {
        let (mut h, host, members) = status_room(1);
        let one = members[0];
        h.call(host, |m| {
            m.on_control_message(
                one,
                ControlMessage::MemberStatus {
                    device: one,
                    sharing_paused: true,
                },
            )
        });
        let late = h.add_with_caps(
            9,
            "Late",
            Capabilities(Capabilities::LAYOUT.0 | Capabilities::STATUS.0),
        );
        h.join_approved(late, host);
        assert!(h.member(late, one).sharing_paused, "the joiner catches up");
    }

    /// A member of an older minor could not even parse the message: it is
    /// never sent one, and a joiner without the capability gets no catch-up.
    #[test]
    fn the_uncapable_hear_nothing() {
        let (mut h, host, members) = room_with(2);
        let (one, two) = (members[0], members[1]);
        h.call(host, |m| {
            m.on_control_message(
                one,
                ControlMessage::MemberStatus {
                    device: one,
                    sharing_paused: true,
                },
            )
        });
        // The host still records it — the state is true whoever can show it.
        assert!(h.member(host, one).sharing_paused);
        let relays = h.sent(host, two);
        assert!(
            relays
                .iter()
                .all(|msg| !matches!(msg, ControlMessage::MemberStatus { .. })),
            "nothing is sent to a peer that cannot parse it"
        );
    }

    /// A pause survives roster syncs: the wire roster never carries it,
    /// so what is known of a device must be kept.
    #[test]
    fn a_pause_survives_roster_syncs() {
        let (mut h, host, members) = status_room(2);
        let (one, two) = (members[0], members[1]);
        h.call(host, |m| {
            m.on_control_message(
                one,
                ControlMessage::MemberStatus {
                    device: one,
                    sharing_paused: true,
                },
            )
        });
        assert!(h.member(two, one).sharing_paused);
        // Any later roster sync — here the one a join causes — must not
        // wash the state away.
        let late = h.add_with_caps(
            9,
            "Late",
            Capabilities(Capabilities::LAYOUT.0 | Capabilities::STATUS.0),
        );
        h.join_approved(late, host);
        assert!(h.member(two, one).sharing_paused);
    }
}
