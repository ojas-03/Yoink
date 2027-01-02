//! The engine's side of the phase-3 control machine (§1.2, §1.6–§1.9).
//!
//! The machine is pure: the engine feeds it resolved crossings,
//! `NetEvent`s and ticks, and executes the [`ControlAction`]s it
//! returns against the platform input stack and the peers' input
//! channels. This file owns that plumbing: the `ControlInputs` context
//! each call needs, the action worklist, and the channel bookkeeping
//! (`Session::input_in`/`input_out`) the actions and channel events
//! share.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use yoink_layout::crossing::Crossing;
use yoink_layout::{Monitor, PxPoint, PxVector};
use yoink_net::endpoint::PeerConnection;
use yoink_platform::{
    CaptureConfig, CaptureEvent, CaptureMode, CursorLoad, HeldKey, HeldState, InputDevices,
    InputError, InputEvent, RoomMap, SessionEvent,
};
use yoink_proto::{Capabilities, DeviceId, InputMessage, MotionDatagram};

use super::Engine;
use super::hands::{ALT, CHANGERS, may_copy};
use super::net;
use crate::contract::Notice;
use crate::control::{ControlAction, ControlInputs, ControlMachine, ControlPhase, ProbeSummary};
use crate::edge::EdgeInputs;
use crate::layout::LayoutMachine;
use crate::layout_wire::{layout_device, proto_device};
use crate::persistence::{DevicePermissions, PersistedSettings};

/// Ordered messages queued while a peer's `input_out` channel is still
/// opening (the `Enter` `OpenInput` precedes, plus at most a back-out
/// `Leave`). Past this they drop — an `Enter` lost means the attempt's
/// deadline cleans up anyway.
const INPUT_PENDING_MAX: usize = 8;

/// The two Windows keys, and Tab.
const WIN: [u16; 2] = [0x5B, 0x5C];
const TAB: u16 = 0x09;

/// The owned halves of [`ControlInputs`] — `online` and `names` live
/// inside the room machine and `per_device` is stored hex-keyed, so a
/// context call rebuilds them.
#[derive(Default)]
pub(super) struct ControlOwned {
    /// Online roster members (I9 check 2).
    online: BTreeSet<DeviceId>,
    /// `Settings::per_device` keyed by device id (I9 check 4).
    per_device: BTreeMap<DeviceId, DevicePermissions>,
    /// Display names for notices.
    pub(super) names: BTreeMap<DeviceId, String>,
    /// Others may use this PC.
    lets_in: bool,
}

/// The session tag of the leg the machine holds with `peer` in channel
/// direction `outbound` (`true` = the channel we opened — `Entering`,
/// `Remote`, a hop; `false` = the peer's channel, an inbound leg).
/// Under mutual control both can exist at once, possibly sharing a
/// session tag — only the channel tells them apart (ADR 0013).
fn leg_direction(machine: &ControlMachine, peer: DeviceId, outbound: bool) -> Option<u32> {
    if outbound {
        machine.out_leg_session(peer)
    } else {
        machine.in_leg_session(peer)
    }
}

/// The session tag of the outstanding `Enter` attempt toward `target`
/// (`Entering` or a `Remote` hop's `pending`) — the session an
/// `OpenInput`-spawned channel belongs to.
fn attempt_session(phase: ControlPhase, target: DeviceId) -> Option<u32> {
    match phase {
        ControlPhase::Entering {
            target: t, session, ..
        } if t == target => Some(session),
        ControlPhase::Remote {
            pending: Some(pending),
            ..
        } if pending.target == target => Some(pending.session),
        _ => None,
    }
}

/// How long a target that refused or was busy is left alone before an
/// outward push asks it again.
const CROSS_COOLDOWN_MS: u64 = 1_500;

/// `point` clamped into the union of `monitors`; `None` when the set
/// holds no valid rect.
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
            let dx = i128::from(clamped.x - point.x);
            let dy = i128::from(clamped.y - point.y);
            (dx * dx + dy * dy, clamped)
        })
        .min_by_key(|(d, _)| *d)
        .map(|(_, p)| p)
}

impl Engine {
    /// The `CaptureConfig` the current settings ask for (§1.2, §1.10).
    pub(super) fn capture_config(&self) -> CaptureConfig {
        CaptureConfig {
            panic_hotkey: self.settings.panic_hotkey,
            lock_cursor_hotkey: self.settings.lock_cursor_hotkey,
            send_window_hotkey: self.settings.send_window_hotkey,
        }
    }

    /// Installs the input hooks and starts the heartbeat task (§1.2):
    /// called once at load. A remote session keeps capture and
    /// injection off entirely (§1.14).
    pub(super) fn start_capture(&mut self) {
        let config = self.capture_config();
        let (Some(input), Some(sink)) = (&mut self.input, self.capture_sink.clone()) else {
            return;
        };
        if input.session_events.remote_session() {
            tracing::info!("remote session: input capture is not installed");
            return;
        }
        match input.capture.start(sink) {
            Ok(heartbeat) => {
                input.capture.configure(config);
                // The machine drives `Swallow`; until it says otherwise
                // events only flow through.
                input.capture.set_mode(CaptureMode::Observe);
                self.heartbeat_task = Some(tokio::spawn(net::heartbeat(heartbeat)));
            }
            Err(e) => {
                tracing::warn!(error = %e, "input hooks could not be installed; input sharing is off");
            }
        }
    }

    /// Stops the hooks at shutdown (I10: no swallow mode, hidden cursor
    /// or overlay survives the engine).
    pub(super) fn stop_capture(&mut self) {
        if let Some(task) = self.heartbeat_task.take() {
            task.abort();
        }
        if let Some(input) = &mut self.input {
            input.capture.stop();
        }
    }

    /// Applies the current hotkey settings to the live capture —
    /// `SetPanicHotkey`/`SetLockCursorHotkey` reach the hook without a
    /// restart.
    pub(super) fn reconfigure_capture(&self) {
        if let Some(input) = &self.input {
            input.capture.configure(self.capture_config());
        }
    }

    /// Saves and applies hotkeys, refusing a set that would leave
    /// the panic hotkey unreachable (I2). The UI checks too, but the
    /// command is the boundary every caller crosses.
    pub(super) fn set_hotkeys(&mut self, hotkeys: CaptureConfig) {
        if !hotkeys.is_usable() {
            tracing::warn!("hotkey change refused: the chord cannot work as a global hotkey");
            return;
        }
        self.update_settings(|s| {
            s.panic_hotkey = hotkeys.panic_hotkey;
            s.lock_cursor_hotkey = hotkeys.lock_cursor_hotkey;
            s.send_window_hotkey = hotkeys.send_window_hotkey;
        });
        self.reconfigure_capture();
    }

    /// The owned pieces of [`ControlInputs`].
    pub(super) fn control_owned(&self) -> ControlOwned {
        let mut owned = ControlOwned::default();
        // Paired devices first, so a notice about one that already left
        // the room still names it; the roster's names win.
        for peer in &self.view.trusted_peers {
            owned.names.insert(peer.device_id, peer.name.clone());
        }
        if let Some(room) = &self.room {
            for member in room.roster() {
                owned.names.insert(member.device_id, member.name.clone());
                if member.online {
                    owned.online.insert(member.device_id);
                }
            }
        }
        owned.per_device = self
            .settings
            .per_device
            .iter()
            .filter_map(|(key, perms)| DeviceId::from_hex(key).map(|id| (id, perms.clone())))
            .collect();
        owned.lets_in = self.lets_in();
        owned
    }

    /// A fresh [`ControlInputs`] over `owned` and the given fields —
    /// an associated fn (not `&self`) so `self.control` can be mutably
    /// borrowed while the machine consults the context. A device
    /// without an input stack reports `allow_control: false` — it could
    /// never inject, so it must not grant control.
    fn control_ctx<'a>(
        layout: &'a LayoutMachine,
        input: Option<&'a InputDevices>,
        settings: &'a PersistedSettings,
        owned: &'a ControlOwned,
    ) -> ControlInputs<'a> {
        ControlInputs {
            layout: layout.layout(),
            displays: layout.displays(),
            online: &owned.online,
            per_device: &owned.per_device,
            names: &owned.names,
            allow_control: owned.lets_in && input.is_some(),
            sharing_paused: settings.sharing_paused,
            remote_session: input.is_some_and(|i| i.session_events.remote_session()),
        }
    }

    /// What our own cursor is up to.
    pub(super) fn control_phase(&self) -> ControlPhase {
        self.control
            .as_ref()
            .map_or(ControlPhase::Local, ControlMachine::phase)
    }

    /// Runs `f` on the control machine and applies the actions it
    /// returns. A no-op without an identity (there is no machine).
    pub(super) fn drive_control(
        &mut self,
        f: impl FnOnce(&mut ControlMachine) -> Vec<ControlAction>,
    ) {
        let Some(control) = &mut self.control else {
            return;
        };
        let actions = f(control);
        self.apply_control(actions);
    }

    /// Like [`Engine::drive_control`] for machine methods that need the
    /// room context.
    pub(super) fn drive_control_ctx(
        &mut self,
        f: impl FnOnce(&mut ControlMachine, &ControlInputs<'_>) -> Vec<ControlAction>,
    ) {
        let owned = self.control_owned();
        // Field borrows so `self.control` stays mutably borrowed while
        // the machine consults the context.
        let ctx = Self::control_ctx(&self.layout, self.input.as_ref(), &self.settings, &owned);
        let Some(control) = &mut self.control else {
            return;
        };
        let actions = f(control, &ctx);
        self.apply_control(actions);
    }

    /// `on_channel_down` for our side with the current context: used
    /// when an `OpenInput` could not even start (no canonical conn) so
    /// the attempt ends the way a refused open would.
    fn control_link_down(&mut self, peer: DeviceId) -> Vec<ControlAction> {
        let owned = self.control_owned();
        let ctx = Self::control_ctx(&self.layout, self.input.as_ref(), &self.settings, &owned);
        self.control
            .as_mut()
            .map(|machine| machine.on_channel_down(peer, true, &ctx))
            .unwrap_or_default()
    }

    /// The control machine's share of the event loop's fine tick: the
    /// `Enter` deadline and the session lease (§1.7).
    pub(super) fn on_control_tick(&mut self) {
        let now = self.clock.now_ms();
        self.drive_control_ctx(|machine, ctx| machine.tick(now, ctx));
        self.clipboard_tick();
        self.drag_tick();
    }

    /// A capture event from the input thread: input events feed the
    /// machine's `on_local_input`; the control events end or steer
    /// sessions (I2 panic, I1 watchdog, §1.10 cursor lock).
    pub(super) fn on_capture_event(&mut self, event: CaptureEvent) {
        match event {
            CaptureEvent::Input(input) => {
                self.on_own_input(input);
                if matches!(input, InputEvent::MouseMove { .. }) {
                    self.own_mouse_moved();
                }
            }
            CaptureEvent::Kept(input) => self.on_kept(input),
            // I2: the hook already restored `Observe` without waiting for this.
            CaptureEvent::PanicHotkey => self.take_back_control(),
            CaptureEvent::WatchdogTripped => {
                // I1: the hook dropped `Swallow` after 2 s without a
                // beat; the sessions it guarded end fail-open.
                self.let_go();
                self.drive_control(ControlMachine::on_session_event);
            }
            CaptureEvent::HookReinstalled => {}
            CaptureEvent::SendWindow => self.send_window_hotkey(),
            CaptureEvent::LockCursorToggled => {
                // §1.10: a runtime toggle, not a persisted setting.
                self.view.cursor_locked = !self.view.cursor_locked;
                self.dirty = true;
            }
        }
    }

    /// Everything is this PC's own user's again: the machine ends every leg.
    pub(super) fn take_back_control(&mut self) {
        self.drop_loads();
        self.own_input_here(true);
        self.let_go();
        self.drive_control(ControlMachine::on_panic);
    }

    /// This PC's own user did something, whoever has done it for the programs.
    pub(super) fn on_own_input(&mut self, input: InputEvent) {
        self.own_input_here(matches!(input, InputEvent::Key { down: true, .. }));
        self.note_own_input(&input);
        match input {
            InputEvent::MouseMove { x, y } => {
                self.cursor_pos = self.on_our_screens(PxPoint { x, y });
                self.edge_watch.moved(false);
                self.own_cursor_moved();
            }
            InputEvent::MouseDelta { .. } => self.edge_watch.moved(true),
            InputEvent::MouseButton { button, down, .. } => {
                self.edge.on_button(button, down);
                self.on_own_button(button, down);
            }
            InputEvent::Key { vk, down, .. } if self.escape_ends_load(vk, down) => return,
            _ => {}
        }
        if presses(&input) && !matches!(self.control_phase(), ControlPhase::Remote { .. }) {
            self.clipboard_actor(false);
            if may_copy(&input) {
                self.own_clipboard_here();
            }
        }
        let now = self.clock.now_ms();
        self.drive_control_ctx(|machine, ctx| machine.on_local_input(input, now, ctx));
        // After the machine: a `Remote` delta has moved `vpos`.
        if let InputEvent::MouseDelta { dx, dy } = input {
            self.on_edge_push(PxVector { dx, dy });
        }
    }

    /// The place on our monitors that is nearest to this one. Some pipelines report
    /// a pixel past the edge line, and the edge trigger's tolerance is narrow: an
    /// off-union position would silently miss.
    fn on_our_screens(&self, point: PxPoint) -> PxPoint {
        let own = self.identity.as_ref().map(|identity| identity.device_id());
        let monitors = own.and_then(|id| self.layout.displays().get(&layout_device(id)));
        let nearest = monitors.and_then(|monitors| clamp_to_union(monitors, point));
        nearest.unwrap_or(point)
    }

    /// Runs a raw delta through the §1.10 edge trigger and starts any
    /// crossing it fires. Raw deltas are the only motion that still
    /// arrives while the cursor is pinned at a screen edge (§1.4); the
    /// pointer is the hook's last cursor position while `Local` and the
    /// machine's `vpos` while `Remote`.
    fn on_edge_push(&mut self, delta: PxVector) {
        if self.is_mouse_lent() && self.is_own_hand_here() {
            // Somebody holds something with it.
            return;
        }
        let (Some(machine), Some(identity)) = (&self.control, &self.identity) else {
            return;
        };
        let phase = machine.phase();
        let pos = match phase {
            ControlPhase::Remote { .. } => machine.vpos(),
            _ => self.cursor_pos,
        };
        let sessions = &self.sessions;
        let room = self.room.as_ref();
        let now = self.clock.now_ms();
        let cooldown = self.cross_cooldown;
        let cannot_enter = |peer: DeviceId| {
            let member = room.is_some_and(|room| {
                room.roster()
                    .iter()
                    .any(|m| m.device_id == peer && m.online)
            });
            !member
                || cooldown.is_some_and(|(target, until)| target == peer && now < until)
                || sessions
                    .get(&peer)
                    .is_some_and(|s| !s.capabilities.contains(Capabilities::INPUT))
        };
        let ctx = EdgeInputs {
            layout: self.layout.layout(),
            displays: self.layout.displays(),
            self_id: identity.device_id(),
            phase,
            cursor_locked: self.view.cursor_locked,
            sharing_paused: self.settings.sharing_paused,
            foreground: self.input.as_ref().map(|input| &*input.foreground),
            cannot_enter: &cannot_enter,
        };
        let Some(crossing) = self.edge.on_move(&ctx, pos, delta, now) else {
            self.edge_watch.held(&self.edge, &ctx, pos, delta, now);
            return;
        };
        if !self.edge.is_held() || self.leaves_with_button(&crossing) {
            self.cross(crossing);
        }
    }

    /// Our cursor leaves the PC it is on.
    pub(super) fn cross(&mut self, crossing: Crossing) {
        let now = self.clock.now_ms();
        self.last_crossing = Some(proto_device(crossing.to));
        let at = self.cursor_pos;
        self.drive_control(|machine| {
            machine.on_crossing(proto_device(crossing.to), crossing.entry, at, now)
        });
    }

    /// A session/power notification (§1.14): every one ends all input
    /// sessions fail-open.
    pub(super) fn on_session_event(&mut self, event: SessionEvent) {
        tracing::info!(?event, "session event; ending input sessions");
        self.drop_loads();
        match event {
            SessionEvent::Locked => self.hands.locked = true,
            SessionEvent::Unlocked => self.hands.locked = false,
            _ => {}
        }
        self.let_go();
        self.drive_control(ControlMachine::on_session_event);
        if let Some(input) = &self.input {
            input.capture.forget_held();
        }
    }

    /// An input channel ended or failed to open (T4b review: the
    /// `InputDown` interception). See [`Engine::input_channel_down`].
    pub(super) fn on_input_down(
        &mut self,
        conn: &PeerConnection,
        channel_id: u64,
        opened: bool,
        session_tag: Option<u32>,
    ) {
        self.input_channel_down(
            conn.peer_device_id,
            conn.stable_id(),
            channel_id,
            opened,
            session_tag,
        );
    }

    /// The channel `channel_id` on `peer`'s conn `stable_id` is gone.
    /// Per-channel identity (T4b review): only the stored handle whose
    /// `channel_id` matches is dropped — a re-opened channel or the
    /// peer's cross-attempt may share the conn — and the machine hears
    /// `on_channel_down` when the dead channel was the stored one for
    /// a direction in which a leg or attempt lives (`opened` for our
    /// `Entering`/`Remote` legs, accepted for `ControlledBy` — both
    /// sides allocate tags from 1, so under mutual control a tag alone
    /// collides and only the channel tells legs apart, ADR 0013), and
    /// no newer channel stored for that direction. A channel that
    /// never came up (refused or timed-out open) has a fresh id and no
    /// stored handle, so it ends its attempt like a refusal.
    pub(super) fn input_channel_down(
        &mut self,
        peer: DeviceId,
        stable_id: usize,
        channel_id: u64,
        opened: bool,
        session_tag: Option<u32>,
    ) {
        let expected = self
            .control
            .as_ref()
            .and_then(|machine| leg_direction(machine, peer, opened));
        let Some(session) = self.sessions.get_mut(&peer) else {
            return;
        };
        if session.stable_id != stable_id {
            return;
        }
        let slot = if opened {
            &mut session.input_out
        } else {
            &mut session.input_in
        };
        let current = match slot.as_ref() {
            None => true,
            Some(input) if input.channel_id == channel_id => {
                *slot = None;
                if opened {
                    session.out_session = None;
                    session.input_pending.clear();
                } else {
                    session.in_session = None;
                }
                true
            }
            // A newer channel replaced this one: stale, ignored.
            Some(_) => false,
        };
        tracing::debug!(peer = %peer.short_hex(), channel_id, opened, current, "input channel ended");
        // The stored channel is the leg's transport whichever session
        // tag it last learned (ADR 0014) — a warm channel keeps its old
        // tag while a new attempt rides it.
        let _ = session_tag;
        if current && expected.is_some() {
            self.drive_control_ctx(|machine, ctx| machine.on_channel_down(peer, opened, ctx));
        }
    }

    /// Ends every control leg fail-open — on a host change, leaving the
    /// room, or losing membership (§1.12).
    pub(super) fn end_control_sessions(&mut self) {
        self.drive_control(ControlMachine::on_host_changed);
    }

    /// Executes the machine's actions against the platform input stack
    /// and the peers' input channels (§1.6). `SendInputMsg` for a
    /// channel still opening queues until `InputUp`; `OpenInput` spawns
    /// `input_opener` on the canonical conn, waits for a member link
    /// still dialing (§1.13), and otherwise fails like a refused open.
    fn apply_control(&mut self, actions: Vec<ControlAction>) {
        // Motion is the hot path (hundreds of batches a second while a
        // cursor crosses): a batch of nothing but motion, injection,
        // sprites and RTT samples leaves the snapshot as it was, so it
        // must not republish it — every publish clones the whole view
        // and re-renders the window, which stole frames from the cursor
        // under load (alpha build 18: 20–30 fps while controlled).
        let quiet = actions.iter().all(|a| {
            matches!(
                a,
                ControlAction::SendMotion(_)
                    | ControlAction::Inject(InputEvent::MouseMove { .. })
                    | ControlAction::SyncGuests(_)
                    | ControlAction::RttSample { .. }
            )
        });
        let mut pending: VecDeque<ControlAction> = actions.into();
        while let Some(action) = pending.pop_front() {
            match action {
                ControlAction::SetCapture(mode) => {
                    if let Some(input) = &self.input {
                        input.capture.set_mode(mode);
                    }
                    self.end_loan();
                }
                // Parked away from edges and hot corners while hidden:
                // the machine tracks `vpos`, not the hardware cursor. The
                // park's `SetCursorPos` reaches the hook as a non-injected
                // move, which is harmless — while `Remote` only raw deltas
                // forward motion (`SetCursorPos` produces none) and the
                // trigger reads `vpos`.
                ControlAction::HideCursor => {
                    if let Some(input) = &mut self.input
                        && let Err(e) = input.cursor.hide().and_then(|()| input.cursor.park())
                    {
                        tracing::warn!(error = %e, "the cursor could not be hidden");
                    }
                }
                ControlAction::ShowCursorAt(at) => {
                    // The machine can fold buffered pushes past the
                    // union; a restore must land on a real monitor.
                    let at = self.on_our_screens(at);
                    if self.is_mouse_lent() {
                        self.cursor_pos = at;
                        self.stop_acting();
                        self.mouse_home();
                    }
                    if let Some(input) = &mut self.input {
                        match input.cursor.show_at(at) {
                            // The cursor is at `at` now: the `InjectLocal`
                            // that follows must release buttons there, not
                            // drag it back to where it was parked or pinned.
                            Ok(()) => self.cursor_pos = at,
                            Err(e) => {
                                tracing::warn!(error = %e, "the cursor could not be restored");
                            }
                        }
                    }
                }
                ControlAction::EnsurePeerLink(target) => self.ensure_peer_link(target),
                ControlAction::OpenInput(target) => {
                    let attempt = self
                        .control
                        .as_ref()
                        .and_then(|machine| attempt_session(machine.phase(), target));
                    // The peer's control `Hello` did not offer INPUT
                    // (no input stack, an older build, a remote
                    // session): it runs no acceptor, so an open would
                    // only hang for `CHANNEL_OPEN_TIMEOUT`. The attempt
                    // ends now, like a refused open; the link stays.
                    let input_capable = self
                        .sessions
                        .get(&target)
                        .is_some_and(|s| s.capabilities.contains(Capabilities::INPUT));
                    match (self.links.get(&target).cloned(), attempt) {
                        (Some(_), Some(_)) if !input_capable => {
                            tracing::debug!(peer = %target.short_hex(), "peer does not offer INPUT; the attempt ends");
                            pending.extend(self.control_link_down(target));
                        }
                        (Some(conn), Some(session)) => {
                            // ADR 0014: a live channel from a previous
                            // leg carries this `Enter` — no new open.
                            let warm = self
                                .sessions
                                .get(&target)
                                .is_some_and(|s| s.input_out.is_some());
                            if !warm && let Some(hello) = self.local_hello() {
                                tokio::spawn(net::input_opener(
                                    conn,
                                    hello,
                                    session,
                                    Arc::clone(&self.clock),
                                    self.net_tx.clone(),
                                ));
                            }
                            if let Some(s) = self.sessions.get_mut(&target) {
                                s.out_session = Some(session);
                                if let Some(input) = &s.input_out {
                                    // A warm channel's meter restarts
                                    // with the new leg and its pings
                                    // carry the new tag: the session-end
                                    // log and the lease stay per-session
                                    // (ADR 0014).
                                    input.meter.reset();
                                    s.out_meter = Some(Arc::clone(&input.meter));
                                    if let Some(tag) = &input.ping_tag {
                                        tag.store(session, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        // A member link is still coming up: the open waits
                        // for its control channel, under the attempt's
                        // deadline (§1.13).
                        (None, Some(session)) if self.peer_links.contains_key(&target) => {
                            if let Some(link) = self.peer_links.get_mut(&target) {
                                // A replaced attempt's queue is stale.
                                if link.awaiting != Some(session) {
                                    link.pending.clear();
                                }
                                link.awaiting = Some(session);
                            }
                        }
                        (None, _) => {
                            tracing::debug!(peer = %target.short_hex(), "no link for the input channel; the attempt ends");
                            pending.extend(self.control_link_down(target));
                        }
                        // The machine moved on while the actions were in
                        // flight (the attempt already ended).
                        (Some(_), None) => {}
                    }
                }
                ControlAction::SendInputMsg { to, msg, inbound } => {
                    // Session-lifecycle messages, outbound side: rare
                    // enough to log at INFO — a bug report can then
                    // pair "enter sent" with the peer's answer.
                    match &msg {
                        InputMessage::Enter { session, .. } => {
                            tracing::info!(peer = %to.short_hex(), session, "enter sent");
                        }
                        InputMessage::EnterAnswer { session, answer } => {
                            tracing::info!(peer = %to.short_hex(), session, ?answer, "enter answer sent");
                        }
                        InputMessage::Leave { session } => {
                            tracing::info!(peer = %to.short_hex(), session, "leave sent");
                        }
                        InputMessage::Fault { session, kind } => {
                            tracing::info!(peer = %to.short_hex(), session, ?kind, "fault sent");
                        }
                        _ => {}
                    }
                    self.send_input(to, msg, inbound);
                }
                ControlAction::SendMotion(at) => self.send_motion(at),
                ControlAction::Inject(event) => {
                    if self.is_for_yoink(&event) {
                        continue;
                    }
                    self.visitor_comes_first();
                    let Some(event) = self.visitor_event(event) else {
                        continue;
                    };
                    if presses(&event) {
                        self.clipboard_actor(true);
                    }
                    let blocked = match &mut self.input {
                        Some(input) => match input.injector.inject(&event) {
                            Ok(()) => false,
                            // §1.5/§1.7 `Fault`: a secure desktop or an
                            // elevated window took the injection.
                            Err(InputError::Blocked) => true,
                            Err(e) => {
                                tracing::warn!(error = %e, "injected input failed");
                                false
                            }
                        },
                        None => false,
                    };
                    if let InputEvent::MouseMove { x, y } = event {
                        self.visitor_drag_moved(PxPoint { x, y });
                    }
                    if blocked {
                        let now = self.clock.now_ms();
                        pending.extend(
                            self.control
                                .as_mut()
                                .map(|machine| machine.on_inject_blocked(now))
                                .unwrap_or_default(),
                        );
                    }
                }
                ControlAction::InjectLocal(held) => self.inject_local(held),
                ControlAction::ReleaseAll => {
                    self.before_release_all();
                    if let Some(input) = &mut self.input {
                        input.injector.release_all();
                    }
                }
                // ADR 0011: guest-cursor sprites land at motion rate.
                // Every set goes straight to the overlay, which wakes
                // its window once per burst and draws the newest — a
                // throttle here held the resting position back until
                // the next 250 ms tick, so a sprite paused stale and
                // then jumped (alpha build 19).
                ControlAction::SyncGuests(guests) => self.set_visitors(guests),
                ControlAction::EmitNotice(notice) => {
                    // A refused or busy target is not asked again on every
                    // outward delta (the alpha saw 13 refusals a second).
                    if matches!(
                        notice,
                        Notice::ControlRefused { .. }
                            | Notice::ControlBusy { .. }
                            | Notice::InputBlocked { .. }
                    ) && let Some(target) = self.last_crossing
                    {
                        let until = self.clock.now_ms().saturating_add(CROSS_COOLDOWN_MS);
                        self.cross_cooldown = Some((target, until));
                    }
                    self.raise(notice);
                }
                // I6: numbers and the short peer id only.
                ControlAction::RttSample { peer, rtt_ms } => {
                    tracing::debug!(rtt_ms, peer = %peer.short_hex(), "pong");
                }
                ControlAction::SessionEnded { peer, session, rtt } => {
                    self.log_session_end(peer, session, rtt);
                }
            }
        }
        self.sync_map();
        self.reap_input_channels();
        if !quiet {
            self.clipboard_tick();
            self.drag_tick();
        }
        if !quiet || self.control_view() != (self.view.control, self.view.floor) {
            self.dirty = true;
        }
    }

    /// Nobody but this PC's own user can use Yoink itself here. Whether a visitor is
    /// about to: then that is not done, and a word beside his cursor says why. What he
    /// has pressed somewhere else he can let go of anywhere.
    fn is_for_yoink(&mut self, event: &InputEvent) -> bool {
        let Some(input) = &self.input else {
            return false;
        };
        let (yoink, held) = (&input.foreground, input.injector.held());
        let holds = |keys: &[u16]| held.keys.iter().any(|key| keys.contains(&key.vk));
        let control = self.control.as_ref();
        let visitor = control.and_then(|control| control.floor_holder());
        let refused = match *event {
            InputEvent::MouseButton {
                down: true, x, y, ..
            } => yoink.yoink_has_mouse(PxPoint { x, y }),
            InputEvent::Wheel { .. } => {
                let at = visitor.and_then(|peer| control?.in_leg_pos(peer));
                return at.is_some_and(|at| yoink.yoink_has_mouse(at));
            }
            // Those that Windows itself listens to are not for Yoink.
            InputEvent::Key { down: true, vk, .. } => {
                let for_windows = holds(&WIN) || holds(&ALT) && vk == TAB;
                !(CHANGERS.contains(&vk) || for_windows) && yoink.yoink_has_keys()
            }
            InputEvent::Key {
                scan_code,
                vk,
                extended,
                ..
            } => {
                let key = HeldKey {
                    scan_code,
                    vk,
                    extended,
                };
                return !held.keys.contains(&key) && yoink.yoink_has_keys();
            }
            _ => false,
        };
        if refused {
            self.hint(visitor, CursorLoad::NotYours);
        }
        refused
    }

    /// Shows the room map this moment calls for (see
    /// [`room_map`](crate::minimap::room_map)), or takes it down: every
    /// way a session ends passes through here. Runs at motion rate.
    pub(super) fn sync_map(&mut self) {
        let map = self.room_map();
        if map == self.map {
            return;
        }
        if let Some(input) = &mut self.input {
            if self.map.is_none() {
                input.overlay.set_placement(self.settings.minimap_placement);
            }
            input.overlay.set_map(map.clone());
        }
        self.map = map;
    }

    /// What the map should show right now.
    fn room_map(&self) -> Option<RoomMap> {
        let machine = self.control.as_ref()?;
        let own = layout_device(self.identity.as_ref()?.device_id());
        let away = match machine.phase() {
            ControlPhase::Remote { target, .. } => Some((layout_device(target), machine.vpos())),
            _ => None,
        };
        let visitors: Vec<_> = machine
            .in_leg_peers()
            .into_iter()
            .map(layout_device)
            .collect();
        if away.is_none() && visitors.is_empty() {
            return None;
        }
        let members = self
            .room
            .iter()
            .flat_map(|room| room.roster())
            .filter(|member| member.online)
            .map(|member| layout_device(member.device_id))
            .chain([own])
            .collect();
        let (layout, displays) = (self.layout.layout(), self.layout.displays());
        crate::minimap::room_map(layout, displays, &members, own, away, &visitors)
    }

    /// Queues `msg` on the peer's input channel (best-effort ordered
    /// stream, §1.1). `inbound` picks the channel the peer opened into
    /// us — the machine knows which leg every message belongs to (ADR
    /// 0013: both legs can carry the same session tag); `!inbound`
    /// rides our channel, or queues until its `InputUp` while the
    /// channel is still opening.
    pub(super) fn send_input(&mut self, to: DeviceId, msg: InputMessage, inbound: bool) {
        let Some(session) = self.sessions.get_mut(&to) else {
            // An attempt waiting for its member link: the messages
            // follow the deferred open. An inbound-channel message is
            // bound to a live session's channel — never queue one.
            match self.peer_links.get_mut(&to) {
                Some(link)
                    if link.awaiting.is_some()
                        && link.pending.len() < INPUT_PENDING_MAX
                        && !inbound =>
                {
                    link.pending.push_back(msg);
                }
                _ => {
                    tracing::trace!(peer = %to.short_hex(), "input message for a peer with no link; dropped");
                }
            }
            return;
        };
        // A `Floor` ruling needs `Capabilities::FLOOR` in the shared
        // set (ADR 0011): a peer that never advertised it cannot decode
        // the variant, and the bad frame would end its input channel.
        if matches!(msg, InputMessage::Floor { .. })
            && !session.capabilities.contains(Capabilities::FLOOR)
        {
            tracing::trace!(peer = %to.short_hex(), "floor ruling for a peer without FLOOR support; dropped");
            return;
        }
        let channel = if inbound {
            &mut session.input_in
        } else {
            &mut session.input_out
        };
        match channel {
            Some(input) => {
                if input.writer.try_send(msg).is_err() {
                    tracing::debug!(peer = %to.short_hex(), "input queue full or the channel ended; message dropped");
                }
            }
            None if !inbound => {
                if session.input_pending.len() >= INPUT_PENDING_MAX {
                    tracing::debug!(peer = %to.short_hex(), "pending input queue full; message dropped");
                } else {
                    session.input_pending.push_back(msg);
                }
            }
            None => {
                tracing::trace!(peer = %to.short_hex(), "input message for an ended channel; dropped");
            }
        }
    }

    /// The machine's newest `vpos` for the live `Remote` target,
    /// stamped with the session tag and an increasing sequence number
    /// onto the channel's latest-wins motion slot (§1.7).
    fn send_motion(&mut self, at: PxPoint) {
        let Some(ControlPhase::Remote {
            target,
            session: tag,
            ..
        }) = self.control.as_ref().map(ControlMachine::phase)
        else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&target) else {
            return;
        };
        let Some(input) = &session.input_out else {
            return;
        };
        session.motion_seq = session.motion_seq.wrapping_add(1);
        input
            .motion
            .send_replace(MotionDatagram::new(tag, session.motion_seq, at.x, at.y));
    }

    /// The P3-T10 summary of an ended `Remote` leg: the machine's round
    /// trips plus the motion counters of the channel the leg rode (zero
    /// when it never came up). Numbers only (I6).
    fn log_session_end(&mut self, peer: DeviceId, session: u32, rtt: ProbeSummary) {
        let meter = self
            .sessions
            .get_mut(&peer)
            .and_then(|s| s.out_meter.take());
        let (motion_sent, max_motion_per_sec) =
            meter.map_or((0, 0), |m| (m.sent(), m.max_per_sec()));
        tracing::info!(
            peer = %peer.short_hex(),
            session,
            rtt_count = rtt.count,
            rtt_min_ms = rtt.min_ms,
            rtt_p50_ms = rtt.p50_ms,
            rtt_p95_ms = rtt.p95_ms,
            rtt_p99_ms = rtt.p99_ms,
            rtt_max_ms = rtt.max_ms,
            motion_sent,
            max_motion_per_sec,
            "input session ended"
        );
    }

    /// The local half of a `Remote` return (§1.11): a key-up for every
    /// key the local OS still thinks is down, and a button-up at the
    /// cursor's position — the exit point `ShowCursorAt` just set, as
    /// an injected button carries an absolute move. Best-effort like
    /// remote `Inject`.
    fn inject_local(&mut self, held: HeldState) {
        let Some(input) = &mut self.input else {
            return;
        };
        for key in &held.keys {
            let _ = input.injector.inject(&InputEvent::Key {
                scan_code: key.scan_code,
                vk: key.vk,
                extended: key.extended,
                down: false,
            });
        }
        for button in &held.buttons {
            let _ = input.injector.inject(&InputEvent::MouseButton {
                button: *button,
                down: false,
                x: self.cursor_pos.x,
                y: self.cursor_pos.y,
            });
        }
    }

    /// Channels we opened to peers stay up across leg ends (ADR 0014):
    /// legs are told apart by direction and per-message session tags,
    /// so a live channel carries the next `Enter` without a fresh
    /// open — a repeated crossing costs ~1 RTT. A channel ends with the
    /// transport (`InputDown`), the peer link, or the session row — the
    /// peer's channel (`input_in`) is left to its owner either way.
    pub(super) fn reap_input_channels(&mut self) {
        let Some(machine) = self.control.as_ref() else {
            return;
        };
        let phase = machine.phase();
        // A deferred open whose attempt ended (deadline, refusal) is
        // dropped; the link itself stays (§1.13).
        for (peer, link) in &mut self.peer_links {
            if link.awaiting.is_some() && attempt_session(phase, *peer) != link.awaiting {
                link.awaiting = None;
                link.pending.clear();
            }
        }
    }

    /// The control channel of a member link came up: an `Enter` attempt
    /// that waited for it opens its input channel now, its queued
    /// messages ahead of anything newer. An attempt that already ended
    /// leaves the link idle.
    pub(super) fn open_awaited_input(&mut self, peer: DeviceId) {
        let Some(link) = self.peer_links.get_mut(&peer) else {
            return;
        };
        let (awaiting, queued) = (link.awaiting.take(), std::mem::take(&mut link.pending));
        let live = self
            .control
            .as_ref()
            .and_then(|machine| attempt_session(machine.phase(), peer));
        if awaiting.is_none() || awaiting != live {
            return;
        }
        if let Some(session) = self.sessions.get_mut(&peer) {
            // The attempt's `Enter` goes first: anything routed to the
            // session between adoption and `ControlUp` is newer.
            let newer = std::mem::replace(&mut session.input_pending, queued);
            session.input_pending.extend(newer);
        }
        self.apply_control(vec![ControlAction::OpenInput(peer)]);
    }

    /// Test builds: feeds `Command::SimulateCrossing` to the machine —
    /// the call [`Engine::on_edge_push`] makes, minus the geometry.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn simulate_crossing(&mut self, target: DeviceId, entry: PxPoint, at: PxPoint) {
        let now = self.clock.now_ms();
        self.drive_control(|machine| machine.on_crossing(target, entry, at, now));
    }

    /// Test builds: `Command::DropInputChannels` — drops both channel
    /// handles to `peer`; their writers finish, and the `InputDown`s
    /// that follow on both sides drive the machines.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn drop_input_channels(&mut self, peer: DeviceId) {
        if let Some(session) = self.sessions.get_mut(&peer) {
            session.input_out = None;
            session.input_in = None;
            session.input_pending.clear();
        }
    }
}

/// Whether `event` is a key or button going down.
fn presses(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Key { down: true, .. } | InputEvent::MouseButton { down: true, .. }
    )
}
