//! The control-session state machine (phase-3 plan §1.7): the pure core
//! of input sharing. Local crossings open `Enter` requests, the target's
//! answer drives the `Local | Entering | Remote` outgoing phase, raw
//! deltas accumulate into a target-space virtual cursor (`vpos`), and
//! every failure path fails open — back to local input with held keys and
//! buttons released.
//!
//! ADR 0013 (mutual two-way control): `phase` describes only the
//! outgoing leg — being controlled is `!controlled.is_empty()` and the
//! two coexist. The engine carries `EnterAnswer`, `Pong`, `Floor`,
//! `Fault` and in-leg `Leave`s on the channel the peer opened; `Enter`,
//! out-leg `Leave`s and forwarded input ride ours, so each direction
//! tears down independently even when both legs share a session tag.
//!
//! Like [`LayoutMachine`](crate::LayoutMachine) it is pure and
//! deterministic: no I/O, no clock, no async. Every method takes what it
//! needs — `now_ms`, the event and a [`ControlInputs`] snapshot of room
//! context — and returns [`ControlAction`]s for the engine to carry out.
//!
//! Swallowing starts only on `Granted` (§1.7): for the whole
//! link-up → input-up → answer path the capture stays `Observe`, so a
//! refused Enter or a dead member dial never freezes input. At most one
//! `Enter` is outstanding at a time — `Entering` (first session from
//! `Local`) and `Remote.pending` (a hop in flight) share the
//! [`ENTER_DEADLINE_MS`] budget and the answer machinery.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use yoink_layout::{
    DeviceId as LayoutDeviceId, Direction, DisplayMap, EdgeRef, Layout, Monitor, MonitorId,
    PxPoint, PxVector,
};
use yoink_platform::{CaptureMode, HeldKey, HeldState, InputEvent, MouseButton};
use yoink_proto::{
    BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, BUTTON_X1, BUTTON_X2, DeviceId, EnterAnswer,
    FaultKind, InputMessage, MOD_LALT, MOD_LCTRL, MOD_LSHIFT, MOD_LWIN, MOD_RALT, MOD_RCTRL,
    MOD_RSHIFT, MOD_RWIN, MotionDatagram, Refusal,
};

use crate::contract::{ControlState, Notice};
use crate::layout_wire::layout_device;
use crate::persistence::DevicePermissions;

/// How long an `Enter` may stay unanswered before the attempt fails back
/// to `Local` (§1.13): bounds the full link-up → input-up → answer path,
/// all under `Observe`.
pub const ENTER_DEADLINE_MS: u64 = 2_000;

/// How long `Enter`s are refused after an inject-blocked fault ended
/// the leg set: the elevated foreground that ate the input may still
/// be up, and a granted-but-eaten leg oscillates between screens
/// (alpha build 4).
pub const INJECT_BLOCK_COOLDOWN_MS: u64 = 2_500;

/// Silence after which a live session ends, fail open (§1.7). Well inside
/// QUIC's idle timeout; the input writer's pings keep a healthy session
/// far from this bound.
pub const SESSION_LEASE_MS: u64 = 3_000;

/// The writer's ping cadence while a session lives (§1.7). The machine
/// never sends pings itself — the constant lives here for the writer.
pub const SESSION_PING_MS: u64 = 250;

/// How many round-trip samples a [`ControlMachine`]'s probe keeps for its
/// percentiles (P3-T10): about four minutes of pongs at
/// [`SESSION_PING_MS`], 8 KiB. Older samples fall out of the window.
pub const PROBE_SAMPLES: usize = 1024;

/// Most concurrent `ControlledBy` sessions on one target (ADR 0011):
/// the room's controller cap. A fifth `Enter` gets `Busy`.
pub const MAX_CONTROLLERS: usize = 4;

/// Floor handoff after the holder goes idle this long (ADR 0011): the
/// next guest to move then takes the floor.
pub const HANDOFF_IDLE_MS: u64 = 3_000;

/// A fresh floor holder keeps it at least this long (ADR 0011): two
/// people cannot snatch it back and forth. Local physical input is the
/// exception — it always preempts at once.
pub const HANDOFF_HOLD_MS: u64 = 3_000;

/// Where this device's own input currently goes (§1.7): the outgoing
/// leg only. ADR 0013: "being controlled" is
/// `!ControlMachine::controlled.is_empty()`, orthogonal to this phase —
/// a `Remote` device may be controlled back, and a `ControlledBy`
/// device may push a crossing out. `Entering` and `Remote.pending`
/// model the one `Enter` allowed in flight at a time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ControlPhase {
    /// Input is local; no session exists or is opening.
    Local,
    /// A crossing fired and an `Enter` waits for the target's answer.
    /// Capture is `Observe` for the whole wait.
    Entering {
        /// The device being asked.
        target: DeviceId,
        /// The session id this `Enter` opens.
        session: u32,
        /// The entry point in target space; `vpos` anchors here on
        /// `Granted`, plus the deltas buffered while the `Enter` flew.
        entry: PxPoint,
        /// When the attempt gives up and returns to `Local`.
        deadline_ms: u64,
    },
    /// This device controls `target`'s input (capture `Swallow`, cursor
    /// hidden, deltas accumulate into `vpos`). `floor` is the target's
    /// floor ruling for our leg (ADR 0011): `Active` means our input is
    /// injected; a guest's input is dropped there but its cursor sprite
    /// still moves.
    Remote {
        /// The device under control.
        target: DeviceId,
        /// The live session id.
        session: u32,
        /// A hop to another target with its `Enter` in flight; deltas
        /// keep flowing to `target` until it is granted.
        pending: Option<PendingEnter>,
        /// Whether this leg holds the target's floor (ADR 0011). The
        /// target owns the ruling — `Active` until a `Floor` message
        /// says otherwise.
        floor: RemoteFloor,
    },
}

/// The floor ruling the target sends our `Remote` leg (ADR 0011): only
/// `Active` injects; a guest is a drawn sprite there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RemoteFloor {
    /// Our leg holds the floor — its input is injected.
    Active,
    /// We're a guest; the target's own local user holds the floor.
    GuestLocal,
    /// We're a guest; another controller's session holds the floor.
    GuestPeer(DeviceId),
}

/// A `Remote`-to-`Remote` hop with its `Enter` still unanswered (§1.7).
/// Shares `Entering`'s deadline budget; a refusal or timeout cancels the
/// hop and `Remote` stays on the live target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingEnter {
    /// The device the hop asked.
    pub target: DeviceId,
    /// The session id the hop's `Enter` opens.
    pub session: u32,
    /// The entry point in the hop target's space.
    pub entry: PxPoint,
    /// When the hop gives up and the pending state clears.
    pub deadline_ms: u64,
}

/// Something the engine must do on behalf of the control machine.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlAction {
    /// Switch the capture mode: `Observe` everywhere but `Remote`, which
    /// swallows (§1.7 — swallow starts only on `Granted`).
    SetCapture(CaptureMode),
    /// Hide the local cursor under the shim (entering `Remote`).
    HideCursor,
    /// Destroy the shim and place the local cursor: the mapped re-entry
    /// on a homeward crossing, else the point the first crossing fired
    /// at (§1.6 `show_at`).
    ShowCursorAt(PxPoint),
    /// Make sure a direct link to `target` exists (§1.13): a no-op where a
    /// canonical link stands, else the engine dials a member link.
    EnsurePeerLink(DeviceId),
    /// Open the input channel to `target` (§1.1). The writer queues the
    /// `Enter` that follows until the stream is up.
    OpenInput(DeviceId),
    /// Send one ordered input message to a peer.
    SendInputMsg {
        /// The receiver.
        to: DeviceId,
        /// The message.
        msg: InputMessage,
        /// Which channel carries it (ADR 0013): `true` rides the channel
        /// the peer opened into us — answers and in-leg teardown;
        /// `false` rides ours — `Enter`s, out-leg teardown and forwarded
        /// input. The two legs' session tags can collide under mutual
        /// control, so the channel — not the tag — picks the direction.
        inbound: bool,
    },
    /// The newest `vpos` for the live `Remote` target. The writer keeps
    /// only the latest (latest-wins through its watch slot, §1.7) and
    /// stamps the session and sequence number itself.
    SendMotion(PxPoint),
    /// Inject one forwarded input event on this device (the
    /// `ControlledBy` side). `InputError::Blocked` from the injector is
    /// reported back through [`ControlMachine::on_inject_blocked`].
    Inject(InputEvent),
    /// Inject local key-ups and button-ups for the mirrored held set
    /// (§1.11): everything the local OS still believes is down when a
    /// `Remote` session returns.
    InjectLocal(HeldState),
    /// Run the injector's `release_all` — every key and button this
    /// device injected for a `ControlledBy` session (I3).
    ReleaseAll,
    /// Replace the drawn guest-cursor set on this device's screen
    /// (ADR 0011): one sprite per guest leg at its last motion position,
    /// empty to clear. Emitted at motion rate — the engine throttles the
    /// overlay calls.
    SyncGuests(Vec<yoink_platform::GuestSprite>),
    /// Tell the user something.
    EmitNotice(Notice),
    /// A `Pong` on the live `Remote` leg measured one round trip
    /// (P3-T10). For the engine's log; numbers only (I6).
    RttSample {
        /// The target that answered.
        peer: DeviceId,
        /// Milliseconds from the `Ping`'s send to its `Pong`.
        rtt_ms: u64,
    },
    /// A `Remote` leg ended — orderly, fail-open or by a hop — and its
    /// probe was reset. The engine logs the summary with its own motion
    /// counters for the session.
    SessionEnded {
        /// The target of the ended leg.
        peer: DeviceId,
        /// The ended leg's session id.
        session: u32,
        /// Round trips measured over the leg.
        rtt: ProbeSummary,
    },
}

/// What a session probe measured over one `Remote` leg (P3-T10).
/// `count`, `min_ms` and `max_ms` cover the whole leg; the percentiles
/// (nearest rank) cover the newest [`PROBE_SAMPLES`]. All zero when no
/// `Pong` was measured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeSummary {
    /// Round trips measured.
    pub count: u64,
    /// Fastest round trip, ms.
    pub min_ms: u64,
    /// Median round trip, ms.
    pub p50_ms: u64,
    /// 95th-percentile round trip, ms.
    pub p95_ms: u64,
    /// 99th-percentile round trip, ms.
    pub p99_ms: u64,
    /// Slowest round trip, ms.
    pub max_ms: u64,
}

/// Round-trip probe of the live `Remote` leg (P3-T10). The input writer
/// numbers its `Ping`s from 1 per channel and stamps them with the
/// engine clock the machine is fed; the target echoes both in its
/// `Pong`, so the round trip is `now - sent_ms` and no per-ping state
/// is kept here.
#[derive(Debug, Default)]
struct SessionProbe {
    /// The newest round trips, ms, oldest first; at most
    /// [`PROBE_SAMPLES`].
    last_rtts: VecDeque<u64>,
    /// Round trips measured over the leg (may exceed the window).
    count: u64,
    /// Fastest round trip over the leg.
    min_ms: u64,
    /// Slowest round trip over the leg.
    max_ms: u64,
    /// Highest `Ping` sequence measured; only a newer one counts.
    last_seq: u32,
    /// When the leg's `Enter` went out. Every `Ping` on its channel was
    /// sent later, so an older stamp is not one of this leg's.
    since_ms: u64,
}

impl SessionProbe {
    /// A fresh probe for a leg whose `Enter` went out at `since_ms`.
    fn new(since_ms: u64) -> Self {
        Self {
            since_ms,
            ..Self::default()
        }
    }

    /// Records the `Pong` answering `Ping{seq, sent_ms}` at `now_ms` and
    /// returns the round trip. A sequence not newer than the last one
    /// measured (a duplicate or replay) or a stamp outside the leg's
    /// lifetime is not one of this leg's pings and is ignored.
    fn record(&mut self, seq: u32, sent_ms: u64, now_ms: u64) -> Option<u64> {
        if seq <= self.last_seq || sent_ms < self.since_ms || sent_ms > now_ms {
            return None;
        }
        self.last_seq = seq;
        let rtt = now_ms - sent_ms;
        if self.last_rtts.len() == PROBE_SAMPLES {
            self.last_rtts.pop_front();
        }
        self.last_rtts.push_back(rtt);
        self.min_ms = if self.count == 0 {
            rtt
        } else {
            self.min_ms.min(rtt)
        };
        self.max_ms = self.max_ms.max(rtt);
        self.count += 1;
        Some(rtt)
    }

    /// The leg's summary so far.
    fn summary(&self) -> ProbeSummary {
        let mut sorted: Vec<u64> = self.last_rtts.iter().copied().collect();
        sorted.sort_unstable();
        // Nearest rank: the smallest sample with at least `p`% of the
        // window at or below it.
        let rank = |p: usize| {
            let idx = (sorted.len() * p).div_ceil(100).saturating_sub(1);
            sorted.get(idx).copied().unwrap_or(0)
        };
        ProbeSummary {
            count: self.count,
            min_ms: self.min_ms,
            p50_ms: rank(50),
            p95_ms: rank(95),
            p99_ms: rank(99),
            max_ms: self.max_ms,
        }
    }
}

/// The room context a [`ControlMachine`] method needs at call time — the
/// I9 inputs of §1.8 plus the layout and display map. The engine builds
/// one per call; every reference points at live room state.
pub struct ControlInputs<'a> {
    /// The room layout, for link-direction and broken-link checks (I9
    /// check 3 and `on_layout`).
    pub layout: &'a Layout,
    /// The monitors every device last reported.
    pub displays: &'a DisplayMap,
    /// Device ids of online roster members (I9 check 2).
    pub online: &'a BTreeSet<DeviceId>,
    /// Per-peer permissions (I9 check 4); absent entries get
    /// [`DevicePermissions::default`].
    pub per_device: &'a BTreeMap<DeviceId, DevicePermissions>,
    /// Display names for notices; a missing entry falls
    /// back to the id's short hex.
    pub names: &'a BTreeMap<DeviceId, String>,
    /// `Settings::allow_control` — the global master switch (I9).
    pub allow_control: bool,
    /// `Settings::sharing_paused` — inbound `Enter` is refused `Paused`
    /// and toggling it mid-session ends the live session (§1.7).
    pub sharing_paused: bool,
    /// `Snapshot::remote_session` — running under RDP (I9 check 6).
    pub remote_session: bool,
}

impl ControlInputs<'_> {
    /// The name to show for `peer` in notices.
    fn peer_name(&self, peer: &DeviceId) -> String {
        self.names
            .get(peer)
            .cloned()
            .unwrap_or_else(|| peer.short_hex())
    }
}

/// One inbound `ControlledBy` session (ADR 0011): everything a leg
/// needs independent of the others — session tag, lease, motion
/// staleness, activity for floor arbitration, and its last cursor
/// position for the guest sprite.
#[derive(Debug, Clone)]
struct GuestLeg {
    /// The session tag the controller allocated.
    session: u32,
    /// Last wire activity on this leg (§1.7 lease).
    last_rx_ms: u64,
    /// Newest motion sequence seen on this leg; older datagrams drop (I8).
    motion_in_seq: Option<u32>,
    /// Last *real* input activity (motion/keys/buttons/wheel — pings
    /// don't count): the idle side of floor arbitration.
    last_active_ms: u64,
    /// Admission order on this device (1-based) — the earliest-entry
    /// tiebreak for the phase mirror; a clock reading could tie.
    entered_ord: u64,
    /// `Enter.held_mods` captured at grant — seeded into injection when
    /// the leg takes the floor, not before.
    held_mods: u8,
    /// Its last cursor position in our screen px (`Enter`'s point until
    /// the first motion datagram): where the guest sprite draws.
    pos: PxPoint,
}

/// Who may inject on this device while `ControlledBy` (ADR 0011): the
/// local user, or one session — never both.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FloorHolder {
    /// The local physical user; they always preempt at once.
    Local,
    /// The floor-holding controller's device id.
    Leg(DeviceId),
}

/// Floor-arbitration state on the `ControlledBy` side (ADR 0011).
#[derive(Debug, Clone, Copy)]
struct Floor {
    /// The current holder.
    holder: FloorHolder,
    /// When the holder took it — [`HANDOFF_HOLD_MS`] enforcement.
    /// `None` means "so long ago the hold is already satisfied" (a
    /// fresh start, or a dead holder's floor reverting to Local).
    since_ms: Option<u64>,
    /// The last local physical input while `ControlledBy` — the
    /// [`HANDOFF_IDLE_MS`] side of the `Local` holder. `None` means
    /// "never": a fresh floor reads as long-idle so the first guest
    /// motion takes it without a dead-man delay.
    local_active_ms: Option<u64>,
}

impl Floor {
    /// A fresh floor owned by the local user, immediately passable —
    /// idle and hold both read as long-satisfied so the first guest
    /// motion takes it without a dead-man delay.
    fn fresh() -> Self {
        Self {
            holder: FloorHolder::Local,
            since_ms: None,
            local_active_ms: None,
        }
    }
}

/// The control-session machine. Pure: every input is a method call and
/// every output a [`ControlAction`]. Session ids are allocated by the
/// controller side (`u32`, incremented per attempt) and tag every
/// message, so a late `Pong` or datagram from a dead session is dropped
/// (I8).
pub struct ControlMachine {
    /// This device.
    self_id: DeviceId,
    /// The phase.
    phase: ControlPhase,
    /// Next session id to allocate on the controller side.
    next_session: u32,
    /// The virtual cursor in the live `Remote` target's space (§1.9).
    vpos: PxPoint,
    /// The target monitor currently containing `vpos` — the id whose
    /// disappearance ends the session on a display change (§1.9).
    vmonitor: Option<MonitorId>,
    /// Last time an input message arrived on the live leg (§1.7 lease).
    last_rx_ms: u64,
    /// The inbound `ControlledBy` legs by controller device (ADR 0011);
    /// up to [`MAX_CONTROLLERS`]. Non-empty means "this device is being
    /// controlled" — orthogonal to `phase` (ADR 0013), so a `Remote`
    /// leg and in-legs can be live at once.
    controlled: BTreeMap<DeviceId, GuestLeg>,
    /// Floor arbitration while in-legs live (ADR 0011).
    floor: Floor,
    /// Next leg-admission ordinal — the clock can tie, the entry order
    /// cannot.
    next_enter_ord: u64,
    /// Keys and buttons the local capture reports as physically held —
    /// the truth behind `Enter.held_mods`, updated on every local event
    /// in every capture mode (§1.11).
    pressed: HeldState,
    /// Keys and buttons the local OS still believes are held — mirrored
    /// only while capture is `Observe`, released by `InjectLocal` on the
    /// way back to `Local` (§1.11).
    local_pressed: HeldState,
    /// The local cursor position when the first crossing fired — the
    /// exit point for ends that carry no mapped re-entry.
    home: PxPoint,
    /// Round trips of the live `Remote` leg; replaced whenever a leg is
    /// granted or ends.
    probe: SessionProbe,
    /// Deltas buffered while an `Enter` is outstanding — folded into
    /// `vpos` at the grant so the crossing lands where the hand went,
    /// not snapped back to the entry point.
    enter_sum: PxVector,
    /// The last physical cursor position the capture reported — where
    /// the cursor truly is when it has to reappear (a refused `Enter`)
    /// or when the last `ControlledBy` leg ends.
    local_pos: Option<PxPoint>,
    /// `Enter`s get `Refused` until this time after an inject-blocked
    /// fault — see [`INJECT_BLOCK_COOLDOWN_MS`].
    inject_blocked_until_ms: u64,
}

impl ControlMachine {
    /// A fresh machine in `Local`, session ids starting at 1.
    pub fn new(self_id: DeviceId) -> Self {
        Self {
            self_id,
            phase: ControlPhase::Local,
            next_session: 1,
            vpos: PxPoint::default(),
            vmonitor: None,
            last_rx_ms: 0,
            controlled: BTreeMap::new(),
            floor: Floor::fresh(),
            next_enter_ord: 1,
            pressed: HeldState::default(),
            local_pressed: HeldState::default(),
            home: PxPoint::default(),
            probe: SessionProbe::default(),
            enter_sum: PxVector::default(),
            local_pos: None,
            inject_blocked_until_ms: 0,
        }
    }

    /// The current phase.
    pub fn phase(&self) -> ControlPhase {
        self.phase
    }

    /// The phase plus the in-leg set mapped to the snapshot's
    /// [`ControlState`] (ADR 0013: `Remote` with in-legs is `Mutual`).
    pub fn control_state(&self) -> ControlState {
        match self.phase {
            ControlPhase::Remote { target, .. } if !self.controlled.is_empty() => {
                ControlState::Mutual {
                    controlling: target,
                    controlled_by: self.first_leg(),
                }
            }
            ControlPhase::Remote { target, .. } => ControlState::Controlling(target),
            ControlPhase::Entering { target, .. } if !self.controlled.is_empty() => {
                ControlState::Mutual {
                    controlling: target,
                    controlled_by: self.first_leg(),
                }
            }
            ControlPhase::Entering { target, .. } => ControlState::Entering(target),
            ControlPhase::Local if !self.controlled.is_empty() => {
                ControlState::ControlledBy(self.first_leg())
            }
            ControlPhase::Local => ControlState::Local,
        }
    }

    /// The virtual cursor in the live `Remote` target's space.
    /// Meaningless in every other phase.
    pub fn vpos(&self) -> PxPoint {
        self.vpos
    }

    /// The session tag of the outgoing leg (or in-flight `Enter`) naming
    /// `peer` — `Entering`/`Remote` targets and a pending hop's target.
    /// `None` when the outgoing side holds nothing to it.
    pub fn out_leg_session(&self, peer: DeviceId) -> Option<u32> {
        match self.phase {
            ControlPhase::Entering {
                target, session, ..
            } if target == peer => Some(session),
            ControlPhase::Remote {
                target, session, ..
            } if target == peer => Some(session),
            ControlPhase::Remote {
                pending: Some(p), ..
            } if p.target == peer => Some(p.session),
            _ => None,
        }
    }

    /// The session tag of the inbound leg `peer` controls us on
    /// (ADR 0011: every leg). `None` when it holds none.
    pub fn in_leg_session(&self, peer: DeviceId) -> Option<u32> {
        self.controlled.get(&peer).map(|leg| leg.session)
    }

    /// Where the cursor of the inbound leg `peer` holds is on our screens.
    pub fn in_leg_pos(&self, peer: DeviceId) -> Option<PxPoint> {
        self.controlled.get(&peer).map(|leg| leg.pos)
    }

    /// The local OS has already seen a release of this button, though the
    /// hand still holds it: a `Remote` return need not make up for it.
    pub fn released_here(&mut self, button: MouseButton) {
        self.local_pressed.buttons.remove(&button);
    }

    /// The floor ruling for our `Remote` leg (ADR 0011), or `None`
    /// outside `Remote` — the snapshot's floor surface.
    pub fn remote_floor(&self) -> Option<RemoteFloor> {
        match self.phase {
            ControlPhase::Remote { floor, .. } => Some(floor),
            _ => None,
        }
    }

    /// The number of live `ControlledBy` legs (ADR 0011) — for the
    /// snapshot and tests; 0 with no in-legs.
    pub fn controlled_count(&self) -> usize {
        self.controlled.len()
    }

    /// The devices holding an inbound leg on us — "who is inside my
    /// screen", in id order (the strip's controlled-side dots).
    pub fn in_leg_peers(&self) -> Vec<DeviceId> {
        self.controlled.keys().copied().collect()
    }

    /// When a visitor did something here last; `None` without any.
    pub fn last_visit_ms(&self) -> Option<u64> {
        let legs = self.controlled.values();
        legs.map(|leg| leg.last_active_ms).max()
    }

    /// Who holds the floor while in-legs live (ADR 0011): the local
    /// user (`None`) or one session's device. `None`-equivalent with no
    /// in-legs — `Local` reads as the resting state.
    pub fn floor_holder(&self) -> Option<DeviceId> {
        match self.floor.holder {
            FloorHolder::Leg(peer) if !self.controlled.is_empty() => Some(peer),
            _ => None,
        }
    }

    /// Round trips measured on the live `Remote` leg so far (P3-T10);
    /// all zero outside `Remote`.
    pub fn probe_summary(&self) -> ProbeSummary {
        self.probe.summary()
    }

    /// A resolved edge crossing (§1.10's trigger output): `target` is the
    /// device entered and `entry` the landing point in its space. `at` is
    /// the local cursor position at fire time — remembered as the exit
    /// point for ends that carry no mapped re-entry. A crossing to
    /// `self_id` while `Remote` is the homeward path back to `Local`; a
    /// crossing to the current target is a no-op, and a second crossing
    /// while one `Enter` is outstanding is ignored (§1.7).
    pub fn on_crossing(
        &mut self,
        target: DeviceId,
        entry: PxPoint,
        at: PxPoint,
        now_ms: u64,
    ) -> Vec<ControlAction> {
        match self.phase {
            ControlPhase::Local => {
                if target == self.self_id {
                    return Vec::new();
                }
                self.home = at;
                self.enter_sum = PxVector::default();
                let session = self.alloc_session();
                self.phase = ControlPhase::Entering {
                    target,
                    session,
                    entry,
                    deadline_ms: now_ms.saturating_add(ENTER_DEADLINE_MS),
                };
                self.open_enter(target, session, entry)
            }
            ControlPhase::Remote {
                target: live,
                session,
                pending: None,
                floor,
            } => {
                if target == self.self_id {
                    // Homeward crossing: leave the target and restore the
                    // cursor at the mapped re-entry point.
                    self.end_remote(entry, true)
                } else if target == live {
                    // A second link pointing at the live target: never
                    // re-`Enter` it (§1.7).
                    Vec::new()
                } else {
                    let hop = self.alloc_session();
                    let pending = PendingEnter {
                        target,
                        session: hop,
                        entry,
                        deadline_ms: now_ms.saturating_add(ENTER_DEADLINE_MS),
                    };
                    self.phase = ControlPhase::Remote {
                        target: live,
                        session,
                        pending: Some(pending),
                        floor,
                    };
                    self.open_enter(target, hop, entry)
                }
            }
            // Homeward while the `Enter` still handshakes cancels the
            // attempt — the deadline path's shape minus the notice: the
            // `Leave` aborts a leg the peer may already have granted.
            // ADR 0013: `Entering` with in-legs reports `Mutual`, so a
            // retreat has to land here too, not be swallowed.
            ControlPhase::Entering {
                target: attempt,
                session,
                ..
            } if target == self.self_id => {
                self.phase = ControlPhase::Local;
                let mut actions = vec![Self::send(attempt, InputMessage::Leave { session })];
                actions.extend(self.cancel_entering());
                actions
            }
            // Entering toward another target, or a hop already in
            // flight: at most one `Enter` is outstanding at a time.
            // `ControlledBy` no longer blocks a crossing (ADR 0013):
            // while in-legs live the `Local` arm still fires and opens
            // its own `Enter`.
            _ => Vec::new(),
        }
    }

    /// An ordered input message arrived from `from` (§1.1). `opened`
    /// tells which channel carried it: `true` is the channel we opened
    /// (our outgoing leg's), `false` the one the peer opened (its leg's).
    /// The channel — not the session tag — picks a direction, because
    /// under mutual control both legs can carry the same tag (ADR 0013).
    /// Session tags are checked everywhere: a message naming a session
    /// or peer that is not the live leg is dropped untouched (I8).
    pub fn on_input(
        &mut self,
        from: DeviceId,
        msg: &InputMessage,
        opened: bool,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        match *msg {
            // An `Enter` is only meaningful on the channel the peer
            // opened into us: one on our own outbound channel is a
            // protocol violation and is dropped (ADR 0013).
            InputMessage::Enter { .. } if !opened => self.answer_enter(from, msg, now_ms, ctx),
            InputMessage::EnterAnswer { session, answer } if opened => {
                self.on_answer(from, session, answer, now_ms, ctx)
            }
            InputMessage::Leave { session } => self.on_leave(from, session, opened, ctx),
            InputMessage::Ping {
                session,
                seq,
                sent_ms,
            } if !opened => {
                if self.in_leg_session(from) == Some(session) {
                    // Keepalives refresh the lease but never the
                    // real-activity stamp a floor handoff reads (ADR
                    // 0011): a pinging-but-silent controller is idle.
                    if let Some(leg) = self.controlled.get_mut(&from) {
                        leg.last_rx_ms = now_ms;
                    }
                    // The Pong copies the Ping's session tag (and `seq`/
                    // `sent_ms`) verbatim: the controller drops any Pong
                    // whose tag is not its live leg (I8), so an echo
                    // under another tag would never refresh its lease.
                    vec![Self::send_in(
                        from,
                        InputMessage::Pong {
                            session,
                            seq,
                            sent_ms,
                        },
                    )]
                } else {
                    Vec::new()
                }
            }
            InputMessage::Pong {
                session,
                seq,
                sent_ms,
            } if opened => {
                // Only the live leg's own tag refreshes its lease — a
                // pong from a pending hop naming a different tag must
                // not mask silence on the leg we are driving.
                let ControlPhase::Remote {
                    target, session: s, ..
                } = self.phase
                else {
                    return Vec::new();
                };
                if target != from || s != session {
                    return Vec::new();
                }
                // Any Pong on the live leg refreshes the lease, measured
                // or not; only the controller's own pings are measured.
                self.last_rx_ms = now_ms;
                self.probe
                    .record(seq, sent_ms, now_ms)
                    .map(|rtt_ms| ControlAction::RttSample { peer: from, rtt_ms })
                    .into_iter()
                    .collect()
            }
            InputMessage::Fault { session, kind } if opened => {
                self.on_fault(from, session, kind, ctx)
            }
            InputMessage::Key {
                session,
                scan_code,
                vk,
                extended,
                down,
            } if !opened => {
                // ADR 0011: only the floor holder's keys are injected; a
                // guest's drop at the door so nothing can get stuck.
                if !self.controlled_leg_active(from, session, now_ms, true) {
                    return Vec::new();
                }
                if self.floor.holder != FloorHolder::Leg(from) {
                    return Vec::new();
                }
                vec![ControlAction::Inject(InputEvent::Key {
                    scan_code,
                    vk,
                    extended,
                    down,
                })]
            }
            InputMessage::Button {
                session,
                button,
                down,
                x,
                y,
            } if !opened => {
                if !self.controlled_leg_active(from, session, now_ms, true) {
                    return Vec::new();
                }
                let Some(button) = button_from_code(button) else {
                    return Vec::new();
                };
                if self.floor.holder != FloorHolder::Leg(from) {
                    return Vec::new();
                }
                vec![ControlAction::Inject(InputEvent::MouseButton {
                    button,
                    down,
                    x,
                    y,
                })]
            }
            InputMessage::Wheel { session, dx, dy } if !opened => {
                if !self.controlled_leg_active(from, session, now_ms, true) {
                    return Vec::new();
                }
                if self.floor.holder != FloorHolder::Leg(from) {
                    return Vec::new();
                }
                vec![ControlAction::Inject(InputEvent::Wheel { dx, dy })]
            }
            // The target's floor ruling for our `Remote` leg (ADR 0011):
            // `Active` keeps injecting on it; a guest's input is dropped
            // there but its sprite still moves. A late ruling for a dead
            // session tag drops untouched (I8).
            InputMessage::Floor {
                session,
                active,
                holder,
            } if opened => {
                let ControlPhase::Remote {
                    target,
                    session: s,
                    floor,
                    ..
                } = &mut self.phase
                else {
                    return Vec::new();
                };
                if *target != from || *s != session {
                    return Vec::new();
                }
                self.last_rx_ms = now_ms;
                let next = if active || holder == Some(self.self_id) {
                    RemoteFloor::Active
                } else {
                    match holder {
                        None => RemoteFloor::GuestLocal,
                        Some(peer) => RemoteFloor::GuestPeer(peer),
                    }
                };
                if *floor == next {
                    return Vec::new();
                }
                let was_active = *floor == RemoteFloor::Active;
                *floor = next;
                match (was_active, next) {
                    (true, RemoteFloor::GuestLocal | RemoteFloor::GuestPeer(_)) => {
                        vec![ControlAction::EmitNotice(Notice::FloorChanged {
                            holder_name: match next {
                                RemoteFloor::GuestLocal => ctx.peer_name(&from),
                                RemoteFloor::GuestPeer(peer) => ctx.peer_name(&peer),
                                RemoteFloor::Active => String::new(),
                            },
                        })]
                    }
                    // The handoff notice promised control "comes back
                    // when they pause" — say so when it does.
                    (false, RemoteFloor::Active) => {
                        vec![ControlAction::EmitNotice(Notice::FloorRegained {
                            target_name: ctx.peer_name(&from),
                        })]
                    }
                    _ => Vec::new(),
                }
            }
            // The `Hello` exchange is the channel acceptor's business;
            // a direction-mismatched message (an `EnterAnswer` or
            // in-leg input arriving on the wrong channel) is dropped.
            _ => Vec::new(),
        }
    }

    /// A motion datagram arrived from `from` (§1.1). Only a live
    /// `ControlledBy` leg accepts them: wrong session or a sequence that
    /// is not newer than the last one seen is a stale drop (I8). Floor
    /// rules (ADR 0013/0011): the holder's motion is injected; a guest's
    /// motion moves its sprite and may take the floor — handoff when
    /// the holder has been idle `HANDOFF_IDLE_MS` and the hold
    /// `HANDOFF_HOLD_MS` has expired, earliest entry winning ties.
    pub fn on_motion(
        &mut self,
        from: DeviceId,
        motion: MotionDatagram,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        let Some(leg) = self.controlled.get_mut(&from) else {
            return Vec::new();
        };
        if leg.session != motion.session {
            return Vec::new();
        }
        if leg.motion_in_seq.is_some_and(|last| motion.seq <= last) {
            return Vec::new();
        }
        leg.motion_in_seq = Some(motion.seq);
        leg.last_rx_ms = now_ms;
        leg.last_active_ms = now_ms;
        leg.pos = PxPoint {
            x: motion.x,
            y: motion.y,
        };
        if self.floor.holder == FloorHolder::Leg(from) {
            // The holder's name label tracks the real cursor, so the
            // sprite set follows every injected move (the overlay
            // coalesces bursts to the newest set).
            return vec![
                ControlAction::Inject(InputEvent::MouseMove {
                    x: motion.x,
                    y: motion.y,
                }),
                self.sync_guests(ctx),
            ];
        }
        let mut actions = self.take_floor(FloorHolder::Leg(from), now_ms, ctx);
        if actions.is_empty() {
            // Still a guest: just move its sprite.
            return vec![self.sync_guests(ctx)];
        }
        // Won the floor: this motion is the first injected position.
        actions.push(ControlAction::Inject(InputEvent::MouseMove {
            x: motion.x,
            y: motion.y,
        }));
        actions
    }

    /// A local capture event (§1.11): keys and buttons mirror into
    /// `pressed` always and into `local_pressed` while capture is
    /// `Observe`. While `Remote`, keys, buttons and wheel are forwarded
    /// to the live target and raw deltas accumulate into `vpos`, clamped
    /// to the target's monitor union (§1.9). Deltas while `Entering` are
    /// never folded — `vpos` anchors at `entry` on `Granted`. While
    /// While controlled and not `Remote`, any physical input takes the
    /// floor to `Local` at once (ADR 0011 — the local user always wins)
    /// and the outgoing holder's injected keys are released first.
    pub fn on_local_input(
        &mut self,
        event: InputEvent,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        // ADR 0011: physical input on the target preempts the floor at
        // once — no hold or idle gate — and holds it while in use. ADR
        // 0013: the local user competes for the local floor only while
        // the outgoing side is `Local`/`Entering`; while `Remote` our
        // input is committed to the outgoing leg and the local floor
        // defers to the incoming holder.
        let mut preempt =
            if !self.controlled.is_empty() && !matches!(self.phase, ControlPhase::Remote { .. }) {
                self.floor.local_active_ms = Some(now_ms);
                if self.floor.holder != FloorHolder::Local {
                    self.set_floor(FloorHolder::Local, now_ms, ctx)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
        preempt.extend(self.forward_local_input(event, ctx));
        preempt
    }

    /// The phase-dispatch half of [`ControlMachine::on_local_input`]:
    /// held-set mirrors plus `Remote` forwarding.
    fn forward_local_input(
        &mut self,
        event: InputEvent,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        match event {
            InputEvent::Key {
                scan_code,
                vk,
                extended,
                down,
            } => {
                let key = HeldKey {
                    scan_code,
                    vk,
                    extended,
                };
                if down {
                    self.pressed.keys.insert(key);
                } else {
                    self.pressed.keys.remove(&key);
                }
                match self.phase {
                    ControlPhase::Remote {
                        target, session, ..
                    } => vec![Self::send(
                        target,
                        InputMessage::Key {
                            session,
                            scan_code,
                            vk,
                            extended,
                            down,
                        },
                    )],
                    _ => {
                        if down {
                            self.local_pressed.keys.insert(key);
                        } else {
                            self.local_pressed.keys.remove(&key);
                        }
                        Vec::new()
                    }
                }
            }
            InputEvent::MouseButton { button, down, .. } => {
                if down {
                    self.pressed.buttons.insert(button);
                } else {
                    self.pressed.buttons.remove(&button);
                }
                match self.phase {
                    ControlPhase::Remote {
                        target, session, ..
                    } => vec![Self::send(
                        target,
                        InputMessage::Button {
                            session,
                            button: button_code(button),
                            down,
                            x: self.vpos.x,
                            y: self.vpos.y,
                        },
                    )],
                    _ => {
                        if down {
                            self.local_pressed.buttons.insert(button);
                        } else {
                            self.local_pressed.buttons.remove(&button);
                        }
                        Vec::new()
                    }
                }
            }
            InputEvent::Wheel { dx, dy } => match self.phase {
                ControlPhase::Remote {
                    target, session, ..
                } => vec![Self::send(target, InputMessage::Wheel { session, dx, dy })],
                _ => Vec::new(),
            },
            InputEvent::MouseDelta { dx, dy } => match self.phase {
                ControlPhase::Remote { target, .. } => {
                    let moved = PxPoint {
                        x: self.vpos.x.saturating_add(dx),
                        y: self.vpos.y.saturating_add(dy),
                    };
                    self.anchor_vpos(target, moved, ctx);
                    vec![ControlAction::SendMotion(self.vpos)]
                }
                ControlPhase::Entering { .. } => {
                    // Buffered, not dropped: folded into `vpos` at the
                    // grant so the crossing lands where the hand is.
                    self.enter_sum.dx = self.enter_sum.dx.saturating_add(dx);
                    self.enter_sum.dy = self.enter_sum.dy.saturating_add(dy);
                    Vec::new()
                }
                _ => Vec::new(),
            },
            // Absolute positions are the edge trigger's input, not the
            // machine's; `vpos` is driven by raw deltas only. The last
            // physical position is remembered for cursor restores — but
            // only while the cursor is up: `HideCursor` parks the OS
            // cursor and its `SetCursorPos` (plus physical drift from
            // the park point) reports real `MouseMove`s, so a hidden
            // cursor's positions would seed a restore with the park
            // spot instead of the hand's spot.
            InputEvent::MouseMove { x, y } => {
                let cursor_hidden =
                    self.controlled.is_empty() && !matches!(self.phase, ControlPhase::Local);
                if !cursor_hidden {
                    self.local_pos = Some(PxPoint { x, y });
                }
                Vec::new()
            }
        }
    }

    /// The link to `peer` dropped (`ControlDown`, §1.12). Per-peer and
    /// fail open, ending every leg the link carried — a dead `Remote`
    /// target ends the session with the restore path (a pending hop
    /// survives as `Entering`), a dead pending target cancels only the
    /// hop, and a dead controller's leg ends with `release_all`. For a
    /// single channel's death see [`ControlMachine::on_channel_down`].
    pub fn on_link_down(&mut self, peer: DeviceId, ctx: &ControlInputs<'_>) -> Vec<ControlAction> {
        let mut actions = self.out_link_down(peer, ctx);
        if self.controlled.contains_key(&peer) {
            actions.extend(self.end_leg(peer, false, ctx));
        }
        actions
    }

    /// One input channel to `peer` died (`InputDown`, §1.12): only the
    /// leg it carried ends — `outbound` ends our side's attempt or
    /// `Remote` leg, `!outbound` the peer's leg on us. ADR 0013: the
    /// other direction may still be live and keeps running.
    pub fn on_channel_down(
        &mut self,
        peer: DeviceId,
        outbound: bool,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        if outbound {
            self.out_link_down(peer, ctx)
        } else if self.controlled.contains_key(&peer) {
            self.end_leg(peer, false, ctx)
        } else {
            Vec::new()
        }
    }

    /// The outgoing half of a link or channel teardown: a dead `Entering`
    /// or hop target cancels the attempt with a refusal notice; a dead
    /// `Remote` target ends the leg fail open.
    fn out_link_down(&mut self, peer: DeviceId, ctx: &ControlInputs<'_>) -> Vec<ControlAction> {
        match self.phase {
            ControlPhase::Entering { target, .. } if target == peer => {
                self.phase = ControlPhase::Local;
                let mut actions = vec![ControlAction::EmitNotice(Notice::ControlRefused {
                    peer_name: ctx.peer_name(&peer),
                })];
                actions.extend(self.cancel_entering());
                actions
            }
            ControlPhase::Remote {
                target, pending, ..
            } => {
                if target == peer {
                    // The dead target's release path runs; a pending hop
                    // continues (§1.7).
                    return self.drop_remote_leg(self.home, false);
                }
                if let Some(p) = pending
                    && p.target == peer
                {
                    self.clear_pending();
                    // No Leave: the link is dead, like the live leg's
                    // `send_leave = false` above — an orderly Leave is
                    // only sent when a path might still carry it.
                    return vec![ControlAction::EmitNotice(Notice::ControlRefused {
                        peer_name: ctx.peer_name(&p.target),
                    })];
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// The layout was replaced (`LayoutSync` adopted or a host edit).
    /// A layout that drops the in-use link ends the session leg that
    /// used it (§1.12, the phase-2 deferred edge case); a dropped hop
    /// link cancels only the pending `Enter`. Each direction is checked
    /// on its own (ADR 0013): the in-leg set ends when no member's link
    /// leads into us, whatever the outgoing side is doing.
    pub fn on_layout(&mut self, ctx: &ControlInputs<'_>) -> Vec<ControlAction> {
        let mut actions = match self.phase {
            ControlPhase::Entering {
                target, session, ..
            } if !self.link_into(ctx, target) => {
                self.phase = ControlPhase::Local;
                let mut actions = vec![
                    Self::send(target, InputMessage::Leave { session }),
                    ControlAction::EmitNotice(Notice::ControlRefused {
                        peer_name: ctx.peer_name(&target),
                    }),
                ];
                actions.extend(self.cancel_entering());
                actions
            }
            ControlPhase::Remote {
                target, pending, ..
            } => {
                if !self.link_into(ctx, target) {
                    let mut actions = self.drop_remote_leg(self.home, true);
                    // The hop survives as `Entering` only while its own
                    // link still admits it.
                    if let ControlPhase::Entering {
                        target: hop,
                        session: hop_session,
                        ..
                    } = self.phase
                        && !self.link_into(ctx, hop)
                    {
                        self.phase = ControlPhase::Local;
                        actions.push(Self::send(
                            hop,
                            InputMessage::Leave {
                                session: hop_session,
                            },
                        ));
                        actions.push(ControlAction::EmitNotice(Notice::ControlRefused {
                            peer_name: ctx.peer_name(&hop),
                        }));
                        // drop_remote_leg re-hid the cursor for the
                        // hop's Entering; the cancel has to show it.
                        actions.extend(self.cancel_entering());
                    }
                    actions
                } else if let Some(p) = pending
                    && !self.link_into(ctx, p.target)
                {
                    self.clear_pending();
                    vec![
                        Self::send(p.target, InputMessage::Leave { session: p.session }),
                        ControlAction::EmitNotice(Notice::ControlRefused {
                            peer_name: ctx.peer_name(&p.target),
                        }),
                    ]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        };
        // The in-use-link check is target-level (ADR 0010): no member's
        // link leads into us, so every inbound leg is invalid.
        if !self.controlled.is_empty() && !self.link_into(ctx, self.self_id) {
            actions.extend(self.end_all_legs(true, ctx));
        }
        actions
    }

    /// A device reported new monitors (§1.9): while `Remote` on that
    /// device, `vpos` re-clamps to its new monitor union; if the monitor
    /// that held `vpos` is gone the session ends, fail open. Other
    /// devices' reports and the `ControlledBy` side are unaffected — the
    /// controller owns `vpos`. An `Entering` attempt is not re-validated
    /// here: a `Granted` anchors `vpos` against the new map anyway, and
    /// the deadline bounds the stale-map window.
    pub fn on_displays(&mut self, device: DeviceId, ctx: &ControlInputs<'_>) -> Vec<ControlAction> {
        let ControlPhase::Remote { target, .. } = self.phase else {
            return Vec::new();
        };
        if target != device {
            return Vec::new();
        }
        let monitors = monitors_of(ctx.displays, &layout_device(target));
        // Still inside some monitor: keep going, refreshing the anchor.
        if let Some(m) = monitors.iter().find(|m| m.rect.contains(self.vpos)) {
            self.vmonitor = Some(m.id.clone());
            return Vec::new();
        }
        // `vpos` fell outside every monitor. If its monitor is gone the
        // session ends; if the monitor only shrank, re-clamp (§1.9).
        let anchor_gone = self
            .vmonitor
            .as_ref()
            .is_some_and(|id| !monitors.iter().any(|m| m.id == *id));
        if !anchor_gone && let Some(clamped) = clamp_to_union(monitors, self.vpos) {
            self.vpos = clamped;
            self.vmonitor = monitors
                .iter()
                .find(|m| m.rect.contains(clamped))
                .map(|m| m.id.clone());
            return vec![ControlAction::SendMotion(clamped)];
        }
        self.drop_remote_leg(self.home, true)
    }

    /// `sharing_paused` toggled (§1.7): turning it on ends the live
    /// session in both directions, fail open. Turning it off does not
    /// restart anything — a fresh crossing is needed.
    pub fn on_sharing_paused(&mut self, paused: bool) -> Vec<ControlAction> {
        if paused { self.end_all() } else { Vec::new() }
    }

    /// Consent changed (I9): control is accepted only while the target
    /// allows it, so turning "allow control" off — globally (`None`) or
    /// for one controller — ends every `ControlledBy` leg it no longer
    /// covers, fail open, with an orderly `Leave`.
    pub fn on_consent_revoked(
        &mut self,
        peer: Option<DeviceId>,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        match peer {
            None if !self.controlled.is_empty() => self.end_all_legs(true, ctx),
            Some(p) if self.controlled.contains_key(&p) => self.end_leg(p, true, ctx),
            _ => Vec::new(),
        }
    }

    /// The injector returned `InputError::Blocked` (§1.5): a
    /// device-level condition (secure desktop, UIPI), so on the
    /// `ControlledBy` side EVERY leg ends — a session set is no good
    /// where nothing can be injected. Each controller is told with
    /// `Fault{InjectionBlocked}` (§1.7). The outgoing leg is unaffected:
    /// its injections happen on the target (ADR 0013).
    pub fn on_inject_blocked(&mut self, now_ms: u64) -> Vec<ControlAction> {
        if self.controlled.is_empty() {
            return Vec::new();
        }
        // Refuse `Enter`s for a window: whatever ate the input (an
        // elevated foreground, a secure desktop) is likely still up,
        // and a granted-but-eaten leg is what stutters.
        self.inject_blocked_until_ms = now_ms.saturating_add(INJECT_BLOCK_COOLDOWN_MS);
        let mut actions: Vec<ControlAction> = self
            .controlled
            .iter()
            .map(|(controller, leg)| {
                Self::send_in(
                    *controller,
                    InputMessage::Fault {
                        session: leg.session,
                        kind: FaultKind::InjectionBlocked,
                    },
                )
            })
            .collect();
        self.controlled.clear();
        self.floor = Floor::fresh();
        actions.extend([
            ControlAction::ReleaseAll,
            ControlAction::SyncGuests(Vec::new()),
        ]);
        actions.extend(self.cursor_after_in_legs());
        actions
    }

    /// The panic hotkey matched (I2): the hook already restored local
    /// input; the machine ends every session leg and notifies the peers.
    pub fn on_panic(&mut self) -> Vec<ControlAction> {
        self.end_all()
    }

    /// The room's host changed or the room left (§1.12): every session
    /// ends — release on both sides, input restored.
    pub fn on_host_changed(&mut self) -> Vec<ControlAction> {
        self.end_all()
    }

    /// A session or power event landed (§1.14: lock, suspend, remote
    /// switch): every session ends, fail open.
    pub fn on_session_event(&mut self) -> Vec<ControlAction> {
        let actions = self.end_all();
        // Keys released on the secure desktop never reach capture: the
        // Win of Win+L would otherwise ride the next `Enter.held_mods`
        // and stay pressed on the target.
        self.pressed = HeldState::default();
        self.local_pressed = HeldState::default();
        actions
    }

    /// Periodic tick: `Enter` deadlines and the `SESSION_LEASE_MS`
    /// silence bound (§1.7). A dead `Remote` leg runs the release path
    /// and a pending hop continues as `Entering`; a dead pending or
    /// entering attempt just cancels with a notice — never swallowed.
    pub fn tick(&mut self, now_ms: u64, ctx: &ControlInputs<'_>) -> Vec<ControlAction> {
        let mut actions = match self.phase {
            ControlPhase::Entering {
                target,
                session,
                deadline_ms,
                ..
            } if now_ms >= deadline_ms => {
                self.phase = ControlPhase::Local;
                let mut actions = vec![
                    Self::send(target, InputMessage::Leave { session }),
                    ControlAction::EmitNotice(Notice::ControlRefused {
                        peer_name: ctx.peer_name(&target),
                    }),
                ];
                actions.extend(self.cancel_entering());
                actions
            }
            ControlPhase::Remote { pending, .. } => {
                if now_ms.saturating_sub(self.last_rx_ms) >= SESSION_LEASE_MS {
                    // The live leg went silent; a pending hop continues.
                    self.drop_remote_leg(self.home, true)
                } else if let Some(p) = pending
                    && now_ms >= p.deadline_ms
                {
                    self.clear_pending();
                    vec![
                        Self::send(p.target, InputMessage::Leave { session: p.session }),
                        ControlAction::EmitNotice(Notice::ControlRefused {
                            peer_name: ctx.peer_name(&p.target),
                        }),
                    ]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        };
        // Per-leg lease (§1.7): a silent leg ends alone; the others
        // keep their sessions — and the outgoing leg keeps its own.
        let dead: Vec<DeviceId> = self
            .controlled
            .iter()
            .filter(|(_, leg)| now_ms.saturating_sub(leg.last_rx_ms) >= SESSION_LEASE_MS)
            .map(|(peer, _)| *peer)
            .collect();
        for peer in dead {
            actions.extend(self.end_leg(peer, true, ctx));
        }
        actions
    }

    /// Everything the machine holds is dropped: phase, cursor state and
    /// both held-set mirrors. For leaving the room entirely.
    pub fn reset(&mut self) {
        *self = Self::new(self.self_id);
    }

    /// Allocates the next controller-side session id.
    fn alloc_session(&mut self) -> u32 {
        let session = self.next_session;
        self.next_session = self.next_session.wrapping_add(1);
        session
    }

    /// A `SendInputMsg` action to `to` on the channel we opened — the
    /// outgoing leg's (`Enter`s, out-leg `Leave`s, forwarded input).
    fn send(to: DeviceId, msg: InputMessage) -> ControlAction {
        ControlAction::SendInputMsg {
            to,
            msg,
            inbound: false,
        }
    }

    /// A `SendInputMsg` action to `to` on the channel the peer opened
    /// — the inbound leg's (answers, keepalives, floor rulings, in-leg
    /// `Leave`s). Under mutual control the session tag alone cannot
    /// pick the channel (ADR 0013).
    fn send_in(to: DeviceId, msg: InputMessage) -> ControlAction {
        ControlAction::SendInputMsg {
            to,
            msg,
            inbound: true,
        }
    }

    /// The actions that open an `Enter` attempt on `target`: the link
    /// (§1.13), the input channel, then the `Enter` itself carrying the
    /// live forwarded modifier set (§1.11).
    fn open_enter(&self, target: DeviceId, session: u32, entry: PxPoint) -> Vec<ControlAction> {
        let mut actions = Vec::new();
        // Hide the local cursor for the whole handshake (capture
        // stays `Observe`, so it still tracks physically): the
        // alternative is the OS cursor visibly pinned at the edge
        // for the grant's round trip — the alpha's "wall then
        // drag". Already hidden for a hop; idempotent there. ADR
        // 0013: while an in-leg lives the cursor belongs to its
        // sprite — the outgoing `Enter` leaves it alone. It swallows
        // the hand instead: the OS cursor it would drag to the edge is
        // the peer's sprite, and physical movement would fight the
        // remote's injections for the handshake window.
        if self.controlled.is_empty() {
            actions.push(ControlAction::HideCursor);
        } else {
            actions.push(ControlAction::SetCapture(CaptureMode::Swallow));
        }
        actions.extend([
            ControlAction::EnsurePeerLink(target),
            ControlAction::OpenInput(target),
            Self::send(
                target,
                InputMessage::Enter {
                    session,
                    x: entry.x,
                    y: entry.y,
                    held_mods: self.held_mods(),
                },
            ),
        ]);
        actions
    }

    /// The `MOD_*` bits of the modifiers in `pressed` — the live
    /// forwarded set (§1.11).
    fn held_mods(&self) -> u8 {
        self.pressed
            .keys
            .iter()
            .filter_map(mod_bit)
            .fold(0, |bits, bit| bits | bit)
    }

    /// Whether `peer`/`session` name a live `ControlledBy` leg; refreshes
    /// the leg's lease (and its real-activity stamp when `count_input`)
    /// on a hit — the shared tail of every inbound event arm.
    fn controlled_leg_active(
        &mut self,
        peer: DeviceId,
        session: u32,
        now_ms: u64,
        count_input: bool,
    ) -> bool {
        let Some(leg) = self.controlled.get_mut(&peer) else {
            return false;
        };
        if leg.session != session {
            return false;
        }
        leg.last_rx_ms = now_ms;
        if count_input {
            leg.last_active_ms = now_ms;
        }
        true
    }

    /// The device id of the earliest-entered leg — the one the phase
    /// mirror, the snapshot (ADR 0011).
    fn first_leg(&self) -> DeviceId {
        self.controlled
            .iter()
            .min_by_key(|(_, leg)| leg.entered_ord)
            .map(|(peer, _)| *peer)
            .unwrap_or(self.self_id)
    }

    /// Whether the floor may move to `who` at `now_ms`, per ADR 0011:
    /// the holder keeps it while it has been active inside
    /// [`HANDOFF_IDLE_MS`], and any holder — idle or not — keeps it for
    /// [`HANDOFF_HOLD_MS`] after taking it. Earliest entry wins the tie
    /// when two guests are both eligible; the check runs per guest at
    /// its own motion, so `who` takes it the moment the holder has gone
    /// quiet and the hold has run out.
    fn floor_passable(&self, who: FloorHolder, now_ms: u64) -> bool {
        if self.floor.holder == who {
            return true;
        }
        // ADR 0013: while `Remote` the local user's input is committed
        // to the outgoing leg — a `Local` holder is no competitor, so
        // the local floor defers to the incoming holder at once.
        if self.floor.holder == FloorHolder::Local
            && matches!(self.phase, ControlPhase::Remote { .. })
        {
            return true;
        }
        if self
            .floor
            .since_ms
            .is_some_and(|t| now_ms.saturating_sub(t) < HANDOFF_HOLD_MS)
        {
            return false;
        }
        match self.floor.holder {
            FloorHolder::Local => {
                // Local keeps the floor while it is typing/mousing;
                // never-touched is long idle.
                self.floor
                    .local_active_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= HANDOFF_IDLE_MS)
            }
            FloorHolder::Leg(peer) => self
                .controlled
                .get(&peer)
                .is_none_or(|leg| now_ms.saturating_sub(leg.last_active_ms) >= HANDOFF_IDLE_MS),
        }
    }

    /// Tries to move the floor to `who` (ADR 0011): on a change the old
    /// holder's injected held keys/buttons are released first, the new
    /// holder's `held_mods` are seeded into injection, and the ruling
    /// goes out to every session. Returns an empty vec when the floor
    /// stays put.
    fn take_floor(
        &mut self,
        who: FloorHolder,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        if !self.floor_passable(who, now_ms) {
            return Vec::new();
        }
        self.set_floor(who, now_ms, ctx)
    }

    /// Moves the floor to `who` unconditionally — the change half of
    /// [`ControlMachine::take_floor`], also used by the local
    /// preemption that skips the arbitration gates (ADR 0011: the
    /// local user always wins at once).
    fn set_floor(
        &mut self,
        who: FloorHolder,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        let mut actions = Vec::new();
        if let FloorHolder::Leg(_) = self.floor.holder {
            actions.push(ControlAction::ReleaseAll);
        }
        self.floor.holder = who;
        self.floor.since_ms = Some(now_ms);
        if let FloorHolder::Leg(peer) = who
            && let Some(leg) = self.controlled.get(&peer)
        {
            // Spec 3.8: downs for modifiers already held on the
            // controller when it takes the floor, so its next chord
            // arrives intact.
            let held_mods = leg.held_mods;
            for bit in [
                MOD_LSHIFT, MOD_RSHIFT, MOD_LCTRL, MOD_RCTRL, MOD_LALT, MOD_RALT, MOD_LWIN,
                MOD_RWIN,
            ] {
                if held_mods & bit != 0
                    && let Some(key) = held_key_for_mod(bit)
                {
                    actions.push(ControlAction::Inject(InputEvent::Key {
                        scan_code: key.scan_code,
                        vk: key.vk,
                        extended: key.extended,
                        down: true,
                    }));
                }
            }
        }
        actions.extend(self.floor_msgs());
        actions.push(self.sync_guests(ctx));
        actions
    }

    /// Nobody here uses the cursor any more: the local user is on another
    /// PC. The visitor who moved last gets it, where that visitor left
    /// it. It is handed over, not taken, so there is no hold on it.
    fn yield_cursor(&mut self, ctx: &ControlInputs<'_>) -> Vec<ControlAction> {
        let last = self
            .controlled
            .iter()
            .max_by_key(|(_, leg)| leg.last_active_ms);
        let (FloorHolder::Local, Some((peer, at))) =
            (self.floor.holder, last.map(|(peer, leg)| (*peer, leg.pos)))
        else {
            return Vec::new();
        };
        let mut actions = self.set_floor(FloorHolder::Leg(peer), 0, ctx);
        self.floor.since_ms = None;
        actions.push(ControlAction::Inject(InputEvent::MouseMove {
            x: at.x,
            y: at.y,
        }));
        actions
    }

    /// A `Floor` ruling for every live session (ADR 0011): each leg
    /// hears whether it is active and who holds the floor.
    fn floor_msgs(&self) -> Vec<ControlAction> {
        self.controlled
            .iter()
            .map(|(peer, leg)| {
                Self::send_in(
                    *peer,
                    InputMessage::Floor {
                        session: leg.session,
                        active: self.floor.holder == FloorHolder::Leg(*peer),
                        holder: match self.floor.holder {
                            FloorHolder::Local => None,
                            FloorHolder::Leg(p) => Some(p),
                        },
                    },
                )
            })
            .collect()
    }

    /// The guest-sprite set as one `SyncGuests` action (phase-3b
    /// §P3b-C): every in-leg gets a labelled sprite at its position —
    /// the floor holder's is marked so the overlay snaps it onto the
    /// real cursor rather than easing it behind (build-18 owner ask:
    /// the controlled screen shows who is inside it again).
    fn sync_guests(&self, ctx: &ControlInputs<'_>) -> ControlAction {
        let guests = self
            .controlled
            .iter()
            .map(|(peer, leg)| yoink_platform::GuestSprite {
                device: layout_device(*peer),
                name: ctx.peer_name(peer),
                load: None,
                color: yoink_platform::guest_color(&layout_device(*peer)),
                x: leg.pos.x,
                y: leg.pos.y,
                floor: self.floor.holder == FloorHolder::Leg(*peer),
            })
            .collect();
        ControlAction::SyncGuests(guests)
    }

    /// I9 consent, the exact order of §1.8, then the leg joins
    /// `controlled` on grant — `phase` is untouched (ADR 0013:
    /// being controlled no longer precludes controlling). Refusals
    /// answer with the matching `EnterAnswer`. ADR 0011: up to
    /// [`MAX_CONTROLLERS`] legs coexist — a second `Enter` while
    /// already controlled admits another leg instead of `Busy`;
    /// `Busy` remains only at the room's controller cap. A re-`Enter`
    /// from a device that already has a leg replaces it. The new leg
    /// starts as a guest: the `Enter`'s `held_mods` are kept on the
    /// leg and seeded into injection when it takes the floor (spec
    /// 3.8), never before — a guest must inject nothing. The floor
    /// ruling is broadcast to every session after the join.
    fn answer_enter(
        &mut self,
        from: DeviceId,
        enter: &InputMessage,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        let InputMessage::Enter {
            session,
            held_mods,
            x,
            y,
        } = *enter
        else {
            return Vec::new();
        };
        let re_enter = self.controlled.contains_key(&from);
        let answer = if now_ms < self.inject_blocked_until_ms {
            // (1c) injected input was eaten very recently — whatever
            // blocked it is likely still in front; a granted leg would
            // fault straight back (the alpha's Task-Manager stutter).
            Some(EnterAnswer::Refused(Refusal::NotPermitted))
        } else if !re_enter && self.controlled.len() >= MAX_CONTROLLERS {
            // (1b) the room's controller cap is reached (ADR 0011).
            Some(EnterAnswer::Busy)
        } else if !ctx.online.contains(&from) {
            // (2) not an online roster member.
            Some(EnterAnswer::Refused(Refusal::NotPermitted))
        } else if !self.link_into(ctx, self.self_id) {
            // (3) no non-broken link from a room member leads into me
            // (ADR 0010: a hop A→B→C arrives over B's link, so the link
            // need not start at the controller).
            Some(EnterAnswer::Refused(Refusal::NoLink))
        } else if !ctx.allow_control
            || !ctx
                .per_device
                .get(&from)
                .map_or(DevicePermissions::default().allow_control, |p| {
                    p.allow_control
                })
        {
            // (4) the global master or the per-device toggle is off.
            Some(EnterAnswer::Refused(Refusal::NotPermitted))
        } else if ctx.sharing_paused {
            // (5) sharing paused.
            Some(EnterAnswer::Refused(Refusal::Paused))
        } else if ctx.remote_session {
            // (6) running under RDP.
            Some(EnterAnswer::Refused(Refusal::RemoteSession))
        } else {
            None
        };
        match answer {
            Some(answer) => vec![Self::send_in(
                from,
                InputMessage::EnterAnswer { session, answer },
            )],
            None => {
                // The leg joins as a guest: it injects nothing until it
                // takes the floor (ADR 0011). `held_mods` ride along for
                // that moment, its sprite sits at the `Enter` point.
                let entered_ord = self.next_enter_ord;
                self.next_enter_ord = self.next_enter_ord.wrapping_add(1);
                self.controlled.insert(
                    from,
                    GuestLeg {
                        session,
                        last_rx_ms: now_ms,
                        motion_in_seq: None,
                        last_active_ms: now_ms,
                        entered_ord,
                        held_mods,
                        pos: PxPoint { x, y },
                    },
                );
                if self.controlled.len() == 1 {
                    self.floor = Floor::fresh();
                }
                let mut actions = Vec::new();
                // ADR 0013: while our own side hides the cursor
                // (`Entering`/`Remote`), the first in-leg needs it back
                // — the guest's sprite anchors on the real OS cursor.
                if self.controlled.len() == 1 {
                    match self.phase {
                        ControlPhase::Entering { .. } => actions.extend([
                            ControlAction::ShowCursorAt(PxPoint { x, y }),
                            ControlAction::SetCapture(CaptureMode::Swallow),
                        ]),
                        ControlPhase::Remote { .. } => {
                            actions.push(ControlAction::ShowCursorAt(PxPoint { x, y }))
                        }
                        ControlPhase::Local => {}
                    }
                }
                actions.extend([Self::send_in(
                    from,
                    InputMessage::EnterAnswer {
                        session,
                        answer: EnterAnswer::Granted,
                    },
                )]);
                // Rulings go out only once the floor settles — sending
                // the pre-grant state first would flip the new leg
                // guest-then-active and fire a spurious notice on the
                // controller.
                if self.floor.holder == FloorHolder::Leg(from) {
                    // A re-entered leg that already held the floor: the
                    // old session's injected set comes up and the new
                    // `held_mods` are seeded — `set_floor` does both,
                    // then re-sends the rulings itself.
                    actions.extend(self.set_floor(FloorHolder::Leg(from), now_ms, ctx));
                } else {
                    // With no local user present the earliest-entered
                    // leg is active (rule 3): a new leg may unseat only
                    // the local holder, and only while the local user
                    // is idle — displacing another leg still needs a
                    // move (rule 2).
                    if matches!(self.floor.holder, FloorHolder::Local) {
                        actions.extend(self.take_floor(FloorHolder::Leg(from), now_ms, ctx));
                    }
                    // `take_floor` refuses while the local user is
                    // active, and a held `Leg` floor never yields here:
                    // either way the leg still needs its guest ruling
                    // and sprite. `set_floor` already sent both when
                    // the take succeeded.
                    if self.floor.holder != FloorHolder::Leg(from) {
                        actions.extend(self.floor_msgs());
                        actions.push(self.sync_guests(ctx));
                    }
                }
                actions
            }
        }
    }

    /// An `EnterAnswer` on the controller side: grants anchor `vpos` at
    /// the frozen `entry` and start swallowing; refusals and busy land
    /// back on `Observe` with a notice (§1.7). A hop grant leaves the old
    /// target first, then switches.
    fn on_answer(
        &mut self,
        from: DeviceId,
        session: u32,
        answer: EnterAnswer,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        match self.phase {
            ControlPhase::Entering {
                target,
                session: s,
                entry,
                deadline_ms,
            } if target == from && s == session => match answer {
                EnterAnswer::Granted => {
                    self.phase = ControlPhase::Remote {
                        target,
                        session: s,
                        pending: None,
                        floor: RemoteFloor::Active,
                    };
                    self.probe = SessionProbe::new(enter_sent_ms(deadline_ms));
                    // The handshake's buffered motion continues the
                    // crossing instead of being dropped.
                    let landed = PxPoint {
                        x: entry.x.saturating_add(self.enter_sum.dx),
                        y: entry.y.saturating_add(self.enter_sum.dy),
                    };
                    self.enter_sum = PxVector::default();
                    self.anchor_vpos(target, landed, ctx);
                    self.last_rx_ms = now_ms;
                    let mut actions = vec![ControlAction::SetCapture(CaptureMode::Swallow)];
                    // ADR 0013: the cursor hides for our side only while
                    // no in-leg owns it — under mutual control it stays
                    // up as the guest's sprite anchor.
                    if self.controlled.is_empty() {
                        actions.push(ControlAction::HideCursor);
                    }
                    actions.extend(self.yield_cursor(ctx));
                    actions
                }
                EnterAnswer::Busy => {
                    self.phase = ControlPhase::Local;
                    let mut actions = vec![ControlAction::EmitNotice(Notice::ControlBusy {
                        peer_name: ctx.peer_name(&from),
                    })];
                    actions.extend(self.cancel_entering());
                    actions
                }
                EnterAnswer::Refused(_) => {
                    self.phase = ControlPhase::Local;
                    let mut actions = vec![ControlAction::EmitNotice(Notice::ControlRefused {
                        peer_name: ctx.peer_name(&from),
                    })];
                    actions.extend(self.cancel_entering());
                    actions
                }
            },
            ControlPhase::Remote {
                target,
                session: s,
                pending: Some(p),
                ..
            } if p.target == from && p.session == session => match answer {
                EnterAnswer::Granted => {
                    // Leave the old target first, then switch (§1.7).
                    self.phase = ControlPhase::Remote {
                        target: p.target,
                        session: p.session,
                        pending: None,
                        floor: RemoteFloor::Active,
                    };
                    self.anchor_vpos(p.target, p.entry, ctx);
                    self.last_rx_ms = now_ms;
                    let ended = self.close_probe(target, s, enter_sent_ms(p.deadline_ms));
                    vec![
                        Self::send(target, InputMessage::Leave { session: s }),
                        // Reset the writer's motion slot to the new
                        // target's space so no stale position flushes.
                        ControlAction::SendMotion(p.entry),
                        ended,
                    ]
                }
                EnterAnswer::Busy => {
                    self.clear_pending();
                    vec![ControlAction::EmitNotice(Notice::ControlBusy {
                        peer_name: ctx.peer_name(&from),
                    })]
                }
                EnterAnswer::Refused(_) => {
                    self.clear_pending();
                    vec![ControlAction::EmitNotice(Notice::ControlRefused {
                        peer_name: ctx.peer_name(&from),
                    })]
                }
            },
            _ => Vec::new(),
        }
    }

    /// A `Leave` ended the leg the channel it arrived on carries
    /// (`opened`: ours is the outgoing leg's). On our channel it means
    /// the target ending our `Remote` (its own paused/fault path — a
    /// pending hop still continues) or backing out of an unanswered
    /// `Enter`; on the peer's channel it means the controller ending
    /// its `ControlledBy` leg (ADR 0013 — the same session tag can sit
    /// on both legs under mutual control, so only the channel is
    /// authoritative).
    fn on_leave(
        &mut self,
        from: DeviceId,
        session: u32,
        opened: bool,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        if !opened {
            if self
                .controlled
                .get(&from)
                .is_some_and(|leg| leg.session == session)
            {
                return self.end_leg(from, false, ctx);
            }
            return Vec::new();
        }
        match self.phase {
            ControlPhase::Remote {
                target,
                session: s,
                pending,
                ..
            } => {
                if target == from && s == session {
                    return self.drop_remote_leg(self.home, false);
                }
                if let Some(p) = pending
                    && p.target == from
                    && p.session == session
                {
                    self.clear_pending();
                    return vec![ControlAction::EmitNotice(Notice::ControlRefused {
                        peer_name: ctx.peer_name(&from),
                    })];
                }
                Vec::new()
            }
            ControlPhase::Entering {
                target, session: s, ..
            } if target == from && s == session => {
                self.phase = ControlPhase::Local;
                let mut actions = vec![ControlAction::EmitNotice(Notice::ControlRefused {
                    peer_name: ctx.peer_name(&from),
                })];
                actions.extend(self.cancel_entering());
                actions
            }
            _ => Vec::new(),
        }
    }

    /// A `Fault` from a peer: `InjectionBlocked` (the only kind today)
    /// on the live `Remote` leg ends the session with
    /// `Notice::InputBlocked` (§1.7). A fault on an unanswered `Enter`
    /// cancels that attempt.
    fn on_fault(
        &mut self,
        from: DeviceId,
        session: u32,
        kind: FaultKind,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        match kind {
            FaultKind::InjectionBlocked => {}
        }
        match self.phase {
            ControlPhase::Remote {
                target,
                session: s,
                pending,
                ..
            } => {
                if target == from && s == session {
                    let mut actions = vec![ControlAction::EmitNotice(Notice::InputBlocked {
                        peer_name: ctx.peer_name(&from),
                    })];
                    actions.extend(self.drop_remote_leg(self.home, false));
                    return actions;
                }
                if let Some(p) = pending
                    && p.target == from
                    && p.session == session
                {
                    self.clear_pending();
                    return vec![ControlAction::EmitNotice(Notice::InputBlocked {
                        peer_name: ctx.peer_name(&from),
                    })];
                }
                Vec::new()
            }
            ControlPhase::Entering {
                target, session: s, ..
            } if target == from && s == session => {
                self.phase = ControlPhase::Local;
                let mut actions = vec![ControlAction::EmitNotice(Notice::InputBlocked {
                    peer_name: ctx.peer_name(&from),
                })];
                actions.extend(self.cancel_entering());
                actions
            }
            _ => Vec::new(),
        }
    }

    /// Ends the live `Remote` leg but keeps a pending hop alive as
    /// `Entering` (§1.7: a dead `t` mid-pending runs the release path
    /// while the `Enter(u)` still flies — a `Granted(u)` then yields
    /// `Remote{u}`). `send_leave` is false when the peer is already gone.
    fn drop_remote_leg(&mut self, exit: PxPoint, send_leave: bool) -> Vec<ControlAction> {
        let ControlPhase::Remote {
            target,
            session,
            pending,
            ..
        } = self.phase
        else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        if send_leave {
            actions.push(Self::send(target, InputMessage::Leave { session }));
        }
        actions.extend(self.restore_actions(exit));
        actions.push(self.close_probe(target, session, 0));
        self.vmonitor = None;
        match pending {
            Some(p) => {
                self.phase = ControlPhase::Entering {
                    target: p.target,
                    session: p.session,
                    entry: p.entry,
                    deadline_ms: p.deadline_ms,
                };
                self.enter_sum = PxVector::default();
                // The restore above re-showed the cursor; the hop's own
                // handshake keeps it hidden like any `Entering` — unless
                // an in-leg owns it now (ADR 0013: then it stays up and
                // the hand swallows instead of dragging it).
                if self.controlled.is_empty() {
                    actions.push(ControlAction::HideCursor);
                } else {
                    actions.push(ControlAction::SetCapture(CaptureMode::Swallow));
                }
            }
            None => self.phase = ControlPhase::Local,
        }
        actions
    }

    /// Ends an unanswered `Enter`: the hidden cursor reappears where
    /// the hand went — the last physical position plus the buffered
    /// push, the same fold the grant applies to `vpos`. A refusal while
    /// pushing an edge drops the cursor on that edge, not at the park
    /// point. While an in-leg lives the cursor was never hidden and
    /// the `Enter`'s swallow releases instead (ADR 0013).
    fn cancel_entering(&mut self) -> Vec<ControlAction> {
        let at = self.local_pos.unwrap_or(self.home);
        let at = PxPoint {
            x: at.x.saturating_add(self.enter_sum.dx),
            y: at.y.saturating_add(self.enter_sum.dy),
        };
        self.enter_sum = PxVector::default();
        if !self.controlled.is_empty() {
            return vec![ControlAction::SetCapture(CaptureMode::Observe)];
        }
        vec![ControlAction::ShowCursorAt(at)]
    }

    /// The local cursor's home position after the last `ControlledBy`
    /// leg ends: where the capture last saw it physically. Injections
    /// move the OS cursor, never this, so the controlled PC's pointer
    /// snaps back to where its own mouse left it.
    fn restore_cursor_action(&self) -> Option<ControlAction> {
        self.local_pos
            .map(|at| ControlAction::Inject(InputEvent::MouseMove { x: at.x, y: at.y }))
    }

    /// What the cursor and capture do when the last in-leg ends (ADR
    /// 0013): `Remote` keeps the swallow and ownership returns hidden;
    /// `Entering` re-hides but releases the swallow — no in-leg is left
    /// to fight the hand for the shared cursor; `Local` injects the OS
    /// cursor back to the physical point the capture last saw.
    fn cursor_after_in_legs(&self) -> Vec<ControlAction> {
        match self.phase {
            ControlPhase::Remote { .. } => vec![ControlAction::HideCursor],
            ControlPhase::Entering { .. } => vec![
                ControlAction::HideCursor,
                ControlAction::SetCapture(CaptureMode::Observe),
            ],
            ControlPhase::Local => self.restore_cursor_action().into_iter().collect(),
        }
    }

    /// Ends the whole `Remote` phase — a pending hop is cancelled too.
    /// Used by the homeward crossing and `end_all` paths.
    fn end_remote(&mut self, exit: PxPoint, send_leave: bool) -> Vec<ControlAction> {
        let ControlPhase::Remote {
            target,
            session,
            pending,
            ..
        } = self.phase
        else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        if send_leave {
            actions.push(Self::send(target, InputMessage::Leave { session }));
            if let Some(p) = pending {
                actions.push(Self::send(
                    p.target,
                    InputMessage::Leave { session: p.session },
                ));
            }
        }
        actions.extend(self.restore_actions(exit));
        actions.push(self.close_probe(target, session, 0));
        self.vmonitor = None;
        self.phase = ControlPhase::Local;
        actions
    }

    /// I9 check 3 and the in-use-link check (ADR 0010): whether a
    /// non-broken link from an online room member — this device counts —
    /// leads into `to`. A hop A→B→C arrives over B's link, so the link
    /// need not start at the controller; consent to the controller
    /// itself stays with check 2 and the allow-control settings.
    fn link_into(&self, ctx: &ControlInputs<'_>, to: DeviceId) -> bool {
        let to = layout_device(to);
        std::iter::once(self.self_id)
            .chain(ctx.online.iter().copied())
            .map(layout_device)
            .any(|from| from != to && link_admits(ctx.layout, ctx.displays, &from, &to))
    }

    /// Ends one `ControlledBy` leg (ADR 0011): if it held the floor its
    /// injected held set is released first and the floor reverts to the
    /// local user, the other legs' ruling is rebroadcast, and the guest
    /// sprites resync. With the last leg gone the phase returns to
    /// `Local` (§1.7). `send_leave` is false
    /// when the controller already ended it.
    fn end_leg(
        &mut self,
        peer: DeviceId,
        send_leave: bool,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        let Some(leg) = self.controlled.remove(&peer) else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        if send_leave {
            actions.push(Self::send_in(
                peer,
                InputMessage::Leave {
                    session: leg.session,
                },
            ));
        }
        // The outgoing holder's injected keys/buttons come up before
        // anything else happens with the floor (ADR 0011 order).
        if self.controlled.is_empty() {
            self.floor = Floor::fresh();
            actions.push(ControlAction::ReleaseAll);
            // The cursor returns to whatever our own side wants of it:
            // hidden under `Remote`/`Entering`, re-placed at the last
            // physical position under `Local` (ADR 0013).
            actions.extend(self.cursor_after_in_legs());
        } else {
            if self.floor.holder == FloorHolder::Leg(peer) {
                actions.push(ControlAction::ReleaseAll);
                // The floor reverts to the local user, keeping its own
                // activity history — not the dead leg's.
                let local_active = self.floor.local_active_ms;
                self.floor = Floor::fresh();
                self.floor.local_active_ms = local_active;
                // Nor does the cursor stay at the edge the visitor left
                // over.
                if matches!(self.phase, ControlPhase::Remote { .. }) {
                    actions.extend(self.yield_cursor(ctx));
                } else {
                    actions.extend(self.floor_msgs());
                    actions.extend(self.restore_cursor_action());
                }
            }
        }
        actions.push(self.sync_guests(ctx));
        actions
    }

    /// Ends every `ControlledBy` leg at once (fail open / consent off /
    /// sharing paused / last link gone): `Leave` to each controller, the
    /// injected held set released once, sprites cleared.
    fn end_all_legs(&mut self, send_leave: bool, ctx: &ControlInputs<'_>) -> Vec<ControlAction> {
        if self.controlled.is_empty() {
            return Vec::new();
        }
        let mut actions: Vec<ControlAction> = Vec::new();
        if send_leave {
            actions.extend(self.controlled.iter().map(|(peer, leg)| {
                Self::send_in(
                    *peer,
                    InputMessage::Leave {
                        session: leg.session,
                    },
                )
            }));
        }
        self.controlled.clear();
        self.floor = Floor::fresh();
        actions.push(ControlAction::ReleaseAll);
        actions.extend(self.cursor_after_in_legs());
        actions.push(self.sync_guests(ctx));
        actions
    }

    /// Ends every leg in both directions, notifying both sides where a
    /// session exists (§1.7 orderly end): `Leave` out, capture restored,
    /// cursor back at the exit point, mirrored held keys and buttons
    /// released, `Leave` in (ADR 0013 — the directions are
    /// independent, but a panic/shutdown tears down both).
    fn end_all(&mut self) -> Vec<ControlAction> {
        let mut actions = match self.phase {
            ControlPhase::Local => Vec::new(),
            ControlPhase::Entering {
                target, session, ..
            } => {
                self.phase = ControlPhase::Local;
                let mut actions = vec![Self::send(target, InputMessage::Leave { session })];
                actions.extend(self.cancel_entering());
                actions
            }
            ControlPhase::Remote { .. } => self.end_remote(self.home, true),
        };
        actions.extend(self.end_all_legs_noctx(true));
        actions
    }

    /// [`ControlMachine::end_all_legs`] for the callers that carry no
    /// context: every sprite is dropped so no names are resolved.
    fn end_all_legs_noctx(&mut self, send_leave: bool) -> Vec<ControlAction> {
        if self.controlled.is_empty() {
            return Vec::new();
        }
        let mut actions: Vec<ControlAction> = Vec::new();
        if send_leave {
            actions.extend(self.controlled.iter().map(|(peer, leg)| {
                Self::send_in(
                    *peer,
                    InputMessage::Leave {
                        session: leg.session,
                    },
                )
            }));
        }
        self.controlled.clear();
        self.floor = Floor::fresh();
        actions.push(ControlAction::ReleaseAll);
        actions.extend(self.cursor_after_in_legs());
        actions.push(ControlAction::SyncGuests(Vec::new()));
        actions
    }

    /// The restore actions for returning to `Local` from `Remote`:
    /// cursor at `exit`, capture back to `Observe`, and the mirrored
    /// local held set released (§1.11). In that order: a movement let
    /// through before the cursor is in place takes it back to where it
    /// was parked. ADR 0013: while an in-leg lives
    /// the cursor is its sprite's anchor — no `ShowCursorAt` re-points
    /// it, it stays where it is.
    fn restore_actions(&mut self, exit: PxPoint) -> Vec<ControlAction> {
        let mut actions = Vec::new();
        if self.controlled.is_empty() {
            actions.push(ControlAction::ShowCursorAt(exit));
        }
        actions.push(ControlAction::SetCapture(CaptureMode::Observe));
        let held = std::mem::take(&mut self.local_pressed);
        if !held.keys.is_empty() || !held.buttons.is_empty() {
            actions.push(ControlAction::InjectLocal(held));
        }
        actions
    }

    /// Anchors `vpos` at `point`, clamped to `target`'s monitor union,
    /// and re-anchors the containing monitor (§1.9).
    fn anchor_vpos(&mut self, target: DeviceId, point: PxPoint, ctx: &ControlInputs<'_>) {
        let monitors = monitors_of(ctx.displays, &layout_device(target));
        self.vpos = clamp_to_union(monitors, point).unwrap_or(point);
        self.vmonitor = monitors
            .iter()
            .find(|m| m.rect.contains(self.vpos))
            .map(|m| m.id.clone());
    }

    /// Ends the probe of the `Remote` leg `target`/`session` with its
    /// `SessionEnded` report and starts a fresh one for the next leg,
    /// whose `Enter` went out at `next_since_ms` (0 when none follows).
    fn close_probe(&mut self, target: DeviceId, session: u32, next_since_ms: u64) -> ControlAction {
        let ended = std::mem::replace(&mut self.probe, SessionProbe::new(next_since_ms));
        ControlAction::SessionEnded {
            peer: target,
            session,
            rtt: ended.summary(),
        }
    }

    /// Drops a `Remote`'s pending hop without touching the live leg.
    fn clear_pending(&mut self) {
        if let ControlPhase::Remote { pending, .. } = &mut self.phase {
            *pending = None;
        }
    }
}

/// When the `Enter` whose deadline is `deadline_ms` went out.
fn enter_sent_ms(deadline_ms: u64) -> u64 {
    deadline_ms.saturating_sub(ENTER_DEADLINE_MS)
}

/// The monitors `device` last reported, or none.
fn monitors_of<'a>(displays: &'a DisplayMap, device: &LayoutDeviceId) -> &'a [Monitor] {
    displays.get(device).unwrap_or(&[])
}

/// Whether a non-broken link in `layout` admits `from → to` — the edge
/// trigger's own predicate (§1.8 check 3, §1.12's in-use-link check).
/// `AToB` links admit only `a → b`; `Both` admit either direction. A link
/// is non-broken when both ends name a device and monitor present in
/// `displays` (the same missing-end check `validate` makes).
fn link_admits(
    layout: &Layout,
    displays: &DisplayMap,
    from: &LayoutDeviceId,
    to: &LayoutDeviceId,
) -> bool {
    let end_ok = |end: &EdgeRef| {
        displays
            .get(&end.device)
            .is_some_and(|monitors| monitors.iter().any(|m| m.id == end.monitor))
    };
    layout.links.iter().any(|link| {
        let (src, dst) = match link.direction {
            Direction::AToB | Direction::Both if link.a.device == *from && link.b.device == *to => {
                (&link.a, &link.b)
            }
            Direction::Both if link.b.device == *from && link.a.device == *to => (&link.b, &link.a),
            _ => return false,
        };
        end_ok(src) && end_ok(dst)
    })
}

/// Clamps `point` into the union of `monitors`: the point unchanged when
/// some monitor contains it, else the closest point on the closest
/// monitor (§1.9). `None` when there is no usable monitor at all.
fn clamp_to_union(monitors: &[Monitor], point: PxPoint) -> Option<PxPoint> {
    if monitors
        .iter()
        .any(|m| m.rect.is_valid() && m.rect.contains(point))
    {
        return Some(point);
    }
    monitors
        .iter()
        .filter(|m| m.rect.is_valid())
        .map(|m| {
            let clamped = PxPoint {
                x: point.x.clamp(m.rect.left, m.rect.right),
                y: point.y.clamp(m.rect.top, m.rect.bottom),
            };
            // i128: the i32 range squared overflows i64.
            let dx = i128::from(clamped.x) - i128::from(point.x);
            let dy = i128::from(clamped.y) - i128::from(point.y);
            (dx * dx + dy * dy, clamped)
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, clamped)| clamped)
}

/// The canonical held key a `MOD_*` bit injects (spec 3.8): vk-only —
/// the injector resolves the rest (§1.5's vk fallback). The inverse of
/// [`mod_bit`]'s vk arm.
fn held_key_for_mod(bit: u8) -> Option<HeldKey> {
    let vk = match bit {
        MOD_LSHIFT => 0xA0,
        MOD_RSHIFT => 0xA1,
        MOD_LCTRL => 0xA2,
        MOD_RCTRL => 0xA3,
        MOD_LALT => 0xA4,
        MOD_RALT => 0xA5,
        MOD_LWIN => 0x5B,
        MOD_RWIN => 0x5C,
        _ => return None,
    };
    Some(HeldKey {
        scan_code: 0,
        vk,
        extended: false,
    })
}

/// The `MOD_*` bit a held key maps to, matched on `vk` first and on the
/// scan code for keys reported without a vk (spec 3.8's eight-bit set).
fn mod_bit(key: &HeldKey) -> Option<u8> {
    match key.vk {
        0xA0 => Some(MOD_LSHIFT),
        0xA1 => Some(MOD_RSHIFT),
        0xA2 => Some(MOD_LCTRL),
        0xA3 => Some(MOD_RCTRL),
        0xA4 => Some(MOD_LALT),
        0xA5 => Some(MOD_RALT),
        0x5B => Some(MOD_LWIN),
        0x5C => Some(MOD_RWIN),
        _ => match (key.scan_code, key.extended) {
            (0x2A, false) => Some(MOD_LSHIFT),
            (0x36, false) => Some(MOD_RSHIFT),
            (0x1D, false) => Some(MOD_LCTRL),
            (0x1D, true) => Some(MOD_RCTRL),
            (0x38, false) => Some(MOD_LALT),
            (0x38, true) => Some(MOD_RALT),
            (0x5B, true) => Some(MOD_LWIN),
            (0x5C, true) => Some(MOD_RWIN),
            _ => None,
        },
    }
}

/// A [`MouseButton`]'s wire code (`BUTTON_*` order, §1.1).
pub(crate) fn button_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => BUTTON_LEFT,
        MouseButton::Right => BUTTON_RIGHT,
        MouseButton::Middle => BUTTON_MIDDLE,
        MouseButton::X1 => BUTTON_X1,
        MouseButton::X2 => BUTTON_X2,
    }
}

/// The [`MouseButton`] a wire `button` code names; unknown codes are a
/// drop, not a crash.
pub(crate) fn button_from_code(code: u8) -> Option<MouseButton> {
    match code {
        BUTTON_LEFT => Some(MouseButton::Left),
        BUTTON_RIGHT => Some(MouseButton::Right),
        BUTTON_MIDDLE => Some(MouseButton::Middle),
        BUTTON_X1 => Some(MouseButton::X1),
        BUTTON_X2 => Some(MouseButton::X2),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use yoink_layout::{Link, LinkId, Side, Span};

    /// A device id filled with one byte value.
    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    /// The same id in `yoink_layout` form.
    fn ldevice(n: u8) -> LayoutDeviceId {
        layout_device(device(n))
    }

    /// A monitor with a made-up stable id.
    fn monitor(id: &str, left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
        Monitor {
            id: MonitorId(id.to_string()),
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

    /// A full-span link between `a_dev`'s `a_side` and `b_dev`'s `b_side`,
    /// both on monitor "m1".
    fn link(id: u64, a_dev: u8, a_side: Side, b_dev: u8, b_side: Side) -> Link {
        let end = |dev: u8, side: Side| EdgeRef {
            device: ldevice(dev),
            monitor: MonitorId("m1".to_string()),
            side,
            span: Span::FULL,
        };
        Link {
            id: LinkId(id),
            a: end(a_dev, a_side),
            b: end(b_dev, b_side),
            direction: Direction::Both,
        }
    }

    /// The room context tests run against, owned so `inputs()` can lend it.
    struct Env {
        layout: Layout,
        displays: DisplayMap,
        online: BTreeSet<DeviceId>,
        per_device: BTreeMap<DeviceId, DevicePermissions>,
        names: BTreeMap<DeviceId, String>,
        allow_control: bool,
        sharing_paused: bool,
        remote_session: bool,
    }

    impl Env {
        /// Device 1 (self) linked both ways to 2 on the right edge and to
        /// 3 on the left edge; each has one 1000x800 monitor "m1".
        fn new() -> Self {
            let mut displays = DisplayMap::new();
            displays.set(ldevice(1), vec![monitor("m1", 0, 0, 1000, 800)]);
            displays.set(ldevice(2), vec![monitor("m1", 2000, 0, 3000, 800)]);
            displays.set(ldevice(3), vec![monitor("m1", 4000, 0, 5000, 800)]);
            let layout = Layout {
                revision: 1,
                links: vec![
                    link(1, 1, Side::Right, 2, Side::Left),
                    link(2, 1, Side::Left, 3, Side::Right),
                ],
                positions: BTreeMap::new(),
            };
            let online = BTreeSet::from([device(2), device(3)]);
            let names = BTreeMap::from([
                (device(2), "beta".to_string()),
                (device(3), "gamma".to_string()),
            ]);
            Self {
                layout,
                displays,
                online,
                per_device: BTreeMap::new(),
                names,
                allow_control: true,
                sharing_paused: false,
                remote_session: false,
            }
        }

        fn inputs(&self) -> ControlInputs<'_> {
            ControlInputs {
                layout: &self.layout,
                displays: &self.displays,
                online: &self.online,
                per_device: &self.per_device,
                names: &self.names,
                allow_control: self.allow_control,
                sharing_paused: self.sharing_paused,
                remote_session: self.remote_session,
            }
        }
    }

    fn machine() -> ControlMachine {
        ControlMachine::new(device(1))
    }

    /// The `(session, x, y, held_mods)` of the `Enter` in `actions`.
    fn enter_sent(actions: &[ControlAction]) -> (u32, i32, i32, u8) {
        for action in actions {
            if let ControlAction::SendInputMsg {
                msg:
                    InputMessage::Enter {
                        session,
                        x,
                        y,
                        held_mods,
                    },
                ..
            } = action
            {
                return (*session, *x, *y, *held_mods);
            }
        }
        panic!("no Enter sent in {actions:?}");
    }

    /// Where a `Leave` was sent, if any.
    fn leave_to(actions: &[ControlAction]) -> Option<DeviceId> {
        actions.iter().find_map(|a| match a {
            ControlAction::SendInputMsg {
                to,
                msg: InputMessage::Leave { .. },
                ..
            } => Some(*to),
            _ => None,
        })
    }

    /// Feeds `msg` to `m` as an ordered channel message, inferring the
    /// arrival channel the way the wire routes it (ADR 0013): `Enter`,
    /// `Ping` and in-leg input ride the peer's channel; `EnterAnswer`,
    /// `Pong`, `Fault`, `Floor` and the `Leave` not naming an in-leg
    /// ride ours. Tests that need an explicit direction call
    /// [`ControlMachine::on_input`] directly.
    fn feed(
        m: &mut ControlMachine,
        from: DeviceId,
        msg: &InputMessage,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        let opened = match msg {
            InputMessage::Enter { .. }
            | InputMessage::Ping { .. }
            | InputMessage::Key { .. }
            | InputMessage::Button { .. }
            | InputMessage::Wheel { .. } => false,
            InputMessage::Leave { session } => m.in_leg_session(from) != Some(*session),
            _ => true,
        };
        feed_dir(m, from, msg, opened, now_ms, ctx)
    }

    /// `feed` with the arrival channel stated explicitly — needed when
    /// mutual control puts the same session tag on both legs and the
    /// inference above cannot tell a `Leave` for the out-leg from one
    /// for the in-leg (ADR 0013).
    fn feed_dir(
        m: &mut ControlMachine,
        from: DeviceId,
        msg: &InputMessage,
        opened: bool,
        now_ms: u64,
        ctx: &ControlInputs<'_>,
    ) -> Vec<ControlAction> {
        m.on_input(from, msg, opened, now_ms, ctx)
    }

    /// Drives `m` to `Remote{device(t)}` through a crossing and a grant.
    /// Returns the live session id.
    fn enter_remote(m: &mut ControlMachine, env: &Env, t: u8, entry: PxPoint, now: u64) -> u32 {
        let actions = m.on_crossing(device(t), entry, PxPoint { x: 999, y: 400 }, now);
        let (session, ..) = enter_sent(&actions);
        feed(
            m,
            device(t),
            &InputMessage::EnterAnswer {
                session,
                answer: EnterAnswer::Granted,
            },
            now,
            &env.inputs(),
        );
        session
    }

    /// Drives `m` to `ControlledBy{device(c)}` through an inbound `Enter`.
    fn enter_controlled(
        m: &mut ControlMachine,
        env: &Env,
        c: u8,
        session: u32,
        now: u64,
    ) -> Vec<ControlAction> {
        feed(
            m,
            device(c),
            &InputMessage::Enter {
                session,
                x: 10,
                y: 10,
                held_mods: 0,
            },
            now,
            &env.inputs(),
        )
    }

    fn key(vk: u16, down: bool) -> InputEvent {
        InputEvent::Key {
            scan_code: 0x1e,
            vk,
            extended: false,
            down,
        }
    }

    // --- Entry: crossings, answers, deadline -------------------------

    #[test]
    fn local_crossing_sends_enter_stays_observe() {
        let mut m = machine();
        let actions = m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            100,
        );
        let (session, x, y, mods) = enter_sent(&actions);
        assert_eq!((x, y, mods), (2002, 400, 0));
        assert!(matches!(
            m.phase(),
            ControlPhase::Entering {
                target,
                session: s,
                deadline_ms: 2100,
                ..
            } if target == device(2) && s == session
        ));
        // Cursor hidden first, then link + channel + Enter — nothing
        // swallows during the handshake.
        assert!(matches!(actions[0], ControlAction::HideCursor));
        assert!(matches!(
            actions[1],
            ControlAction::EnsurePeerLink(t) if t == device(2)
        ));
        assert!(matches!(
            actions[2],
            ControlAction::OpenInput(t) if t == device(2)
        ));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Swallow)))
        );
        assert_eq!(m.control_state(), ControlState::Entering(device(2)));
    }

    #[test]
    fn granted_swallows_hides_and_enters_remote() {
        let env = Env::new();
        let mut m = machine();
        let entry = PxPoint { x: 2002, y: 400 };
        m.on_crossing(device(2), entry, PxPoint { x: 999, y: 400 }, 0);
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Granted,
            },
            50,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![
                ControlAction::SetCapture(CaptureMode::Swallow),
                ControlAction::HideCursor,
            ]
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                session: 1,
                pending: None,
                ..
            } if target == device(2)
        ));
        // vpos anchored at the entry point.
        assert_eq!(m.vpos(), entry);
        assert_eq!(m.control_state(), ControlState::Controlling(device(2)));
    }

    #[test]
    fn busy_stays_local_at_edge() {
        let env = Env::new();
        let mut m = machine();
        m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Busy,
            },
            10,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![
                ControlAction::EmitNotice(Notice::ControlBusy {
                    peer_name: "beta".to_string()
                }),
                ControlAction::ShowCursorAt(PxPoint { x: 999, y: 400 }),
            ]
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        assert_eq!(m.control_state(), ControlState::Local);

        // Inbound `Enter` while this machine controls a target is
        // granted, not Busy (ADR 0013): the leg joins and both
        // directions are live — `Mutual`.
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 100);
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::Enter {
                session: 77,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            120,
            &env.inputs(),
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Granted,
                    ..
                },
                ..
            }
        )));
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote { session, .. } if session == s
        ));
        assert_eq!(
            m.control_state(),
            ControlState::Mutual {
                controlling: device(2),
                controlled_by: device(3)
            }
        );
    }

    // --- Mutual control (ADR 0013) -----------------------------------

    /// An inbound `Enter` while `Remote` is granted, the snapshot
    /// reports `Mutual`, and the cursor — the in-leg's sprite anchor —
    /// is shown rather than hidden.
    #[test]
    fn mutual_grant_shows_cursor_and_reports_mutual() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 100);
        let actions = enter_controlled(&mut m, &env, 2, 9, 150);
        assert_eq!(
            actions[0],
            ControlAction::ShowCursorAt(PxPoint { x: 10, y: 10 })
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    session: 9,
                    answer: EnterAnswer::Granted,
                },
                inbound: true,
                ..
            }
        )));
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote { session, .. } if session == s
        ));
        assert_eq!(
            m.control_state(),
            ControlState::Mutual {
                controlling: device(2),
                controlled_by: device(2),
            }
        );
    }

    /// An `Enter` arriving on the channel *we* opened is a protocol
    /// violation: dropped, no leg, no answer.
    #[test]
    fn enter_on_our_own_channel_is_dropped() {
        let env = Env::new();
        let mut m = machine();
        let actions = feed_dir(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 9,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            true,
            0,
            &env.inputs(),
        );
        assert!(actions.is_empty());
        assert!(m.controlled.is_empty());
        assert_eq!(m.control_state(), ControlState::Local);
    }

    /// The local user pushes over the edge while a visitor's cursor rests
    /// here. The cursor on screen is the visitor's from then on, so it
    /// goes back to where the visitor left it. It used to stay at the
    /// edge until the visitor moved (alpha build 23).
    #[test]
    fn leaving_a_visited_pc_gives_the_cursor_to_the_visitor() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let motion = MotionDatagram::new(55, 1, 300, 200);
        m.on_motion(device(2), motion, 10, &env.inputs());
        m.on_local_input(InputEvent::MouseMove { x: 999, y: 400 }, 20, &env.inputs());
        assert_eq!(m.floor_holder(), None);

        let at = PxPoint { x: 999, y: 400 };
        let sent = m.on_crossing(device(3), PxPoint { x: 4002, y: 400 }, at, 100);
        let (session, ..) = enter_sent(&sent);
        let answer = InputMessage::EnterAnswer {
            session,
            answer: EnterAnswer::Granted,
        };
        let actions = m.on_input(device(3), &answer, true, 110, &env.inputs());
        assert_eq!(m.floor_holder(), Some(device(2)));
        assert_eq!(
            actions.last(),
            Some(&ControlAction::Inject(InputEvent::MouseMove {
                x: 300,
                y: 200
            }))
        );
        assert!(!actions.contains(&ControlAction::HideCursor));
    }

    /// Two visitors, and the one moving the cursor goes home over the
    /// edge. The cursor does not stay there: it is the local user's
    /// again, or the other visitor's while the local user is away.
    #[test]
    fn a_leaving_visitor_does_not_leave_the_cursor_behind() {
        let env = Env::new();
        let visited = || {
            let mut m = machine();
            let mouse = InputEvent::MouseMove { x: 500, y: 600 };
            m.on_local_input(mouse, 0, &env.inputs());
            enter_controlled(&mut m, &env, 2, 55, 5_000);
            enter_controlled(&mut m, &env, 3, 66, 5_000);
            assert_eq!(m.floor_holder(), Some(device(2)));
            let resting = MotionDatagram::new(66, 1, 300, 200);
            m.on_motion(device(3), resting, 5_100, &env.inputs());
            let to_the_edge = MotionDatagram::new(55, 1, 0, 400);
            m.on_motion(device(2), to_the_edge, 5_200, &env.inputs());
            m
        };
        let leave = InputMessage::Leave { session: 55 };
        let cursor = |actions: &[ControlAction]| {
            actions.iter().rev().find_map(|a| match a {
                ControlAction::Inject(InputEvent::MouseMove { x, y }) => Some((*x, *y)),
                _ => None,
            })
        };

        let mut m = visited();
        let actions = m.on_input(device(2), &leave, false, 5_300, &env.inputs());
        assert_eq!(m.floor_holder(), None);
        assert_eq!(cursor(&actions), Some((500, 600)));

        let mut m = visited();
        let sent = m.on_crossing(
            device(2),
            PxPoint { x: 4002, y: 400 },
            PxPoint { x: 999, y: 400 },
            5_210,
        );
        let answer = InputMessage::EnterAnswer {
            session: enter_sent(&sent).0,
            answer: EnterAnswer::Granted,
        };
        m.on_input(device(2), &answer, true, 5_220, &env.inputs());
        assert_eq!(m.floor_holder(), Some(device(2)), "it was using the cursor");
        let actions = m.on_input(device(2), &leave, false, 5_300, &env.inputs());
        assert_eq!(m.floor_holder(), Some(device(3)));
        assert_eq!(cursor(&actions), Some((300, 200)));
    }

    /// Pushing off an edge while controlled opens an outgoing `Enter`
    /// without touching the cursor — it is the in-leg's sprite anchor.
    /// A mid-handshake retreat then cancels the attempt the same way,
    /// cursor untouched.
    #[test]
    fn crossing_while_controlled_never_hides_the_cursor() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 400 },
            PxPoint { x: 999, y: 400 },
            100,
        );
        assert!(!actions.iter().any(|a| matches!(
            a,
            ControlAction::HideCursor | ControlAction::ShowCursorAt(_)
        )));
        // But the hand is swallowed: it must not drag the shared OS
        // cursor (the in-leg's sprite) to the edge mid-handshake.
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Swallow)))
        );
        let (session, ..) = enter_sent(&actions);
        assert!(matches!(
            m.phase(),
            ControlPhase::Entering { target, .. } if target == device(3)
        ));
        // Entering plus in-legs already reads `Mutual` — a retreat is
        // cancellable, never swallowed.
        assert_eq!(
            m.control_state(),
            ControlState::Mutual {
                controlling: device(3),
                controlled_by: device(2),
            }
        );
        let actions = m.on_crossing(
            device(1),
            PxPoint { x: 0, y: 0 },
            PxPoint { x: 999, y: 400 },
            150,
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                msg: InputMessage::Leave { session: s },
                ..
            } if *s == session
        )));
        assert!(!actions.iter().any(|a| matches!(
            a,
            ControlAction::HideCursor | ControlAction::ShowCursorAt(_)
        )));
        // The swallow releases: the in-leg's Observe floor mode resumes.
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        assert_eq!(m.control_state(), ControlState::ControlledBy(device(2)));
    }

    /// A homeward crossing while a plain `Entering` attempt is still in
    /// flight cancels it: `Leave` to abort the peer's possibly-granted
    /// leg, cursor back, no refusal notice.
    #[test]
    fn homeward_crossing_mid_handshake_cancels() {
        let mut m = machine();
        let actions = m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        let (session, ..) = enter_sent(&actions);
        let actions = m.on_crossing(
            device(1),
            PxPoint { x: 0, y: 0 },
            PxPoint { x: 999, y: 400 },
            50,
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                msg: InputMessage::Leave { session: s },
                ..
            } if *s == session
        )));
        assert_eq!(
            actions.last(),
            Some(&ControlAction::ShowCursorAt(PxPoint { x: 999, y: 400 }))
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ControlAction::EmitNotice(_)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    /// The same session tag on both legs (each side allocates from 1)
    /// tears down by channel: the peer-channel `Leave` ends only the
    /// in-leg, ours only the out-leg.
    #[test]
    fn mutual_leaves_dispatch_by_channel_under_tag_collision() {
        let env = Env::new();
        let mut m = machine();
        let out = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 100);
        // Same peer, same tag on the in-leg — the collision case.
        enter_controlled(&mut m, &env, 2, out, 150);
        assert_eq!(m.in_leg_session(device(2)), Some(out));

        // The controller's Leave (its channel → opened = false) ends
        // only its leg; ours keeps running and the cursor — no longer
        // anyone's sprite anchor — hides.
        let actions = feed_dir(
            &mut m,
            device(2),
            &InputMessage::Leave { session: out },
            false,
            200,
            &env.inputs(),
        );
        assert!(actions.contains(&ControlAction::HideCursor));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ControlAction::ShowCursorAt(_)))
        );
        assert!(m.controlled.is_empty());
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote { session, .. } if session == out
        ));

        // The target's Leave (our channel → opened = true) ends only
        // the out-leg; the cursor comes back at the exit point.
        let actions = feed_dir(
            &mut m,
            device(2),
            &InputMessage::Leave { session: out },
            true,
            250,
            &env.inputs(),
        );
        assert!(actions.contains(&ControlAction::SetCapture(CaptureMode::Observe)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ShowCursorAt(_)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        assert_eq!(m.control_state(), ControlState::Local);
    }

    /// The outgoing leg ending under mutual control leaves the peer's
    /// cursor alone: capture unswallows, nothing re-points it.
    #[test]
    fn remote_end_while_controlled_leaves_the_peers_cursor_alone() {
        let env = Env::new();
        let mut m = machine();
        let session = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 100);
        enter_controlled(&mut m, &env, 3, 55, 150);
        let actions = m.on_crossing(
            device(1),
            PxPoint { x: 0, y: 0 },
            PxPoint { x: 999, y: 400 },
            200,
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                msg: InputMessage::Leave { session: s },
                inbound: false,
                ..
            } if *s == session
        )));
        assert!(actions.contains(&ControlAction::SetCapture(CaptureMode::Observe)));
        assert!(!actions.iter().any(|a| matches!(
            a,
            ControlAction::HideCursor | ControlAction::ShowCursorAt(_)
        )));
        assert_eq!(m.phase(), ControlPhase::Local);
        assert_eq!(m.control_state(), ControlState::ControlledBy(device(3)));
    }

    /// While `Remote` the local user's input is committed to the
    /// outgoing leg: an active `Local` holder no longer blocks a guest
    /// from taking the floor (ADR 0013). Contrast: still `Local`, the
    /// same motion inside the hold window loses.
    #[test]
    fn floor_defers_to_guest_while_remote() {
        let env = Env::new();
        let mut held = machine();
        enter_controlled(&mut held, &env, 3, 55, 0);
        // The local user actively holds the floor.
        held.on_local_input(InputEvent::MouseDelta { dx: 5, dy: 0 }, 10, &env.inputs());
        assert_eq!(held.floor_holder(), None);

        // Same setup but the outgoing leg goes live first.
        let mut m = machine();
        enter_controlled(&mut m, &env, 3, 55, 0);
        m.on_local_input(InputEvent::MouseDelta { dx: 5, dy: 0 }, 10, &env.inputs());
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 20);

        // Well inside the 3 s hold: the still-Local machine keeps its
        // floor, the Remote one hands it over at once.
        let actions = held.on_motion(
            device(3),
            MotionDatagram::new(55, 1, 10, 10),
            30,
            &env.inputs(),
        );
        assert_eq!(held.floor_holder(), None);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ControlAction::Inject(_)))
        );
        let actions = m.on_motion(
            device(3),
            MotionDatagram::new(55, 1, 10, 10),
            30,
            &env.inputs(),
        );
        assert_eq!(m.floor_holder(), Some(device(3)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::Inject(_)))
        );
    }

    #[test]
    fn refused_no_link() {
        let env = Env::new();
        let mut m = machine();
        // Outbound: the target's Refused lands us back at Local, cursor
        // still at the edge.
        m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Refused(Refusal::NoLink),
            },
            10,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![
                ControlAction::EmitNotice(Notice::ControlRefused {
                    peer_name: "beta".to_string()
                }),
                ControlAction::ShowCursorAt(PxPoint { x: 999, y: 400 }),
            ]
        );
        assert_eq!(m.phase(), ControlPhase::Local);

        // Inbound: with no member's link leading into us at all, NoLink.
        let mut no_link = Env::new();
        no_link.layout.links.clear();
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::Enter {
                session: 9,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &no_link.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(3),
                msg: InputMessage::EnterAnswer {
                    session: 9,
                    answer: EnterAnswer::Refused(Refusal::NoLink)
                },
                inbound: true,
            }]
        );
        // One-way links that only lead out of us never admit either.
        let mut one_way = Env::new();
        for l in &mut one_way.layout.links {
            l.direction = Direction::AToB;
        }
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::Enter {
                session: 9,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &one_way.inputs(),
        );
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::NoLink),
                    ..
                },
                ..
            }]
        ));
        // ADR 0010 (hop A→B→C): a member with no link of its own is
        // granted while another member's link leads into us.
        let mut hop = Env::new();
        hop.layout.links.retain(|l| l.id != LinkId(2));
        let mut m = machine();
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::Enter {
                session: 9,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &hop.inputs(),
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Granted,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn refused_not_member() {
        let env = Env::new();
        let mut m = machine();
        // Device 9 is not on the online roster.
        let actions = feed(
            &mut m,
            device(9),
            &InputMessage::Enter {
                session: 3,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(9),
                msg: InputMessage::EnterAnswer {
                    session: 3,
                    answer: EnterAnswer::Refused(Refusal::NotPermitted)
                },
                inbound: true,
            }]
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // An offline roster member is refused the same way.
        let mut offline = Env::new();
        offline.online.remove(&device(2));
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 4,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &offline.inputs(),
        );
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::NotPermitted),
                    ..
                },
                ..
            }]
        ));
    }

    #[test]
    fn refused_allow_control_off() {
        let mut env = Env::new();
        let mut m = machine();
        let enter = |session| InputMessage::Enter {
            session,
            x: 0,
            y: 0,
            held_mods: 0,
        };
        // Global master off.
        env.allow_control = false;
        let actions = feed(&mut m, device(2), &enter(3), 0, &env.inputs());
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::NotPermitted),
                    ..
                },
                ..
            }]
        ));
        // Per-device off while the master is on.
        env.allow_control = true;
        env.per_device.insert(
            device(2),
            DevicePermissions {
                allow_control: false,
                ..DevicePermissions::default()
            },
        );
        let actions = feed(&mut m, device(2), &enter(4), 0, &env.inputs());
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::NotPermitted),
                    ..
                },
                ..
            }]
        ));
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn refused_paused() {
        let mut env = Env::new();
        env.sharing_paused = true;
        let mut m = machine();
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 3,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::EnterAnswer {
                    session: 3,
                    answer: EnterAnswer::Refused(Refusal::Paused)
                },
                inbound: true,
            }]
        );
    }

    #[test]
    fn refused_remote_session() {
        let mut env = Env::new();
        env.remote_session = true;
        let mut m = machine();
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 3,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::EnterAnswer {
                    session: 3,
                    answer: EnterAnswer::Refused(Refusal::RemoteSession)
                },
                inbound: true,
            }]
        );
    }

    #[test]
    fn held_mods_injected_on_grant() {
        let env = Env::new();
        let mut m = machine();
        // The controller crossed holding Ctrl+Shift: those downs never
        // arrive as Key messages, so they ride `Enter.held_mods` and
        // seed into injection the moment the leg takes the floor (spec
        // 3.8) — with an idle local user that is the grant itself.
        let inject_down = |vk| {
            ControlAction::Inject(InputEvent::Key {
                scan_code: 0,
                vk,
                extended: false,
                down: true,
            })
        };
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 7,
                x: 10,
                y: 10,
                held_mods: MOD_LCTRL | MOD_RSHIFT,
            },
            0,
            &env.inputs(),
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::Inject(_)))
        );
        assert_eq!(
            actions[1..],
            [
                inject_down(0xA1), // RShift
                inject_down(0xA2), // LCtrl — MOD bit order
                ControlAction::SendInputMsg {
                    to: device(2),
                    msg: InputMessage::Floor {
                        session: 7,
                        active: true,
                        holder: Some(device(2))
                    },
                    inbound: true,
                },
                // The holder's sprite rides the real cursor, naming it.
                ControlAction::SyncGuests(vec![yoink_platform::GuestSprite {
                    device: layout_device(device(2)),
                    name: "beta".to_string(),
                    load: None,
                    color: yoink_platform::guest_color(&layout_device(device(2))),
                    x: 10,
                    y: 10,
                    floor: true,
                }]),
            ]
        );
        let actions = m.on_motion(
            device(2),
            MotionDatagram::new(7, 1, 10, 10),
            10,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![
                ControlAction::Inject(InputEvent::MouseMove { x: 10, y: 10 }),
                ControlAction::SyncGuests(vec![yoink_platform::GuestSprite {
                    device: layout_device(device(2)),
                    name: "beta".to_string(),
                    load: None,
                    color: yoink_platform::guest_color(&layout_device(device(2))),
                    x: 10,
                    y: 10,
                    floor: true,
                }]),
            ]
        );
    }

    #[test]
    fn i9_checks_run_in_order() {
        // Precedence: an Enter failing two checks must answer the
        // earlier refusal — the order is §1.8, pinned here so a
        // refactor cannot silently skip a gate.
        let mut m = machine();

        // A non-member's Enter while we are the controller (Remote)
        // hits the roster check first — ADR 0013 deleted the Busy
        // refusal for `Entering`/`Remote`, so mutual control only
        // says Busy at the leg cap (check 1b).
        let env = Env::new();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = feed(
            &mut m,
            device(9),
            &InputMessage::Enter {
                session: 8,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            10,
            &env.inputs(),
        );
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::NotPermitted),
                    ..
                },
                ..
            }]
        ));

        // (2) roster before (5) paused: a non-member while sharing is
        // paused hears NotPermitted, not Paused.
        let mut env = Env::new();
        env.sharing_paused = true;
        let mut m = machine();
        let actions = feed(
            &mut m,
            device(9),
            &InputMessage::Enter {
                session: 3,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &env.inputs(),
        );
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::NotPermitted),
                    ..
                },
                ..
            }]
        ));

        // (3) link before (4) allow_control: with no link leading in,
        // NoLink even with the master toggle off.
        let mut env = Env::new();
        env.layout.links.clear();
        env.online.insert(device(4));
        env.allow_control = false;
        let mut m = machine();
        let actions = feed(
            &mut m,
            device(4),
            &InputMessage::Enter {
                session: 3,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &env.inputs(),
        );
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::NoLink),
                    ..
                },
                ..
            }]
        ));

        // (5) paused before (6) remote session: both true → Paused.
        let mut env = Env::new();
        env.sharing_paused = true;
        env.remote_session = true;
        let mut m = machine();
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 3,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            0,
            &env.inputs(),
        );
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    answer: EnterAnswer::Refused(Refusal::Paused),
                    ..
                },
                ..
            }]
        ));
    }

    #[test]
    fn link_down_during_entering_cancels_the_attempt() {
        let env = Env::new();
        let mut m = machine();
        m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        assert!(matches!(m.phase(), ControlPhase::Entering { .. }));
        let actions = m.on_link_down(device(2), &env.inputs());
        assert_eq!(m.phase(), ControlPhase::Local);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::EmitNotice(_)))
        );
        // The capture was never swallowed: no restore actions needed.
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(_)))
        );
    }

    #[test]
    fn late_granted_for_cleared_pending_is_dropped() {
        let env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // Start a hop to 3, then let its deadline expire — a Granted
        // arriving late for that dead session must not resurrect it.
        let actions = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 500, y: 100 },
            10,
        );
        let (hop_session, ..) = enter_sent(&actions);
        m.tick(10 + ENTER_DEADLINE_MS + 1, &env.inputs());
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::EnterAnswer {
                session: hop_session,
                answer: EnterAnswer::Granted,
            },
            10 + ENTER_DEADLINE_MS + 2,
            &env.inputs(),
        );
        assert_eq!(actions, Vec::new());
        // Still Remote on the original target, hop gone.
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                pending: None,
                ..
            } if target == device(2)
        ));
    }

    #[test]
    fn inbound_enter_granted_controlled_by() {
        let env = Env::new();
        let mut m = machine();
        let actions = enter_controlled(&mut m, &env, 2, 55, 100);
        // Granted, then one settled ruling (ADR 0011 rule 3):
        // with an idle local user the first leg wins the floor at grant,
        // so the takeover ruling and sprite set follow.
        assert_eq!(
            actions,
            vec![
                ControlAction::SendInputMsg {
                    to: device(2),
                    msg: InputMessage::EnterAnswer {
                        session: 55,
                        answer: EnterAnswer::Granted
                    },
                    inbound: true,
                },
                ControlAction::SendInputMsg {
                    to: device(2),
                    msg: InputMessage::Floor {
                        session: 55,
                        active: true,
                        holder: Some(device(2))
                    },
                    inbound: true,
                },
                // The holder's sprite rides the real cursor, naming it.
                ControlAction::SyncGuests(vec![yoink_platform::GuestSprite {
                    device: layout_device(device(2)),
                    name: "beta".to_string(),
                    load: None,
                    color: yoink_platform::guest_color(&layout_device(device(2))),
                    x: 10,
                    y: 10,
                    floor: true,
                }]),
            ]
        );
        // Being controlled is the leg set, not the phase (ADR 0013):
        // `Local` plus one leg reads `ControlledBy` on the snapshot.
        assert_eq!(m.phase(), ControlPhase::Local);
        assert_eq!(m.in_leg_session(device(2)), Some(55));
        assert_eq!(m.control_state(), ControlState::ControlledBy(device(2)));
        // The leg holds the floor: keys and motion inject at once, no
        // further rulings.
        assert_eq!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Key {
                    session: 55,
                    scan_code: 30,
                    vk: 0x41,
                    extended: false,
                    down: true,
                },
                105,
                &env.inputs(),
            ),
            vec![ControlAction::Inject(InputEvent::Key {
                scan_code: 30,
                vk: 0x41,
                extended: false,
                down: true,
            })]
        );
        let actions = m.on_motion(
            device(2),
            MotionDatagram::new(55, 1, 20, 20),
            108,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![
                ControlAction::Inject(InputEvent::MouseMove { x: 20, y: 20 }),
                ControlAction::SyncGuests(vec![yoink_platform::GuestSprite {
                    device: layout_device(device(2)),
                    name: "beta".to_string(),
                    load: None,
                    color: yoink_platform::guest_color(&layout_device(device(2))),
                    x: 20,
                    y: 20,
                    floor: true,
                }]),
            ]
        );
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Key {
                session: 55,
                scan_code: 30,
                vk: 0x41,
                extended: false,
                down: true,
            },
            110,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::Inject(InputEvent::Key {
                scan_code: 30,
                vk: 0x41,
                extended: false,
                down: true
            })]
        );
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Leave { session: 55 },
            120,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![
                ControlAction::ReleaseAll,
                ControlAction::SyncGuests(Vec::new()),
            ]
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn enter_deadline_returns_local_never_swallowed() {
        let env = Env::new();
        let mut m = machine();
        let mut all = m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        // Still waiting just before the deadline.
        assert!(m.tick(ENTER_DEADLINE_MS - 1, &env.inputs()).is_empty());
        all.extend(m.tick(ENTER_DEADLINE_MS, &env.inputs()));
        // The attempt is cancelled with a notice — and nothing ever
        // swallowed input along the way.
        assert_eq!(m.phase(), ControlPhase::Local);
        assert!(matches!(all.last(), Some(ControlAction::ShowCursorAt(_))));
        assert!(
            all.iter()
                .any(|a| matches!(a, ControlAction::EmitNotice(Notice::ControlRefused { .. })))
        );
        assert_eq!(leave_to(&all), Some(device(2)));
        assert!(
            !all.iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Swallow)))
        );
        // A grant arriving after the deadline is dropped.
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::EnterAnswer {
                    session: 1,
                    answer: EnterAnswer::Granted
                },
                ENTER_DEADLINE_MS + 10,
                &env.inputs()
            )
            .is_empty()
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    /// A refused `Enter` re-shows the cursor where the hand went —
    /// the last physical position plus the push it kept making while
    /// hidden — never the park point `HideCursor` moved the OS cursor
    /// to (alpha-11: a refusal snapped the cursor to mid-screen
    /// because the park's `SetCursorPos` reached the hook as a real
    /// `MouseMove` and overwrote `local_pos`).
    #[test]
    fn refused_enter_restores_pushed_position_ignoring_park_move() {
        let env = Env::new();
        let mut m = machine();
        // The physical cursor is at the left edge when the attempt
        // starts; `home` is that same point.
        m.on_local_input(InputEvent::MouseMove { x: 0, y: 400 }, 90, &env.inputs());
        m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 0, y: 400 },
            100,
        );
        // While hidden the park's `SetCursorPos` reports a `MouseMove`
        // mid-screen — it must not seed the restore — and the hand
        // keeps pushing toward the refused side.
        m.on_local_input(InputEvent::MouseMove { x: 960, y: 540 }, 110, &env.inputs());
        m.on_local_input(
            InputEvent::MouseDelta { dx: -80, dy: 0 },
            120,
            &env.inputs(),
        );
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Refused(Refusal::NotPermitted),
            },
            200,
            &env.inputs(),
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        assert!(
            actions.iter().any(
                |a| matches!(a, ControlAction::ShowCursorAt(p) if *p == PxPoint { x: -80, y: 400 })
            ),
            "{actions:?}"
        );
    }

    // --- Remote: motion, keys, hops, return --------------------------

    #[test]
    fn remote_to_remote_second_device() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            50,
        );
        let (hop, x, y, _) = enter_sent(&actions);
        assert_eq!((x, y), (4002, 100));
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                session,
                pending: Some(PendingEnter {
                    target: u,
                    session: hop_s,
                    deadline_ms,
                    ..
                }),
                ..
            } if target == device(2) && session == s && u == device(3)
                && hop_s == hop && deadline_ms == 50 + ENTER_DEADLINE_MS
        ));
        // The hop Enter went out; no Leave yet, capture stays Swallow.
        assert_eq!(leave_to(&actions), None);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(_)))
        );
    }

    #[test]
    fn remote_back_to_local_releases_and_restores() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let reentry = PxPoint { x: 990, y: 400 };
        let actions = m.on_crossing(device(1), reentry, PxPoint { x: 999, y: 400 }, 50);
        assert_eq!(
            actions[0],
            ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::Leave { session: s },
                inbound: false,
            }
        );
        // The cursor is in place before the hand moves it again.
        let step = |wanted: ControlAction| actions.iter().position(|a| *a == wanted).unwrap();
        assert!(
            step(ControlAction::ShowCursorAt(reentry))
                < step(ControlAction::SetCapture(CaptureMode::Observe))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn panic_returns_local_and_notifies_target() {
        let env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_panic();
        // Leave first, then restore at the crossing's fire point.
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert!(actions.iter().any(
            |a| matches!(a, ControlAction::ShowCursorAt(p) if *p == PxPoint { x: 999, y: 400 })
        ));
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn link_down_fail_open() {
        let env = Env::new();
        // Remote side.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_link_down(device(2), &env.inputs());
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ShowCursorAt(_)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // ControlledBy side.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 7, 0);
        let actions = m.on_link_down(device(2), &env.inputs());
        assert_eq!(
            actions,
            vec![
                ControlAction::ReleaseAll,
                ControlAction::SyncGuests(Vec::new()),
            ]
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // An unrelated peer's link going down touches nothing.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        assert!(m.on_link_down(device(3), &env.inputs()).is_empty());
        assert!(matches!(m.phase(), ControlPhase::Remote { .. }));
    }

    #[test]
    fn lease_expiry_releases_target() {
        let env = Env::new();
        // ControlledBy leg: silence ends it with release_all.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 100);
        assert!(m.tick(100 + SESSION_LEASE_MS - 1, &env.inputs()).is_empty());
        let actions = m.tick(100 + SESSION_LEASE_MS, &env.inputs());
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ReleaseAll))
        );
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert_eq!(m.phase(), ControlPhase::Local);

        // Activity refreshes the lease: an inbound key at +2000 pushes
        // the deadline to +5000.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        feed(
            &mut m,
            device(2),
            &InputMessage::Key {
                session: 55,
                scan_code: 30,
                vk: 0x41,
                extended: false,
                down: true,
            },
            2000,
            &env.inputs(),
        );
        assert!(m.tick(4999, &env.inputs()).is_empty());
        assert!(!m.tick(5000, &env.inputs()).is_empty());
        assert_eq!(m.phase(), ControlPhase::Local);

        // Remote leg: silence ends it with the restore path.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.tick(SESSION_LEASE_MS, &env.inputs());
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn motion_coalesces_latest_position() {
        let env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // Each delta yields the newest vpos; the writer keeps latest-wins.
        let a1 = m.on_local_input(InputEvent::MouseDelta { dx: 5, dy: 5 }, 0, &env.inputs());
        let a2 = m.on_local_input(InputEvent::MouseDelta { dx: 10, dy: -3 }, 0, &env.inputs());
        assert_eq!(
            a1,
            vec![ControlAction::SendMotion(PxPoint { x: 2007, y: 405 })]
        );
        assert_eq!(
            a2,
            vec![ControlAction::SendMotion(PxPoint { x: 2017, y: 402 })]
        );
        assert_eq!(m.vpos(), PxPoint { x: 2017, y: 402 });
        // Deltas clamp to the target's monitor union.
        let a3 = m.on_local_input(InputEvent::MouseDelta { dx: 5000, dy: 0 }, 0, &env.inputs());
        assert_eq!(
            a3,
            vec![ControlAction::SendMotion(PxPoint { x: 3000, y: 402 })]
        );
        assert_eq!(m.vpos(), PxPoint { x: 3000, y: 402 });
    }

    #[test]
    fn entering_deltas_do_not_move_vpos_pending_deltas_flow_to_t() {
        let env = Env::new();
        let mut m = machine();
        // While Entering, deltas buffer — folded into vpos at the grant.
        m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        assert!(
            m.on_local_input(InputEvent::MouseDelta { dx: 50, dy: 50 }, 0, &env.inputs())
                .is_empty()
        );
        assert_eq!(m.vpos(), PxPoint { x: 0, y: 0 });
        // Granted anchors at entry + the handshake's buffered motion.
        feed(
            &mut m,
            device(2),
            &InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Granted,
            },
            20,
            &env.inputs(),
        );
        assert_eq!(m.vpos(), PxPoint { x: 2052, y: 450 });
        // While a hop is pending, deltas still flow to the live target.
        m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            30,
        );
        let actions = m.on_local_input(InputEvent::MouseDelta { dx: 3, dy: 4 }, 0, &env.inputs());
        assert_eq!(
            actions,
            vec![ControlAction::SendMotion(PxPoint { x: 2055, y: 454 })]
        );
        assert_eq!(m.vpos(), PxPoint { x: 2055, y: 454 });
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                pending: Some(_),
                ..
            } if target == device(2)
        ));
    }

    #[test]
    fn re_enter_current_target_is_noop() {
        let env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // A second link pointing at the live target never re-Enters.
        assert!(
            m.on_crossing(
                device(2),
                PxPoint { x: 2002, y: 100 },
                PxPoint { x: 0, y: 400 },
                10,
            )
            .is_empty()
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                pending: None,
                ..
            } if target == device(2)
        ));
    }

    #[test]
    fn second_crossing_while_enter_pending_ignored() {
        let env = Env::new();
        let mut m = machine();
        // While Entering.
        m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        assert!(
            m.on_crossing(
                device(3),
                PxPoint { x: 4002, y: 100 },
                PxPoint { x: 0, y: 400 },
                5,
            )
            .is_empty()
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Entering { target, .. } if target == device(2)
        ));
        // While a hop is pending.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 10);
        m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            20,
        );
        assert!(
            m.on_crossing(
                device(3),
                PxPoint { x: 4002, y: 200 },
                PxPoint { x: 0, y: 400 },
                25,
            )
            .is_empty()
        );
        // And a homeward crossing is equally ignored while pending.
        assert!(
            m.on_crossing(
                device(1),
                PxPoint { x: 990, y: 400 },
                PxPoint { x: 999, y: 400 },
                26,
            )
            .is_empty()
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                pending: Some(_),
                ..
            }
        ));
    }

    // --- Hop ordering -------------------------------------------------

    #[test]
    fn pending_hop_granted_leaves_old_then_switches() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let entered = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            10,
        );
        let (hop, ..) = enter_sent(&entered);
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::EnterAnswer {
                session: hop,
                answer: EnterAnswer::Granted,
            },
            30,
            &env.inputs(),
        );
        // Leave(t) is the very first action; then the phase switches.
        assert_eq!(
            actions[0],
            ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::Leave { session: s },
                inbound: false,
            }
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                session,
                pending: None,
                ..
            } if target == device(3) && session == hop
        ));
        // vpos re-anchored to the hop entry in device 3's space.
        assert_eq!(m.vpos(), PxPoint { x: 4002, y: 100 });
        assert_eq!(m.control_state(), ControlState::Controlling(device(3)));
    }

    #[test]
    fn hop_leave_ordering_releases_old_target_after_grant() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let entered = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            10,
        );
        // Before the grant the old target is never told to leave.
        assert_eq!(leave_to(&entered), None);
        let (hop, ..) = enter_sent(&entered);
        let granted = feed(
            &mut m,
            device(3),
            &InputMessage::EnterAnswer {
                session: hop,
                answer: EnterAnswer::Granted,
            },
            20,
            &env.inputs(),
        );
        assert_eq!(leave_to(&granted), Some(device(2)));
        assert!(granted.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                to,
                msg: InputMessage::Leave { session },
                ..
            } if *to == device(2) && *session == s
        )));
    }

    #[test]
    fn pending_hop_refused_or_deadline_keeps_remote_t() {
        let env = Env::new();
        // Refused.
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let entered = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            10,
        );
        let (hop, ..) = enter_sent(&entered);
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::EnterAnswer {
                session: hop,
                answer: EnterAnswer::Refused(Refusal::Paused),
            },
            20,
            &env.inputs(),
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::EmitNotice(Notice::ControlRefused { .. })))
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                session,
                pending: None,
                ..
            } if target == device(2) && session == s
        ));
        // vpos stayed in device 2's space.
        assert_eq!(m.vpos(), PxPoint { x: 2002, y: 400 });

        // Deadline: same outcome — pending cleared, Remote(t) fully live.
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            10,
        );
        let actions = m.tick(10 + ENTER_DEADLINE_MS, &env.inputs());
        assert_eq!(leave_to(&actions), Some(device(3)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::EmitNotice(Notice::ControlRefused { .. })))
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                session,
                pending: None,
                ..
            } if target == device(2) && session == s
        ));
    }

    #[test]
    fn link_loss_on_pending_target_cancels_hop() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            10,
        );
        let actions = m.on_link_down(device(3), &env.inputs());
        // Only the hop is cancelled; Remote(t) is untouched.
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::EmitNotice(Notice::ControlRefused { .. })))
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                session,
                pending: None,
                ..
            } if target == device(2) && session == s
        ));
    }

    #[test]
    fn link_loss_on_live_target_mid_pending_completes_hop() {
        let env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let entered = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            10,
        );
        let (hop, ..) = enter_sent(&entered);
        // The live target's link drops: its release path runs but the
        // pending Enter continues as Entering.
        let actions = m.on_link_down(device(2), &env.inputs());
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Entering {
                target,
                session,
                ..
            } if target == device(3) && session == hop
        ));
        // A Granted(u) still yields Remote{u}, swallowing again.
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::EnterAnswer {
                session: hop,
                answer: EnterAnswer::Granted,
            },
            50,
            &env.inputs(),
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Swallow)))
        );
        assert!(matches!(
            m.phase(),
            ControlPhase::Remote {
                target,
                session,
                pending: None,
                ..
            } if target == device(3) && session == hop
        ));
    }

    // --- Session tagging, lease, staleness ---------------------------

    /// Both links dropping mid-hop: the live leg's release runs and
    /// the hop's cancel must still show the cursor — `drop_remote_leg`
    /// re-hid it for the hop's `Entering`.
    #[test]
    fn link_loss_on_both_ends_mid_pending_restores_cursor() {
        let mut env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let entered = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            10,
        );
        let (hop, ..) = enter_sent(&entered);
        env.layout.links.clear();
        let actions = m.on_layout(&env.inputs());
        assert_eq!(m.phase(), ControlPhase::Local);
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ControlAction::SendInputMsg {
                    to,
                    msg: InputMessage::Leave { session },
                    ..
                } if *to == device(3) && *session == hop
            )),
            "{actions:?}"
        );
        // Ends shown — it was re-hidden for the hop's Entering.
        assert!(matches!(
            actions.last(),
            Some(ControlAction::ShowCursorAt(_))
        ));
    }

    #[test]
    fn wrong_session_id_dropped() {
        let env = Env::new();
        // Controller side.
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let wrong = [
            InputMessage::Leave { session: s + 1 },
            InputMessage::Fault {
                session: s + 1,
                kind: FaultKind::InjectionBlocked,
            },
            InputMessage::Pong {
                session: s + 1,
                seq: 0,
                sent_ms: 0,
            },
        ];
        for msg in &wrong {
            assert!(
                feed(&mut m, device(2), msg, 100, &env.inputs()).is_empty(),
                "{msg:?}"
            );
        }
        assert!(matches!(m.phase(), ControlPhase::Remote { .. }));
        // ControlledBy side: wrong-session input never injects.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Key {
                    session: 56,
                    scan_code: 30,
                    vk: 0x41,
                    extended: false,
                    down: true,
                },
                10,
                &env.inputs()
            )
            .is_empty()
        );
        // Right session, wrong peer: also dropped.
        assert!(
            feed(
                &mut m,
                device(3),
                &InputMessage::Key {
                    session: 55,
                    scan_code: 30,
                    vk: 0x41,
                    extended: false,
                    down: true,
                },
                10,
                &env.inputs()
            )
            .is_empty()
        );
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Leave { session: 56 },
                10,
                &env.inputs()
            )
            .is_empty()
        );
        assert_eq!(m.controlled_count(), 1);
    }

    #[test]
    fn late_pong_from_dead_session_does_not_refresh_successor() {
        let env = Env::new();
        let mut m = machine();
        let s1 = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // Session 1 ends; session 2 to the same target begins at t=200.
        m.on_panic();
        let actions = m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            200,
        );
        let (s2, ..) = enter_sent(&actions);
        assert_ne!(s1, s2);
        feed(
            &mut m,
            device(2),
            &InputMessage::EnterAnswer {
                session: s2,
                answer: EnterAnswer::Granted,
            },
            200,
            &env.inputs(),
        );
        // A Pong stamped with the dead session refreshes nothing.
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Pong {
                    session: s1,
                    seq: 9,
                    sent_ms: 0
                },
                250,
                &env.inputs()
            )
            .is_empty()
        );
        // Session 2's lease still expires at 200 + lease; the late pong
        // cannot push it out.
        assert!(m.tick(200 + SESSION_LEASE_MS - 1, &env.inputs()).is_empty());
        assert!(!m.tick(200 + SESSION_LEASE_MS, &env.inputs()).is_empty());
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn stale_motion_seq_dropped() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let motion = |seq| MotionDatagram::new(55, seq, 10, 20);
        // The first leg won the floor at grant: its first datagram
        // injects directly, no ruling.
        let actions = m.on_motion(device(2), motion(5), 10, &env.inputs());
        assert_eq!(
            actions,
            vec![
                ControlAction::Inject(InputEvent::MouseMove { x: 10, y: 20 }),
                ControlAction::SyncGuests(vec![yoink_platform::GuestSprite {
                    device: layout_device(device(2)),
                    name: "beta".to_string(),
                    load: None,
                    color: yoink_platform::guest_color(&layout_device(device(2))),
                    x: 10,
                    y: 20,
                    floor: true,
                }]),
            ]
        );
        // Same or older seq is stale.
        assert!(
            m.on_motion(device(2), motion(5), 11, &env.inputs())
                .is_empty()
        );
        assert!(
            m.on_motion(device(2), motion(4), 12, &env.inputs())
                .is_empty()
        );
        // Wrong session and wrong peer never inject.
        assert!(
            m.on_motion(
                device(2),
                MotionDatagram::new(56, 99, 0, 0),
                13,
                &env.inputs()
            )
            .is_empty()
        );
        assert!(
            m.on_motion(device(3), motion(99), 14, &env.inputs())
                .is_empty()
        );
        // A newer one lands.
        assert!(
            !m.on_motion(device(2), motion(6), 15, &env.inputs())
                .is_empty()
        );
    }

    #[test]
    fn fault_blocked_ends_session_with_notice() {
        let env = Env::new();
        // Controller side: the target's Fault ends the Remote leg and
        // raises InputBlocked.
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Fault {
                session: s,
                kind: FaultKind::InjectionBlocked,
            },
            50,
            &env.inputs(),
        );
        assert_eq!(
            actions[0],
            ControlAction::EmitNotice(Notice::InputBlocked {
                peer_name: "beta".to_string()
            })
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);

        // Target side: a Blocked inject ends ControlledBy and reports
        // the fault upstream.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = m.on_inject_blocked(200);
        assert_eq!(
            actions,
            vec![
                ControlAction::SendInputMsg {
                    to: device(2),
                    msg: InputMessage::Fault {
                        session: 55,
                        kind: FaultKind::InjectionBlocked
                    },
                    inbound: true,
                },
                ControlAction::ReleaseAll,
                ControlAction::SyncGuests(Vec::new()),
            ]
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn host_change_events_end_sessions() {
        let env = Env::new();
        // Remote side.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_host_changed();
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // ControlledBy side.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = m.on_host_changed();
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ReleaseAll))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // An Entering attempt is cancelled too.
        let mut m = machine();
        m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        let actions = m.on_host_changed();
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert_eq!(m.phase(), ControlPhase::Local);
        // Session events (lock, suspend, remote switch) end the same way.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        assert!(!m.on_session_event().is_empty());
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    /// Every §1.14 notification (lock, sleep, resume, remote switch)
    /// lands as `on_session_event` and ends whatever leg is live, fail
    /// open; the follow-up of a pair (unlock, the second resume) finds
    /// `Local` and does nothing.
    #[test]
    fn lock_sleep_resume_remote_switch_end_session() {
        let env = Env::new();
        // Controller: capture restored and the cursor shown again.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_session_event();
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(actions.contains(&ControlAction::SetCapture(CaptureMode::Observe)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ShowCursorAt(_)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        assert!(m.on_session_event().is_empty());
        // Target: held input released.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = m.on_session_event();
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(actions.contains(&ControlAction::ReleaseAll));
        assert_eq!(m.phase(), ControlPhase::Local);
        assert!(m.on_session_event().is_empty());
    }

    #[test]
    fn layout_edit_removing_active_link_ends_session() {
        let mut env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // Drop the self→2 link: the session ends with restore + Leave.
        env.layout.links.retain(|l| l.id != LinkId(1));
        let actions = m.on_layout(&env.inputs());
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // ControlledBy side (ADR 0010): while another member's link
        // still leads into us the session stands; dropping the last one
        // ends it.
        let mut env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        env.layout.links.retain(|l| l.id != LinkId(1));
        assert!(m.on_layout(&env.inputs()).is_empty());
        assert_eq!(m.controlled_count(), 1);
        env.layout.links.clear();
        let actions = m.on_layout(&env.inputs());
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ReleaseAll))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // A layout keeping the link changes nothing.
        let env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        assert!(m.on_layout(&env.inputs()).is_empty());
        assert!(matches!(m.phase(), ControlPhase::Remote { .. }));
    }

    #[test]
    fn target_display_change_clamps_or_ends() {
        let mut env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // Move vpos near the monitor's right edge.
        m.on_local_input(InputEvent::MouseDelta { dx: 990, dy: 0 }, 0, &env.inputs());
        assert_eq!(m.vpos(), PxPoint { x: 2992, y: 400 });
        // The monitor shrinks but keeps its id: vpos re-clamps inside.
        env.displays
            .set(ldevice(2), vec![monitor("m1", 2000, 0, 2500, 800)]);
        let actions = m.on_displays(device(2), &env.inputs());
        assert_eq!(
            actions,
            vec![ControlAction::SendMotion(PxPoint { x: 2500, y: 400 })]
        );
        assert_eq!(m.vpos(), PxPoint { x: 2500, y: 400 });
        assert!(matches!(m.phase(), ControlPhase::Remote { .. }));
        // The monitor holding vpos vanishes entirely: fail open.
        env.displays
            .set(ldevice(2), vec![monitor("m2", 5000, 0, 6000, 800)]);
        let actions = m.on_displays(device(2), &env.inputs());
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ShowCursorAt(_)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // All monitors gone ends it too.
        let mut env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        env.displays.set(ldevice(2), vec![]);
        assert!(!m.on_displays(device(2), &env.inputs()).is_empty());
        assert_eq!(m.phase(), ControlPhase::Local);
        // A display change on a different device is ignored.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        assert!(m.on_displays(device(3), &env.inputs()).is_empty());
    }

    // --- Held-key/button handover (§1.11) -----------------------------

    #[test]
    fn local_pressed_keyups_injected_on_return() {
        let env = Env::new();
        let mut m = machine();
        // 'a' goes down while Observe and never comes up before crossing.
        m.on_local_input(key(0x41, true), 0, &env.inputs());
        // 'b' went down and back up while Observe — the OS saw both.
        m.on_local_input(key(0x42, true), 0, &env.inputs());
        m.on_local_input(key(0x42, false), 0, &env.inputs());
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_panic();
        let held = actions
            .iter()
            .find_map(|a| match a {
                ControlAction::InjectLocal(held) => Some(held),
                _ => None,
            })
            .expect("held keys must be released on return");
        assert_eq!(
            held.keys,
            BTreeSet::from([HeldKey {
                scan_code: 0x1e,
                vk: 0x41,
                extended: false
            }])
        );
        assert!(held.buttons.is_empty());
        // Once injected, the mirror is clear: another end releases nothing.
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        assert!(
            !m.on_panic()
                .iter()
                .any(|a| matches!(a, ControlAction::InjectLocal(_)))
        );
    }

    #[test]
    fn local_pressed_button_ups_injected_on_return() {
        let env = Env::new();
        let mut m = machine();
        // A button held across the crossing and released while Remote
        // must not stay phantom-held locally (§1.11).
        m.on_local_input(
            InputEvent::MouseButton {
                button: MouseButton::Left,
                down: true,
                x: 999,
                y: 400,
            },
            0,
            &env.inputs(),
        );
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // Released while swallowed: the up is forwarded, never seen by
        // the local OS.
        let forwarded = m.on_local_input(
            InputEvent::MouseButton {
                button: MouseButton::Left,
                down: false,
                x: 0,
                y: 0,
            },
            0,
            &env.inputs(),
        );
        assert!(matches!(
            forwarded.as_slice(),
            [ControlAction::SendInputMsg {
                msg: InputMessage::Button { down: false, .. },
                ..
            }]
        ));
        let actions = m.on_panic();
        let held = actions
            .iter()
            .find_map(|a| match a {
                ControlAction::InjectLocal(held) => Some(held),
                _ => None,
            })
            .expect("the held button must be released on return");
        assert_eq!(held.buttons, BTreeSet::from([MouseButton::Left]));
    }

    #[test]
    fn modifiers_handed_over_on_enter() {
        let env = Env::new();
        let mut m = machine();
        // LShift (vk 0xA0) and LCtrl (vk 0xA2) held at crossing time.
        m.on_local_input(key(0xa0, true), 0, &env.inputs());
        m.on_local_input(key(0xa2, true), 0, &env.inputs());
        m.on_local_input(key(0x41, true), 0, &env.inputs()); // 'a': not a modifier
        let actions = m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        let (_, _, _, mods) = enter_sent(&actions);
        assert_eq!(mods, MOD_LSHIFT | MOD_LCTRL);
        // While Remote the forwarded set is the live truth: release
        // LCtrl, press LAlt (vk 0xA4), then hop — the hop's Enter carries
        // the live set.
        feed(
            &mut m,
            device(2),
            &InputMessage::EnterAnswer {
                session: 1,
                answer: EnterAnswer::Granted,
            },
            10,
            &env.inputs(),
        );
        m.on_local_input(key(0xa2, false), 0, &env.inputs());
        m.on_local_input(key(0xa4, true), 0, &env.inputs());
        let actions = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            20,
        );
        let (_, _, _, mods) = enter_sent(&actions);
        assert_eq!(mods, MOD_LSHIFT | MOD_LALT);
    }

    // --- Pausing (fail open, both directions) -------------------------

    #[test]
    fn sharing_paused_mid_session_ends_remote_fail_open() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_sharing_paused(true);
        assert_eq!(
            actions[0],
            ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::Leave { session: s },
                inbound: false,
            }
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SetCapture(CaptureMode::Observe)))
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ShowCursorAt(_)))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // Unpausing does not restart; pausing while Local is a no-op.
        assert!(m.on_sharing_paused(false).is_empty());
        assert!(m.on_sharing_paused(true).is_empty());
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn sharing_paused_mid_session_ends_controlled_fail_open() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = m.on_sharing_paused(true);
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ReleaseAll))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn consent_revoked_mid_session_ends_controlled_fail_open() {
        let env = Env::new();
        // Global switch off ends the leg with an orderly Leave.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = m.on_consent_revoked(None, &env.inputs());
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::ReleaseAll))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // A per-device revoke for another device leaves the leg alone;
        // one for the controller ends it.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        assert!(
            m.on_consent_revoked(Some(device(3)), &env.inputs())
                .is_empty()
        );
        assert_eq!(m.controlled_count(), 1);
        assert_eq!(
            leave_to(&m.on_consent_revoked(Some(device(2)), &env.inputs())),
            Some(device(2))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
        // Nothing to end while Local.
        assert!(m.on_consent_revoked(None, &env.inputs()).is_empty());
    }

    #[test]
    fn session_event_forgets_keys_released_on_the_secure_desktop() {
        let env = Env::new();
        let mut m = machine();
        // Win goes down; Win+L hides its release on the secure desktop.
        m.on_local_input(key(0x5b, true), 0, &env.inputs());
        m.on_session_event();
        let actions = m.on_crossing(
            device(2),
            PxPoint { x: 2002, y: 400 },
            PxPoint { x: 999, y: 400 },
            0,
        );
        let (_, _, _, held_mods) = enter_sent(&actions);
        assert_eq!(held_mods, 0);
    }

    #[test]
    fn homeward_crossing_reports_the_session_summary() {
        let env = Env::new();
        let mut m = machine();
        enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = m.on_crossing(
            device(1),
            PxPoint { x: 998, y: 400 },
            PxPoint { x: 0, y: 0 },
            10,
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SessionEnded { .. }))
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    // --- Forwarding while Remote, ping/pong ---------------------------

    #[test]
    fn remote_keys_buttons_wheel_forward_with_session() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        // A key forwards with the live session tag.
        let actions = m.on_local_input(key(0x41, true), 0, &env.inputs());
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::Key {
                    session: s,
                    scan_code: 0x1e,
                    vk: 0x41,
                    extended: false,
                    down: true
                },
                inbound: false,
            }]
        );
        // A button forwards at the current vpos.
        let actions = m.on_local_input(
            InputEvent::MouseButton {
                button: MouseButton::X1,
                down: true,
                x: 0,
                y: 0,
            },
            0,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::Button {
                    session: s,
                    button: BUTTON_X1,
                    down: true,
                    x: 2002,
                    y: 400
                },
                inbound: false,
            }]
        );
        // Wheel forwards too.
        let actions = m.on_local_input(InputEvent::Wheel { dx: 0, dy: -120 }, 0, &env.inputs());
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::Wheel {
                    session: s,
                    dx: 0,
                    dy: -120
                },
                inbound: false,
            }]
        );
        // Absolute MouseMove events are the trigger's, not the machine's.
        assert!(
            m.on_local_input(InputEvent::MouseMove { x: 5, y: 5 }, 0, &env.inputs())
                .is_empty()
        );
    }

    #[test]
    fn ping_answers_pong_and_activity_refreshes_lease() {
        let env = Env::new();
        // Only the channel's opener pings (§1.7): a received Ping always
        // names the peer's leg on us and echoes back on its channel.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Ping {
                session: 55,
                seq: 7,
                sent_ms: 1234,
            },
            100,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(2),
                msg: InputMessage::Pong {
                    session: 55,
                    seq: 7,
                    sent_ms: 1234
                },
                inbound: true,
            }]
        );
        // A Ping on a dead session is dropped.
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Ping {
                    session: 56,
                    seq: 0,
                    sent_ms: 0
                },
                100,
                &env.inputs()
            )
            .is_empty()
        );
        // A Pong on the live `Remote` leg refreshes its lease.
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        feed(
            &mut m,
            device(2),
            &InputMessage::Pong {
                session: s,
                seq: 7,
                sent_ms: 1234,
            },
            SESSION_LEASE_MS - 100,
            &env.inputs(),
        );
        assert!(m.tick(2 * SESSION_LEASE_MS - 200, &env.inputs()).is_empty());
        assert!(matches!(m.phase(), ControlPhase::Remote { .. }));
    }

    // --- Measurement (P3-T10) ------------------------------------------

    /// A `Pong` on the live session from `device(2)`.
    fn pong(session: u32, seq: u32, sent_ms: u64) -> InputMessage {
        InputMessage::Pong {
            session,
            seq,
            sent_ms,
        }
    }

    #[test]
    fn pong_records_rtt_sample() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = feed(&mut m, device(2), &pong(s, 1, 250), 262, &env.inputs());
        assert_eq!(
            actions,
            vec![ControlAction::RttSample {
                peer: device(2),
                rtt_ms: 12
            }]
        );
        let summary = m.probe_summary();
        assert_eq!((summary.count, summary.min_ms, summary.max_ms), (1, 12, 12));
        assert_eq!((summary.p50_ms, summary.p99_ms), (12, 12));
        // The measured Pong refreshed the lease as before.
        assert!(m.tick(262 + SESSION_LEASE_MS - 1, &env.inputs()).is_empty());
        assert!(matches!(m.phase(), ControlPhase::Remote { .. }));
    }

    #[test]
    fn probe_ring_bounded() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let extra = 10;
        for i in 0..(PROBE_SAMPLES + extra) as u64 {
            // Round trip `i` ms for ping `i + 1`.
            let now = 10_000 + i * 250;
            let seq = u32::try_from(i + 1).unwrap();
            assert!(
                !feed(
                    &mut m,
                    device(2),
                    &pong(s, seq, now - i),
                    now,
                    &env.inputs()
                )
                .is_empty()
            );
        }
        assert_eq!(m.probe.last_rtts.len(), PROBE_SAMPLES);
        // The oldest samples fell out of the window; the leg's count,
        // min and max still cover them.
        assert_eq!(m.probe.last_rtts.front(), Some(&(extra as u64)));
        let summary = m.probe_summary();
        assert_eq!(summary.count, (PROBE_SAMPLES + extra) as u64);
        assert_eq!(summary.min_ms, 0);
        assert_eq!(summary.max_ms, (PROBE_SAMPLES + extra - 1) as u64);
    }

    #[test]
    fn probe_summary_percentiles_nearest_rank() {
        assert_eq!(SessionProbe::default().summary(), ProbeSummary::default());
        let mut probe = SessionProbe::new(0);
        // 1..=100 ms, recorded slowest first: order must not matter.
        for (seq, rtt) in (1..=100u64).rev().enumerate() {
            let seq = u32::try_from(seq + 1).unwrap();
            assert_eq!(probe.record(seq, 1_000 - rtt, 1_000), Some(rtt));
        }
        assert_eq!(
            probe.summary(),
            ProbeSummary {
                count: 100,
                min_ms: 1,
                p50_ms: 50,
                p95_ms: 95,
                p99_ms: 99,
                max_ms: 100,
            }
        );
    }

    #[test]
    fn stale_or_unknown_pong_not_measured() {
        let env = Env::new();
        let mut m = machine();
        // The Enter goes out at 1000: no ping of this leg is older.
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 1_000);
        let ignored = [
            // Stale session tag.
            pong(s + 1, 1, 1_250),
            pong(s.wrapping_sub(1), 1, 1_250),
            // The writer numbers pings from 1.
            pong(s, 0, 1_250),
            // Stamped before the leg's Enter, or in the future.
            pong(s, 1, 500),
            pong(s, 1, 9_999),
        ];
        for msg in &ignored {
            assert!(
                feed(&mut m, device(2), msg, 1_300, &env.inputs()).is_empty(),
                "{msg:?}"
            );
        }
        assert_eq!(m.probe_summary().count, 0);
        assert!(!feed(&mut m, device(2), &pong(s, 3, 1_250), 1_300, &env.inputs()).is_empty());
        // A duplicate or an older sequence is not a fresh round trip.
        for seq in [3, 2] {
            assert!(
                feed(
                    &mut m,
                    device(2),
                    &pong(s, seq, 1_260),
                    1_300,
                    &env.inputs()
                )
                .is_empty()
            );
        }
        // The wrong peer naming the live tag is dropped too.
        assert!(feed(&mut m, device(3), &pong(s, 4, 1_260), 1_300, &env.inputs()).is_empty());
        assert_eq!(m.probe_summary().count, 1);
        // The ControlledBy side sends no pings, so it measures nothing.
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        assert!(feed(&mut m, device(2), &pong(55, 1, 10), 20, &env.inputs()).is_empty());
    }

    #[test]
    fn session_end_reports_and_resets_probe() {
        let env = Env::new();
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        feed(&mut m, device(2), &pong(s, 1, 250), 270, &env.inputs());
        let actions = m.on_panic();
        let report = actions.iter().find_map(|a| match a {
            ControlAction::SessionEnded { peer, session, rtt } => Some((*peer, *session, *rtt)),
            _ => None,
        });
        let (peer, session, rtt) = report.expect("the ended leg reports its probe");
        assert_eq!(
            (peer, session, rtt.count, rtt.p50_ms),
            (device(2), s, 1, 20)
        );
        assert_eq!(m.probe_summary(), ProbeSummary::default());

        // A hop reports the old leg and measures the new one afresh.
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 1_000);
        feed(&mut m, device(2), &pong(s, 1, 1_250), 1_255, &env.inputs());
        let entered = m.on_crossing(
            device(3),
            PxPoint { x: 4002, y: 100 },
            PxPoint { x: 999, y: 400 },
            1_300,
        );
        let (hop, ..) = enter_sent(&entered);
        let granted = feed(
            &mut m,
            device(3),
            &InputMessage::EnterAnswer {
                session: hop,
                answer: EnterAnswer::Granted,
            },
            1_320,
            &env.inputs(),
        );
        assert!(granted.iter().any(|a| matches!(
            a,
            ControlAction::SessionEnded { peer, session, rtt }
                if *peer == device(2) && *session == s && rtt.count == 1
        )));
        assert_eq!(m.probe_summary().count, 0);
        // A ping the hop's writer sent before the grant still counts.
        assert!(
            !feed(
                &mut m,
                device(3),
                &pong(hop, 1, 1_310),
                1_330,
                &env.inputs()
            )
            .is_empty()
        );
    }

    // --- ADR 0011: several cursors on one screen ---------------------

    /// The `(to, active, holder)` of every `Floor` ruling in `actions`.
    fn floor_msgs(actions: &[ControlAction]) -> Vec<(DeviceId, bool, Option<DeviceId>)> {
        actions
            .iter()
            .filter_map(|a| match a {
                ControlAction::SendInputMsg {
                    to,
                    msg:
                        InputMessage::Floor {
                            session: _,
                            active,
                            holder,
                        },
                    ..
                } => Some((*to, *active, *holder)),
                _ => None,
            })
            .collect()
    }

    /// The guest-sprite sets `SyncGuests` actions carried.
    fn sprite_sets(actions: &[ControlAction]) -> Vec<Vec<yoink_platform::GuestSprite>> {
        actions
            .iter()
            .filter_map(|a| match a {
                ControlAction::SyncGuests(guests) => Some(guests.clone()),
                _ => None,
            })
            .collect()
    }

    /// Like [`Env::new`] but every listed device is online, named and
    /// linked into device 1 — for multi-controller tests past the
    /// three-device default room.
    fn env_many(devices: &[u8]) -> Env {
        let mut env = Env::new();
        for (i, &d) in devices.iter().enumerate() {
            let n = 10 + i as u8;
            env.displays.set(
                ldevice(d),
                vec![monitor(
                    "m1",
                    6000 + 1000 * i32::from(n),
                    0,
                    7000 + 1000 * i32::from(n),
                    800,
                )],
            );
            env.layout
                .links
                .push(link(u64::from(n), 1, Side::Right, d, Side::Left));
            env.online.insert(device(d));
            env.names.insert(device(d), format!("dev{n}"));
        }
        env
    }

    #[test]
    fn second_enter_granted_as_guest_under_cap() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        // ADR 0011: a second Enter under the 4-leg cap is admitted as a
        // guest, not refused Busy.
        let actions = enter_controlled(&mut m, &env, 3, 77, 10);
        assert_eq!(m.controlled_count(), 2);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SendInputMsg { to, msg: InputMessage::EnterAnswer { answer: EnterAnswer::Granted, .. }, .. } if *to == device(3)))
        );
        // Both legs hear the same ruling: leg 2 took the floor at its
        // grant (idle local), leg 3 joins as its guest.
        assert_eq!(
            floor_msgs(&actions),
            vec![
                (device(2), true, Some(device(2))),
                (device(3), false, Some(device(2))),
            ]
        );
        // Both legs draw a sprite: the holder's rides the real cursor,
        // the guest's sits at its own position.
        let sets = sprite_sets(&actions);
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0].len(), 2);
        assert!(
            sets[0]
                .iter()
                .any(|g| g.floor && g.device == layout_device(device(2)))
        );
        assert!(
            sets[0]
                .iter()
                .any(|g| !g.floor && g.device == layout_device(device(3)))
        );
    }

    #[test]
    fn fifth_enter_busy_at_cap() {
        let env = env_many(&[4, 5, 6]);
        let mut m = machine();
        // Four live legs: the room's controller cap (ADR 0011).
        enter_controlled(&mut m, &env, 2, 1, 0);
        enter_controlled(&mut m, &env, 3, 2, 0);
        enter_controlled(&mut m, &env, 4, 3, 0);
        enter_controlled(&mut m, &env, 5, 4, 0);
        assert_eq!(m.controlled_count(), MAX_CONTROLLERS);
        let actions = feed(
            &mut m,
            device(6),
            &InputMessage::Enter {
                session: 9,
                x: 0,
                y: 0,
                held_mods: 0,
            },
            10,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::SendInputMsg {
                to: device(6),
                msg: InputMessage::EnterAnswer {
                    session: 9,
                    answer: EnterAnswer::Busy
                },
                inbound: true,
            }]
        );
        assert_eq!(m.controlled_count(), MAX_CONTROLLERS);
    }

    #[test]
    fn re_enter_from_same_device_replaces_its_leg() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        // A second Enter from the same device with a new session tag
        // replaces the leg — not a second leg, and not counted at cap.
        let actions = enter_controlled(&mut m, &env, 2, 56, 10);
        assert_eq!(m.controlled_count(), 1);
        assert_eq!(m.in_leg_session(device(2)), Some(56));
        assert!(actions.iter().any(|a| matches!(
            a,
            ControlAction::SendInputMsg {
                msg: InputMessage::EnterAnswer {
                    session: 56,
                    answer: EnterAnswer::Granted
                },
                ..
            }
        )));
        // The stale tag's input is dropped; the live one flows.
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Wheel {
                    session: 55,
                    dx: 0,
                    dy: -120
                },
                20,
                &env.inputs(),
            )
            .is_empty()
        );
    }

    /// A floor-holding leg's re-`Enter` replaces it: the old session's
    /// injected held set comes up and the new `held_mods` seed —
    /// otherwise mods the controller no longer holds would stay down
    /// under the dead session tag (ADR 0011 handoff discipline).
    #[test]
    fn re_entered_floor_holder_reseeds_held_mods() {
        let env = Env::new();
        let mut m = machine();
        feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 7,
                x: 10,
                y: 10,
                held_mods: MOD_LCTRL,
            },
            0,
            &env.inputs(),
        );
        // A second leg so the re-enter doesn't pass through a fresh
        // floor — device 2 still holds it.
        enter_controlled(&mut m, &env, 3, 9, 1);
        assert_eq!(m.floor_holder(), Some(device(2)));
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 8,
                x: 10,
                y: 10,
                held_mods: MOD_RSHIFT,
            },
            2,
            &env.inputs(),
        );
        assert_eq!(m.in_leg_session(device(2)), Some(8));
        assert_eq!(m.floor_holder(), Some(device(2)));
        assert!(actions.contains(&ControlAction::ReleaseAll));
        assert!(actions.contains(&ControlAction::Inject(InputEvent::Key {
            scan_code: 0,
            vk: 0xA1,
            extended: false,
            down: true,
        })));
        assert_eq!(
            floor_msgs(&actions),
            vec![
                (device(2), true, Some(device(2))),
                (device(3), false, Some(device(2))),
            ]
        );
    }

    /// Losing the floor notifies; getting it back when the holder
    /// pauses says so too — the handoff notice promised it would come.
    #[test]
    fn floor_regained_notifies_the_controller() {
        let env = Env::new();
        let mut m = machine();
        let session = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Floor {
                session,
                active: false,
                holder: None,
            },
            10,
            &env.inputs(),
        );
        assert!(matches!(
            actions.as_slice(),
            [ControlAction::EmitNotice(Notice::FloorChanged { .. })]
        ));
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Floor {
                session,
                active: true,
                holder: Some(device(1)),
            },
            20,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![ControlAction::EmitNotice(Notice::FloorRegained {
                target_name: "beta".to_string()
            })]
        );
    }

    #[test]
    fn guest_keys_dropped_holder_injects() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        enter_controlled(&mut m, &env, 3, 77, 0);
        // Device 2 moves first: it takes the floor from the long-idle
        // Local holder.
        m.on_motion(
            device(2),
            MotionDatagram::new(55, 1, 10, 10),
            10,
            &env.inputs(),
        );
        assert_eq!(m.floor_holder(), Some(device(2)));
        let key = |session| InputMessage::Key {
            session,
            scan_code: 30,
            vk: 0x41,
            extended: false,
            down: true,
        };
        // The holder's key injects.
        assert!(matches!(
            feed(&mut m, device(2), &key(55), 20, &env.inputs()).as_slice(),
            [ControlAction::Inject(InputEvent::Key { .. })]
        ));
        // The guest's keys, buttons and wheel drop at the door —
        // nothing it sent can get stuck (ADR 0011).
        assert!(feed(&mut m, device(3), &key(77), 21, &env.inputs()).is_empty());
        assert!(
            feed(
                &mut m,
                device(3),
                &InputMessage::Button {
                    session: 77,
                    button: 1,
                    down: true,
                    x: 1,
                    y: 1
                },
                22,
                &env.inputs(),
            )
            .is_empty()
        );
        assert!(
            feed(
                &mut m,
                device(3),
                &InputMessage::Wheel {
                    session: 77,
                    dx: 0,
                    dy: -120
                },
                23,
                &env.inputs(),
            )
            .is_empty()
        );
    }

    #[test]
    fn guest_motion_moves_no_floor_no_inject() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        enter_controlled(&mut m, &env, 3, 77, 0);
        m.on_motion(
            device(2),
            MotionDatagram::new(55, 1, 10, 10),
            10,
            &env.inputs(),
        );
        // Device 3 moves inside the hold window: no floor, no inject —
        // just a sprite-set sync carrying its new position and name.
        let actions = m.on_motion(
            device(3),
            MotionDatagram::new(77, 1, 300, 300),
            100,
            &env.inputs(),
        );
        assert_eq!(m.floor_holder(), Some(device(2)));
        let sets = sprite_sets(&actions);
        assert_eq!(sets.len(), 1);
        let gamma = sets[0]
            .iter()
            .find(|g| g.device == layout_device(device(3)))
            .unwrap();
        assert_eq!((gamma.x, gamma.y, gamma.floor), (300, 300, false));
        assert!(
            sets[0]
                .iter()
                .any(|g| g.floor && g.device == layout_device(device(2)))
        );
    }

    #[test]
    fn floor_handoff_when_holder_goes_idle() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        enter_controlled(&mut m, &env, 3, 77, 0);
        m.on_motion(
            device(2),
            MotionDatagram::new(55, 1, 10, 10),
            100,
            &env.inputs(),
        );
        // Inside the hold, device 3's motion stays a sprite.
        let actions = m.on_motion(
            device(3),
            MotionDatagram::new(77, 1, 200, 200),
            2_000,
            &env.inputs(),
        );
        assert_eq!(floor_msgs(&actions), Vec::new());
        assert_eq!(m.floor_holder(), Some(device(2)));
        // The holder went quiet past HANDOFF_IDLE_MS and the hold ran
        // out: the next guest to move takes the floor (ADR 0011). The
        // outgoing holder's injected set releases first, both sessions
        // hear the ruling, and the floor flag moves to device 3's
        // sprite.
        let actions = m.on_motion(
            device(3),
            MotionDatagram::new(77, 2, 300, 300),
            3_500,
            &env.inputs(),
        );
        assert_eq!(m.floor_holder(), Some(device(3)));
        assert_eq!(actions[0], ControlAction::ReleaseAll);
        assert_eq!(
            floor_msgs(&actions),
            vec![
                (device(2), false, Some(device(3))),
                (device(3), true, Some(device(3))),
            ]
        );
        let sets = sprite_sets(&actions);
        assert_eq!(sets.len(), 1);
        assert!(
            sets[0]
                .iter()
                .any(|g| g.floor && g.device == layout_device(device(3)))
        );
        assert!(
            sets[0]
                .iter()
                .any(|g| !g.floor && g.device == layout_device(device(2)))
        );
        // The takeover motion itself injects at the end.
        assert_eq!(
            actions.last(),
            Some(&ControlAction::Inject(InputEvent::MouseMove {
                x: 300,
                y: 300
            }))
        );
        // The new holder's keys inject; the old holder's drop.
        let key = |session| InputMessage::Key {
            session,
            scan_code: 30,
            vk: 0x41,
            extended: false,
            down: true,
        };
        assert!(!feed(&mut m, device(3), &key(77), 3_600, &env.inputs()).is_empty());
        assert!(feed(&mut m, device(2), &key(55), 3_600, &env.inputs()).is_empty());
    }

    #[test]
    fn floor_hold_blocks_the_snatch_back() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        enter_controlled(&mut m, &env, 3, 77, 0);
        m.on_motion(
            device(2),
            MotionDatagram::new(55, 1, 10, 10),
            0,
            &env.inputs(),
        );
        // Handoff to 3 at 4000: hold restarts, so 2 cannot immediately
        // snatch it back even while 3 pauses briefly.
        m.on_motion(
            device(3),
            MotionDatagram::new(77, 1, 200, 200),
            4_000,
            &env.inputs(),
        );
        assert_eq!(m.floor_holder(), Some(device(3)));
        let actions = m.on_motion(
            device(2),
            MotionDatagram::new(55, 2, 50, 50),
            5_000,
            &env.inputs(),
        );
        assert_eq!(m.floor_holder(), Some(device(3)));
        assert_eq!(floor_msgs(&actions), Vec::new());
    }

    #[test]
    fn local_input_preempts_the_floor_at_once() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        enter_controlled(&mut m, &env, 3, 77, 0);
        m.on_motion(
            device(2),
            MotionDatagram::new(55, 1, 10, 10),
            100,
            &env.inputs(),
        );
        // Physical input on the target takes the floor immediately —
        // no idle or hold wait — releasing the holder's injected set.
        let actions = m.on_local_input(key(0x41, true), 1_000, &env.inputs());
        assert_eq!(m.floor_holder(), None);
        assert_eq!(actions[0], ControlAction::ReleaseAll);
        assert_eq!(
            floor_msgs(&actions),
            vec![(device(2), false, None), (device(3), false, None),]
        );
        // While the local user keeps using it, guest motion stays a
        // sprite; once local goes quiet and the hold expires the floor
        // passes again.
        let actions = m.on_motion(
            device(3),
            MotionDatagram::new(77, 1, 9, 9),
            2_000,
            &env.inputs(),
        );
        assert_eq!(floor_msgs(&actions), Vec::new());
        let actions = m.on_motion(
            device(3),
            MotionDatagram::new(77, 2, 9, 9),
            4_200,
            &env.inputs(),
        );
        assert_eq!(m.floor_holder(), Some(device(3)));
        assert_eq!(
            floor_msgs(&actions),
            vec![
                (device(2), false, Some(device(3))),
                (device(3), true, Some(device(3))),
            ]
        );
    }

    #[test]
    fn legs_expire_and_leave_independently() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        enter_controlled(&mut m, &env, 3, 77, 10);
        // A silent leg hits the lease alone: Leave out, its sprite
        // gone, the other leg untouched (it still has 5 ms of lease).
        let actions = m.tick(SESSION_LEASE_MS + 5, &env.inputs());
        assert_eq!(leave_to(&actions), Some(device(2)));
        assert_eq!(m.controlled_count(), 1);
        // The earliest-entered leg is the snapshot's named controller.
        assert_eq!(m.control_state(), ControlState::ControlledBy(device(3)));
        // The survivor's orderly Leave ends the phase.
        let actions = feed(
            &mut m,
            device(3),
            &InputMessage::Leave { session: 77 },
            SESSION_LEASE_MS + 20,
            &env.inputs(),
        );
        assert_eq!(
            actions,
            vec![
                ControlAction::ReleaseAll,
                ControlAction::SyncGuests(Vec::new()),
            ]
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn inject_blocked_ends_every_leg() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        enter_controlled(&mut m, &env, 3, 77, 0);
        // Blocked injection is device-level: every session ends, each
        // controller hears the fault (ADR 0011 fail-open).
        let actions = m.on_inject_blocked(200);
        let faults: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                ControlAction::SendInputMsg {
                    to,
                    msg: InputMessage::Fault { session, .. },
                    ..
                } => Some((*to, *session)),
                _ => None,
            })
            .collect();
        assert_eq!(faults, vec![(device(2), 55), (device(3), 77)]);
        assert_eq!(m.phase(), ControlPhase::Local);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlAction::SyncGuests(g) if g.is_empty()))
        );
    }

    /// An eaten-injection fault refuses re-entry for
    /// [`INJECT_BLOCK_COOLDOWN_MS`] — the elevated window that ate the
    /// input is likely still up, and granted-but-eaten legs are the
    /// oscillation the alpha saw. Once the window lapses an `Enter`
    /// answers `Granted` again.
    #[test]
    fn inject_blocked_refuses_reentry_for_a_window() {
        let env = Env::new();
        let mut m = machine();
        enter_controlled(&mut m, &env, 2, 55, 0);
        m.on_inject_blocked(200);

        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 56,
                x: 10,
                y: 10,
                held_mods: 0,
            },
            200 + INJECT_BLOCK_COOLDOWN_MS - 1,
            &env.inputs(),
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ControlAction::SendInputMsg {
                    msg: InputMessage::EnterAnswer {
                        answer: EnterAnswer::Refused(_),
                        ..
                    },
                    ..
                }
            )),
            "{actions:?}"
        );
        assert_eq!(m.phase(), ControlPhase::Local);

        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Enter {
                session: 57,
                x: 10,
                y: 10,
                held_mods: 0,
            },
            200 + INJECT_BLOCK_COOLDOWN_MS,
            &env.inputs(),
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ControlAction::SendInputMsg {
                    msg: InputMessage::EnterAnswer {
                        answer: EnterAnswer::Granted,
                        ..
                    },
                    ..
                }
            )),
            "{actions:?}"
        );
    }

    /// The last `ControlledBy` leg's end puts the local pointer back
    /// where the capture last saw the physical mouse — not at the edge
    /// the remote's last injection left it (alpha build 4).
    #[test]
    fn controlled_end_restores_cursor_to_physical_position() {
        let env = Env::new();
        let mut m = machine();
        // The capture sees the physical pointer before the session.
        m.on_local_input(InputEvent::MouseMove { x: 100, y: 200 }, 0, &env.inputs());
        enter_controlled(&mut m, &env, 2, 55, 0);
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Leave { session: 55 },
            10,
            &env.inputs(),
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ControlAction::Inject(InputEvent::MouseMove { x: 100, y: 200 })
            )),
            "{actions:?}"
        );
        assert_eq!(m.phase(), ControlPhase::Local);
    }

    #[test]
    fn floor_ruling_updates_the_remote_leg() {
        let env = Env::new();
        // Controller side: the target's Floor ruling lands on our
        // Remote leg's floor field and surfaces the guest notice once.
        let mut m = machine();
        let s = enter_remote(&mut m, &env, 2, PxPoint { x: 2002, y: 400 }, 0);
        assert_eq!(m.remote_floor(), Some(RemoteFloor::Active));
        let actions = feed(
            &mut m,
            device(2),
            &InputMessage::Floor {
                session: s,
                active: false,
                holder: Some(device(3)),
            },
            10,
            &env.inputs(),
        );
        assert_eq!(m.remote_floor(), Some(RemoteFloor::GuestPeer(device(3))));
        assert_eq!(
            actions,
            vec![ControlAction::EmitNotice(Notice::FloorChanged {
                holder_name: "gamma".to_string()
            })]
        );
        // A repeat ruling repeats no notice; a late one for a dead
        // session drops untouched (I8).
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Floor {
                    session: s,
                    active: false,
                    holder: Some(device(3)),
                },
                20,
                &env.inputs(),
            )
            .is_empty()
        );
        assert!(
            feed(
                &mut m,
                device(2),
                &InputMessage::Floor {
                    session: s + 99,
                    active: true,
                    holder: None,
                },
                30,
                &env.inputs(),
            )
            .is_empty()
        );
        // The target's local user holds it: GuestLocal.
        feed(
            &mut m,
            device(2),
            &InputMessage::Floor {
                session: s,
                active: false,
                holder: None,
            },
            40,
            &env.inputs(),
        );
        assert_eq!(m.remote_floor(), Some(RemoteFloor::GuestLocal));
    }
}
