//! The edge trigger (phase-3 plan §1.10): decides, from raw pointer
//! motion, when the cursor crosses a linked edge.
//!
//! Pure like [`ControlMachine`](crate::ControlMachine): no I/O, no clock.
//! The engine feeds it every raw delta together with an [`EdgeInputs`]
//! snapshot of what may suppress a crossing, and hands any [`Crossing`] it
//! returns to [`ControlMachine::on_crossing`](crate::ControlMachine::on_crossing).
//!
//! The pointer is the local cursor while `Local` and the virtual cursor
//! (`vpos`, target space) while `Remote` — the latter is how hops and the
//! homeward crossing fire.

use yoink_layout::crossing::{Crossing, resolve_crossing};
use yoink_layout::{DisplayMap, Layout, LinkId, PxPoint, PxVector, Side};
use yoink_platform::{ForegroundState, MouseButton};
use yoink_proto::DeviceId;

use crate::control::ControlPhase;
use crate::layout_wire::{layout_device, proto_device};

/// Outward travel, in pixels, a held button needs before a crossing fires
/// (§1.17): a drag that merely touches an edge stays local.
pub const DRAG_PUSH_PX: i64 = 48;

/// The window [`DRAG_PUSH_PX`] must accumulate within (§1.17).
pub const DRAG_PUSH_MS: u64 = 400;

/// Pixels at either end of a monitor edge where no crossing fires
/// (§1.17), so flinging the cursor into a corner never leaves the device.
pub const CORNER_DEAD_PX: i64 = 4;

/// Travel, in pixels, away from where a crossing landed before the edge
/// it came through can be crossed back. The cursor lands 2 px inside
/// that edge, so without this a wobble while clicking (common on a
/// touchpad) sent it straight home (alpha finding).
pub const REARM_PX: i32 = 20;

/// The alternative re-arm: a sustained outward push against the just-
/// arrived edge is a deliberate return, not a wobble — net-outward
/// delta accumulated while the edge is shut.
pub const REARM_PUSH_PX: i64 = 40;
/// The window [`REARM_PUSH_PX`] must accumulate within.
pub const REARM_PUSH_MS: u64 = 600;

/// What one trigger call consults: the layout, the phase and every
/// §1.10 suppression input. The engine builds one per raw delta.
pub struct EdgeInputs<'a> {
    /// The room layout.
    pub layout: &'a Layout,
    /// The monitors every device last reported.
    pub displays: &'a DisplayMap,
    /// This device.
    pub self_id: DeviceId,
    /// The control machine's phase: `Local` pushes against this device's
    /// edges, `Remote` without a pending hop against the target's; every
    /// other phase has an `Enter` outstanding. Being controlled does not
    /// suppress a crossing — `Local` with in-legs still pushes out
    /// (ADR 0013).
    pub phase: ControlPhase,
    /// The "lock cursor to this PC" toggle.
    pub cursor_locked: bool,
    /// `Settings::sharing_paused`.
    pub sharing_paused: bool,
    /// Exclusive-fullscreen detection; `None` without an input stack.
    /// Queried only once a push would otherwise count.
    pub foreground: Option<&'a dyn ForegroundState>,
    /// Whether `peer` cannot be entered: not an online room member (a
    /// device that left still has nodes and links in the layout), or its
    /// negotiated capabilities are known to lack INPUT. A member with no
    /// link yet is not known to lack it.
    pub cannot_enter: &'a dyn Fn(DeviceId) -> bool,
}

impl EdgeInputs<'_> {
    /// The device whose edges the pointer pushes against, or `None` while
    /// crossings are suppressed outright.
    fn source(&self) -> Option<DeviceId> {
        if self.cursor_locked || self.sharing_paused {
            return None;
        }
        match self.phase {
            ControlPhase::Local => Some(self.self_id),
            ControlPhase::Remote {
                target,
                pending: None,
                ..
            } => Some(target),
            _ => None,
        }
    }
}

/// An outward push being accumulated, or the edge a crossing just fired
/// at (kept so pushing on does not fire again).
#[derive(Debug, Clone, Copy)]
struct Push {
    /// The device whose edge it is.
    from: DeviceId,
    /// The link pushed against.
    link: LinkId,
    /// The source end's side, for telling inward from sideways motion.
    side: Side,
    /// When the window opened.
    since_ms: u64,
    /// Outward pixels accumulated in the window.
    sum: i64,
    /// The crossing already fired; re-armed only once the pointer moves
    /// back inward or onto another edge.
    fired: bool,
}

/// The §1.10 detector: fires on the first outward push past a linked span
/// with no button held, and after [`DRAG_PUSH_PX`] of outward travel
/// within [`DRAG_PUSH_MS`] with one held.
#[derive(Debug, Default)]
pub struct EdgeTrigger {
    /// Bit per [`MouseButton`] the capture reports held.
    held: u8,
    /// The push at the current edge, if any.
    push: Option<Push>,
    /// Where the last crossing landed, until the pointer has travelled
    /// [`REARM_PX`] from it on that device.
    arrival: Option<Arrival>,
}

/// The landing of the last crossing: its link stays shut from `device`
/// until the pointer moves [`REARM_PX`] away from `entry`.
#[derive(Debug, Clone, Copy)]
struct Arrival {
    device: DeviceId,
    link: LinkId,
    entry: PxPoint,
    /// The link end's side ON `device` — which way "outward" points.
    entry_side: Side,
    /// Net outward delta pushed against the shut edge.
    pushed_out: i64,
    /// When the current push run started.
    push_since_ms: u64,
}

impl EdgeTrigger {
    /// A trigger with no buttons held and no push under way.
    pub fn new() -> Self {
        Self::default()
    }

    /// A button transition from the capture. Any transition restarts the
    /// sustained push: a press at the edge must earn its crossing anew.
    pub fn on_button(&mut self, button: MouseButton, down: bool) {
        let bit = 1u8 << button as u8;
        if down {
            self.held |= bit;
        } else {
            self.held &= !bit;
        }
        if let Some(push) = &mut self.push {
            push.since_ms = 0;
            push.sum = 0;
        }
    }

    /// Whether a mouse button is held.
    pub fn is_held(&self) -> bool {
        self.held != 0
    }

    /// Forgets the push under way (the room or the session context
    /// changed). Held buttons keep tracking the capture.
    pub fn reset(&mut self) {
        self.push = None;
        self.arrival = None;
    }

    /// A raw delta moved the pointer, now at `pos` in the source device's
    /// space. Returns the crossing to start, if this push fires one.
    pub fn on_move(
        &mut self,
        ctx: &EdgeInputs<'_>,
        pos: PxPoint,
        delta: PxVector,
        now_ms: u64,
    ) -> Option<Crossing> {
        let Some(from) = ctx.source() else {
            self.push = None;
            return None;
        };
        if let Some(arrival) = self.arrival
            && arrival.device == from
            && (pos.x - arrival.entry.x)
                .abs()
                .max((pos.y - arrival.entry.y).abs())
                >= REARM_PX
        {
            self.arrival = None;
        }
        let hit = resolve_crossing(ctx.layout, ctx.displays, &layout_device(from), pos, delta)
            .and_then(|crossing| {
                let side = outside_corners(ctx, from, crossing.link, pos)?;
                Some((crossing, side))
            });
        let Some((crossing, side)) = hit else {
            // Sideways jitter while pressed against the edge keeps the
            // push; moving back inward or to another device ends it.
            if self
                .push
                .is_some_and(|p| p.from != from || outward(p.side, delta) < 0)
            {
                self.push = None;
            }
            // The wobble's other half: an inward-leaning move never
            // resolves a crossing, but it still eats the shut edge's
            // accumulated push.
            if let Some(arrival) = &mut self.arrival
                && arrival.device == from
            {
                if arrival.pushed_out == 0 {
                    arrival.push_since_ms = now_ms;
                }
                arrival.pushed_out =
                    (arrival.pushed_out + outward(arrival.entry_side, delta)).max(0);
            }
            return None;
        };
        let to = proto_device(crossing.to);
        let back_too_soon = self
            .arrival
            .is_some_and(|a| a.device == from && a.link == crossing.link);
        let blocked = (to != ctx.self_id && (ctx.cannot_enter)(to))
            // A local fullscreen app pins only the local cursor; it must
            // never keep a `Remote` pointer from coming home.
            || (from == ctx.self_id && ctx.foreground.is_some_and(|f| f.exclusive_fullscreen()));
        if blocked {
            self.push = None;
            return None;
        }
        let mut rearmed_run = None;
        if back_too_soon {
            self.push = None;
            rearmed_run = Some(self.rearm_by_push(from, crossing.link, side, delta, now_ms)?);
        }
        let same_edge = |p: &Push| p.from == from && p.link == crossing.link;
        let mut push = match self.push {
            Some(p) if same_edge(&p) && p.fired => return None,
            Some(p)
                if same_edge(&p)
                    && p.sum > 0
                    && now_ms.saturating_sub(p.since_ms) <= DRAG_PUSH_MS =>
            {
                p
            }
            _ => match rearmed_run {
                // The re-arming run carries its accumulation into the
                // fresh push — a held-button return isn't made to
                // push the same distance twice — but gets a fresh
                // deadline: the run's window outlives DRAG_PUSH_MS.
                Some(sum) => Push {
                    from,
                    link: crossing.link,
                    side,
                    since_ms: now_ms,
                    sum,
                    fired: false,
                },
                None => Push {
                    from,
                    link: crossing.link,
                    side,
                    since_ms: now_ms,
                    sum: 0,
                    fired: false,
                },
            },
        };
        // A re-armed run's sum already counts this delta; a fresh push
        // still needs it added.
        if rearmed_run.is_none() {
            push.sum += outward(side, delta);
        }
        push.fired = self.held == 0 || push.sum >= DRAG_PUSH_PX;
        self.push = Some(push);
        if push.fired {
            self.arrival = Some(Arrival {
                device: to,
                link: crossing.link,
                entry: crossing.entry,
                // resolve_crossing already found this link's ends on
                // the same layout, so the end exists.
                entry_side: link_side(ctx.layout, crossing.link, crossing.to)
                    .unwrap_or_else(|| side.opposite()),
                pushed_out: 0,
                push_since_ms: now_ms,
            });
        }
        push.fired.then_some(crossing)
    }

    /// Why a push against the source's outer edge does not cross, for
    /// the log. The checks stand in the order [`Self::on_move`] makes
    /// them.
    pub fn why_held(&self, ctx: &EdgeInputs<'_>, pos: PxPoint, delta: PxVector) -> &'static str {
        if ctx.cursor_locked {
            return "the cursor is locked to this PC";
        }
        if ctx.sharing_paused {
            return "sharing is paused";
        }
        let Some(from) = ctx.source() else {
            return "a crossing is under way";
        };
        let crossing = resolve_crossing(ctx.layout, ctx.displays, &layout_device(from), pos, delta);
        let Some(crossing) = crossing else {
            return "no PC is linked to this edge here";
        };
        if outside_corners(ctx, from, crossing.link, pos).is_none() {
            return "too close to a corner";
        }
        let to = proto_device(crossing.to);
        if to != ctx.self_id && (ctx.cannot_enter)(to) {
            return "the PC there is offline, refused just now or takes no input";
        }
        if from == ctx.self_id && ctx.foreground.is_some_and(|f| f.exclusive_fullscreen()) {
            return "a fullscreen app is in front";
        }
        if self.held != 0 {
            return "a mouse button is held and nothing is dragged with it";
        }
        let arrived = |a: Arrival| a.device == from && a.link == crossing.link;
        if self.arrival.is_some_and(arrived) {
            return "it has only just arrived here";
        }
        "it was tried here already; the cursor has to move away first"
    }

    /// While the edge is shut by `arrival`, outward pushes accumulate
    /// toward a second re-arm path: a deliberate return is a sustained
    /// push ([`REARM_PUSH_PX`] within [`REARM_PUSH_MS`]); a wobble's
    /// back-and-forth cancels itself and never gets there. Returns
    /// `Some(sum)` when the push run just re-armed the edge — the
    /// crossing that carried it may fire, and the run's accumulated
    /// outward travel seeds its `Push`.
    fn rearm_by_push(
        &mut self,
        from: DeviceId,
        link: LinkId,
        side: Side,
        delta: PxVector,
        now_ms: u64,
    ) -> Option<i64> {
        let arrival = self.arrival.as_mut()?;
        if arrival.device != from || arrival.link != link {
            return None;
        }
        if now_ms.saturating_sub(arrival.push_since_ms) > REARM_PUSH_MS {
            arrival.pushed_out = 0;
            arrival.push_since_ms = now_ms;
        }
        arrival.pushed_out = (arrival.pushed_out + outward(side, delta)).max(0);
        if arrival.pushed_out >= REARM_PUSH_PX {
            let sum = arrival.pushed_out;
            self.arrival = None;
            Some(sum)
        } else {
            None
        }
    }
}

/// The side of `link`'s end sitting on `device`, if the link and the
/// end exist.
fn link_side(layout: &Layout, link: LinkId, device: yoink_layout::DeviceId) -> Option<Side> {
    let link = layout.links.iter().find(|l| l.id == link)?;
    if link.a.device == device {
        Some(link.a.side)
    } else if link.b.device == device {
        Some(link.b.side)
    } else {
        None
    }
}

/// The outward component of `delta` through an edge on `side`.
fn outward(side: Side, delta: PxVector) -> i64 {
    match side {
        Side::Left => -i64::from(delta.dx),
        Side::Right => i64::from(delta.dx),
        Side::Top => -i64::from(delta.dy),
        Side::Bottom => i64::from(delta.dy),
    }
}

/// The side of `link`'s end on `from` when `pos` lies clear of that
/// monitor edge's corner dead zones, else `None`.
fn outside_corners(
    ctx: &EdgeInputs<'_>,
    from: DeviceId,
    link: LinkId,
    pos: PxPoint,
) -> Option<Side> {
    let from = layout_device(from);
    let link = ctx.layout.links.iter().find(|l| l.id == link)?;
    // `resolve_crossing` never joins a device to itself, so exactly one
    // end is on `from`.
    let end = if link.a.device == from {
        &link.a
    } else {
        &link.b
    };
    let rect = ctx
        .displays
        .get(&from)?
        .iter()
        .find(|m| m.id == end.monitor)?
        .rect;
    let (along, len) = match end.side {
        Side::Left | Side::Right => (
            i64::from(pos.y) - i64::from(rect.top),
            i64::from(rect.height()),
        ),
        Side::Top | Side::Bottom => (
            i64::from(pos.x) - i64::from(rect.left),
            i64::from(rect.width()),
        ),
    };
    (CORNER_DEAD_PX..len - CORNER_DEAD_PX)
        .contains(&along)
        .then_some(end.side)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::{BTreeMap, BTreeSet};

    use yoink_layout::{Direction, EdgeRef, Link, Monitor, MonitorId, PxRect, Span};
    use yoink_testkit::FakeForegroundState;

    use super::*;
    use crate::control::PendingEnter;

    const ME: DeviceId = DeviceId([1; 32]);
    const PEER: DeviceId = DeviceId([2; 32]);
    const THIRD: DeviceId = DeviceId([3; 32]);

    fn monitor(id: &str, rect: (i32, i32, i32, i32), scale_percent: u16) -> Monitor {
        Monitor {
            id: MonitorId(id.to_string()),
            rect: PxRect {
                left: rect.0,
                top: rect.1,
                right: rect.2,
                bottom: rect.3,
            },
            scale_percent,
            primary: false,
        }
    }

    fn end(device: DeviceId, monitor: &str, side: Side) -> EdgeRef {
        EdgeRef {
            device: layout_device(device),
            monitor: MonitorId(monitor.to_string()),
            side,
            span: Span::FULL,
        }
    }

    fn link(id: u64, a: EdgeRef, b: EdgeRef, direction: Direction) -> Link {
        Link {
            id: LinkId(id),
            a,
            b,
            direction,
        }
    }

    /// The trigger's world, owned so `inputs()` can lend it.
    struct Env {
        layout: Layout,
        displays: DisplayMap,
        phase: ControlPhase,
        cursor_locked: bool,
        sharing_paused: bool,
        foreground: FakeForegroundState,
        no_input: BTreeSet<DeviceId>,
    }

    impl Env {
        /// `ME` has "main" (0,0)-(1920,1080) at 100 % and, to its left,
        /// "side" (-1920,-200)-(0,880). `PEER` has one 1280x720 monitor
        /// "p1". Both links run `Both`: main's right edge to p1's left
        /// (link 1), side's left edge to p1's right (link 2).
        fn new() -> Self {
            let mut displays = DisplayMap::new();
            displays.set(
                layout_device(ME),
                vec![
                    monitor("main", (0, 0, 1920, 1080), 100),
                    monitor("side", (-1920, -200, 0, 880), 100),
                ],
            );
            displays.set(
                layout_device(PEER),
                vec![monitor("p1", (0, 0, 1280, 720), 100)],
            );
            Self::with(
                displays,
                vec![
                    link(
                        1,
                        end(ME, "main", Side::Right),
                        end(PEER, "p1", Side::Left),
                        Direction::Both,
                    ),
                    link(
                        2,
                        end(ME, "side", Side::Left),
                        end(PEER, "p1", Side::Right),
                        Direction::Both,
                    ),
                ],
            )
        }

        fn with(displays: DisplayMap, links: Vec<Link>) -> Self {
            Self {
                layout: Layout {
                    revision: 1,
                    links,
                    positions: BTreeMap::new(),
                },
                displays,
                phase: ControlPhase::Local,
                cursor_locked: false,
                sharing_paused: false,
                foreground: FakeForegroundState::new(false),
                no_input: BTreeSet::new(),
            }
        }

        fn push(
            &self,
            trigger: &mut EdgeTrigger,
            pos: (i32, i32),
            delta: (i32, i32),
            now_ms: u64,
        ) -> Option<Crossing> {
            self.ask(pos, delta, |ctx, pos, delta| {
                trigger.on_move(ctx, pos, delta, now_ms)
            })
        }

        /// Runs `f` with this setup's inputs.
        fn ask<T>(
            &self,
            pos: (i32, i32),
            delta: (i32, i32),
            f: impl FnOnce(&EdgeInputs<'_>, PxPoint, PxVector) -> T,
        ) -> T {
            let cannot_enter = |peer: DeviceId| self.no_input.contains(&peer);
            let ctx = EdgeInputs {
                layout: &self.layout,
                displays: &self.displays,
                self_id: ME,
                phase: self.phase,
                cursor_locked: self.cursor_locked,
                sharing_paused: self.sharing_paused,
                foreground: Some(&self.foreground),
                cannot_enter: &cannot_enter,
            };
            let (dx, dy) = delta;
            f(&ctx, PxPoint { x: pos.0, y: pos.1 }, PxVector { dx, dy })
        }

        /// Whether a fresh trigger fires on this one push.
        fn fires(&self, pos: (i32, i32), delta: (i32, i32)) -> bool {
            self.push(&mut EdgeTrigger::new(), pos, delta, 0).is_some()
        }
    }

    fn remote(target: DeviceId) -> ControlPhase {
        ControlPhase::Remote {
            target,
            session: 1,
            pending: None,
            floor: crate::control::RemoteFloor::Active,
        }
    }

    /// The log's reason for each way a push at an edge fails to cross.
    #[test]
    fn held_cursors_name_their_reason() {
        let why = |env: &Env, trigger: &EdgeTrigger, pos, delta| {
            env.ask(pos, delta, |ctx, pos, delta| {
                trigger.why_held(ctx, pos, delta)
            })
        };
        let (edge, out) = ((1919, 540), (5, 0));
        let fresh = EdgeTrigger::new();

        let mut env = Env::new();
        assert!(why(&env, &fresh, (900, 0), (0, -5)).starts_with("no PC is linked"));
        assert!(why(&env, &fresh, (1919, 1), out).contains("corner"));
        env.no_input.insert(PEER);
        assert!(why(&env, &fresh, edge, out).contains("offline"));
        env = Env::new();
        env.foreground = FakeForegroundState::new(true);
        assert!(why(&env, &fresh, edge, out).contains("fullscreen"));
        env.sharing_paused = true;
        assert!(why(&env, &fresh, edge, out).contains("paused"));
        env.cursor_locked = true;
        assert!(why(&env, &fresh, edge, out).contains("locked"));

        let env = Env::new();
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        assert!(why(&env, &trigger, edge, out).contains("button"));
        trigger.on_button(MouseButton::Left, false);
        // It fired but the other PC refused: the cursor is still here.
        assert!(env.push(&mut trigger, edge, out, 0).is_some());
        assert_eq!(env.push(&mut trigger, edge, out, 9), None);
        assert!(why(&env, &trigger, edge, out).contains("tried here already"));
        // It got in after all, and was pushed right back home.
        let mut there = Env::new();
        there.phase = remote(PEER);
        assert!(there.push(&mut trigger, (0, 360), (-60, 0), 20).is_some());
        assert!(why(&env, &trigger, edge, out).contains("just arrived"));
    }

    #[test]
    fn unheld_crossing_fires_immediately() {
        let env = Env::new();
        let mut trigger = EdgeTrigger::new();
        // Arriving in the rightmost column is no push yet; sideways or
        // inward motion there never fires.
        assert_eq!(env.push(&mut trigger, (1919, 540), (0, 3), 0), None);
        assert_eq!(env.push(&mut trigger, (1919, 540), (-3, 0), 0), None);
        // The first outward pixel fires, landing mid-height on p1.
        let crossing = env.push(&mut trigger, (1919, 540), (1, 0), 10).unwrap();
        assert_eq!(crossing.to, layout_device(PEER));
        assert_eq!(crossing.link, LinkId(1));
        assert_eq!(crossing.entry, PxPoint { x: 2, y: 360 });
        // Pushing on does not fire again until the pointer backs off.
        assert_eq!(env.push(&mut trigger, (1919, 540), (5, 0), 20), None);
        assert_eq!(env.push(&mut trigger, (1919, 540), (0, 2), 30), None);
        assert_eq!(env.push(&mut trigger, (1915, 540), (-4, 0), 40), None);
        assert!(env.push(&mut trigger, (1919, 540), (4, 0), 50).is_some());

        // Mid-screen motion, or an edge with no link, never fires.
        assert!(!env.fires((960, 540), (50, 0)));
        assert!(!env.fires((960, 1079), (0, 50)));
        assert!(!env.fires((960, 0), (0, -50)));
    }

    /// Phase-0 lesson: the far column and row, negative coordinates and
    /// mixed scaling are where off-by-ones hide.
    #[test]
    fn far_edges_negative_coordinates_and_mixed_scaling() {
        let env = Env::new();
        // The last physical column and a reading just past the line.
        assert!(env.fires((1919, 300), (2, 0)));
        assert!(env.fires((1920, 300), (2, 0)));
        // A negative-coordinate monitor's left edge.
        let crossing = env.push(&mut EdgeTrigger::new(), (-1920, 340), (-3, 0), 0);
        assert_eq!(
            crossing.map(|c| (c.link, c.entry)),
            Some((LinkId(2), PxPoint { x: 1278, y: 360 }))
        );
        assert!(env.fires((-1919, -196), (-3, 0)));

        // The bottom row of a 4K monitor at 150 % next to a 100 % one:
        // geometry stays in physical pixels.
        let mut displays = DisplayMap::new();
        displays.set(
            layout_device(ME),
            vec![monitor("4k", (-3840, -2160, 0, 0), 150)],
        );
        displays.set(
            layout_device(PEER),
            vec![monitor("p1", (0, 0, 1280, 720), 100)],
        );
        let env = Env::with(
            displays,
            vec![link(
                1,
                end(ME, "4k", Side::Bottom),
                end(PEER, "p1", Side::Top),
                Direction::Both,
            )],
        );
        let crossing = env.push(&mut EdgeTrigger::new(), (-1920, -1), (0, 1), 0);
        assert_eq!(crossing.map(|c| c.entry), Some(PxPoint { x: 640, y: 2 }));
        assert!(env.fires((-3840 + 4, -1), (0, 1)));
        assert!(!env.fires((-3, -1), (0, 1)));
        assert!(!env.fires((-1920, -1), (1, 0)));
    }

    #[test]
    fn held_button_needs_48px_in_400ms() {
        let env = Env::new();
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        // 47 px of overshoot inside the window is not enough...
        for (i, dx) in [10, 10, 10, 10, 7].into_iter().enumerate() {
            let now = i as u64 * 50;
            assert_eq!(env.push(&mut trigger, (1919, 540), (dx, 0), now), None);
        }
        // ...the 48th pixel, still within 400 ms, fires.
        let crossing = env.push(&mut trigger, (1919, 540), (1, 0), 400);
        assert_eq!(crossing.map(|c| c.to), Some(layout_device(PEER)));

        // Releasing the button makes the next push fire at once.
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Right, true);
        assert_eq!(env.push(&mut trigger, (1919, 540), (40, 0), 0), None);
        trigger.on_button(MouseButton::Right, false);
        assert!(env.push(&mut trigger, (1919, 540), (1, 0), 10).is_some());

        // Backing off the edge throws the accumulated push away.
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        assert_eq!(env.push(&mut trigger, (1919, 540), (40, 0), 0), None);
        assert_eq!(env.push(&mut trigger, (1910, 540), (-9, 0), 10), None);
        assert_eq!(env.push(&mut trigger, (1919, 540), (40, 0), 20), None);
        assert!(env.push(&mut trigger, (1919, 540), (8, 0), 30).is_some());
    }

    #[test]
    fn held_push_too_slow_does_not_fire() {
        let env = Env::new();
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        // 10 px every 150 ms: 160 px in total, never 48 within 400 ms.
        for i in 0..16 {
            assert_eq!(
                env.push(&mut trigger, (1919, 540), (10, 0), i * 150),
                None,
                "step {i}"
            );
        }
        // 47 px, then the window lapses before the 48th.
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::X1, true);
        assert_eq!(env.push(&mut trigger, (1919, 540), (47, 0), 0), None);
        assert_eq!(env.push(&mut trigger, (1919, 540), (1, 0), 401), None);
    }

    #[test]
    fn corner_dead_zone_suppresses() {
        let env = Env::new();
        // main's right edge is 1080 rows: rows 0..4 and 1076..1080 are
        // dead, 4 and 1075 are the first live rows.
        for (y, fires) in [
            (0, false),
            (3, false),
            (4, true),
            (540, true),
            (1075, true),
            (1076, false),
            (1079, false),
        ] {
            assert_eq!(env.fires((1919, y), (5, 0)), fires, "y = {y}");
        }
        // side's left edge spans -200..880.
        for (y, fires) in [
            (-200, false),
            (-197, false),
            (-196, true),
            (875, true),
            (876, false),
        ] {
            assert_eq!(env.fires((-1920, y), (-5, 0)), fires, "y = {y}");
        }
        // A held push in the dead zone accumulates nothing.
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        assert_eq!(env.push(&mut trigger, (1919, 2), (60, 0), 0), None);
        assert_eq!(env.push(&mut trigger, (1919, 6), (10, 0), 10), None);
    }

    #[test]
    fn lock_toggle_and_paused_and_fullscreen_suppress() {
        let mut env = Env::new();
        assert!(env.fires((1919, 540), (5, 0)));

        env.cursor_locked = true;
        assert!(!env.fires((1919, 540), (5, 0)));
        env.cursor_locked = false;

        env.sharing_paused = true;
        assert!(!env.fires((1919, 540), (5, 0)));
        env.sharing_paused = false;

        env.foreground.set_exclusive(true);
        assert!(!env.fires((1919, 540), (5, 0)));
        // A pushed-against edge counts nothing while suppressed: the
        // held push starts from zero once fullscreen ends.
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        assert_eq!(env.push(&mut trigger, (1919, 540), (40, 0), 0), None);
        env.foreground.set_exclusive(false);
        assert_eq!(env.push(&mut trigger, (1919, 540), (40, 0), 10), None);
        assert!(env.push(&mut trigger, (1919, 540), (8, 0), 20).is_some());

        // While `Remote`, the local fullscreen app does not pin the
        // virtual cursor: the homeward crossing still fires. The lock
        // does pin it.
        env.foreground.set_exclusive(true);
        env.phase = remote(PEER);
        let home = env.push(&mut EdgeTrigger::new(), (0, 360), (-5, 0), 0);
        assert_eq!(
            home.map(|c| (c.to, c.entry)),
            Some((layout_device(ME), PxPoint { x: 1918, y: 540 }))
        );
        env.cursor_locked = true;
        assert!(!env.fires((0, 360), (-5, 0)));
    }

    /// One `Enter` outstanding at a time and none while controlled
    /// (§1.7): every other phase suppresses.
    #[test]
    fn just_crossed_edge_needs_travel_before_crossing_back() {
        let mut env = Env::new();
        let mut trigger = EdgeTrigger::new();
        // Into PEER over link 1: the cursor lands 2 px inside p1's left
        // edge.
        let into = env.push(&mut trigger, (1919, 540), (4, 0), 0).unwrap();
        assert_eq!(into.entry, PxPoint { x: 2, y: 360 });
        env.phase = remote(PEER);
        // A wobble back left at the landing does not go home.
        assert_eq!(env.push(&mut trigger, (0, 360), (-3, 0), 10), None);
        assert_eq!(env.push(&mut trigger, (1, 361), (-1, 1), 20), None);
        // Travelling REARM_PX inward re-opens it; pushing left then goes home.
        assert_eq!(env.push(&mut trigger, (22, 360), (21, 0), 30), None);
        let home = env.push(&mut trigger, (0, 360), (-4, 0), 40).unwrap();
        assert_eq!(home.to, layout_device(ME));
        // Home again: the same link back into PEER waits for travel too.
        env.phase = ControlPhase::Local;
        assert_eq!(env.push(&mut trigger, (1917, 540), (3, 0), 50), None);
        assert_eq!(env.push(&mut trigger, (1890, 540), (-27, 0), 60), None);
        assert!(env.push(&mut trigger, (1919, 540), (4, 0), 70).is_some());
        // Another link is never held back by an arrival.
        let mut trigger = EdgeTrigger::new();
        env.phase = ControlPhase::Local;
        env.push(&mut trigger, (1919, 540), (4, 0), 0).unwrap();
        env.phase = remote(PEER);
        assert!(env.push(&mut trigger, (1279, 360), (4, 0), 10).is_some());
    }

    /// A wobble must stay shut, but a deliberate return is a sustained
    /// outward push: `REARM_PUSH_PX` of net-outward delta re-arms the
    /// edge without the inward detour (alpha run: the return felt like
    /// a wall).
    #[test]
    fn a_sustained_push_rearms_the_arrival_edge() {
        let mut env = Env::new();
        let mut trigger = EdgeTrigger::new();
        env.push(&mut trigger, (1919, 540), (5, 0), 0).unwrap();
        env.phase = remote(PEER);
        // Below the accumulated threshold the edge stays shut.
        assert_eq!(env.push(&mut trigger, (0, 360), (-10, 0), 10), None);
        assert_eq!(env.push(&mut trigger, (0, 360), (-10, 0), 20), None);
        assert_eq!(env.push(&mut trigger, (0, 360), (-10, 0), 30), None);
        // The run crosses `REARM_PUSH_PX`: this crossing fires.
        let home = env.push(&mut trigger, (0, 360), (-15, 0), 40).unwrap();
        assert_eq!(home.to, layout_device(ME));
    }

    /// A held-button return re-arms by push but still drags the full
    /// `DRAG_PUSH_PX`: the seeded push's sum already counts the
    /// re-arming delta — counting it again would fire the drag early.
    #[test]
    fn a_held_return_push_drags_the_full_distance() {
        let mut env = Env::new();
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        // The arrival: a held push crossed out (48 px of 50 fired it).
        for i in 0..5 {
            env.push(&mut trigger, (1919, 540), (10, 0), i * 10);
        }
        env.phase = remote(PEER);
        // 40 px of sustained push re-arms the edge — but the seeded
        // push is NOT fired: 40 < 48. The re-arming delta must not be
        // counted a second time into the drag sum.
        assert_eq!(env.push(&mut trigger, (0, 360), (-10, 0), 60), None);
        assert_eq!(env.push(&mut trigger, (0, 360), (-10, 0), 70), None);
        assert_eq!(env.push(&mut trigger, (0, 360), (-10, 0), 80), None);
        assert_eq!(env.push(&mut trigger, (0, 360), (-10, 0), 90), None);
        // The drag continues: 8 px short, then the last pixel fires.
        assert_eq!(env.push(&mut trigger, (0, 360), (-7, 0), 100), None);
        let home = env.push(&mut trigger, (0, 360), (-1, 0), 110).unwrap();
        assert_eq!(home.to, layout_device(ME));
    }

    /// Wobble deltas alternate sign and cancel — they never reach the
    /// sustained-push threshold, so the wobble guard still holds.
    #[test]
    fn wobble_does_not_rearm_by_push() {
        let mut env = Env::new();
        let mut trigger = EdgeTrigger::new();
        env.push(&mut trigger, (1919, 540), (5, 0), 0).unwrap();
        env.phase = remote(PEER);
        // ±few px jitter — net outward stays pinned at zero.
        for i in 1..40 {
            let d = if i % 2 == 0 { -3 } else { 4 };
            assert_eq!(env.push(&mut trigger, (0, 360), (d, 0), i * 10), None);
        }
    }

    #[test]
    fn busy_phases_suppress() {
        let mut env = Env::new();
        let pending = PendingEnter {
            target: THIRD,
            session: 2,
            entry: PxPoint::default(),
            deadline_ms: 2_000,
        };
        for phase in [
            ControlPhase::Entering {
                target: PEER,
                session: 1,
                entry: PxPoint::default(),
                deadline_ms: 2_000,
            },
            ControlPhase::Remote {
                target: PEER,
                session: 1,
                pending: Some(pending),
                floor: crate::control::RemoteFloor::Active,
            },
        ] {
            env.phase = phase;
            assert!(!env.fires((1919, 540), (5, 0)), "{phase:?}");
            assert!(!env.fires((0, 360), (-5, 0)), "{phase:?}");
        }
        // `Remote` pushes against the target's edges, not this device's.
        env.phase = remote(PEER);
        assert!(!env.fires((1919, 540), (5, 0)));
        assert!(env.fires((1279, 360), (5, 0)));
    }

    #[test]
    fn non_input_peer_never_fires() {
        let mut env = Env::new();
        env.no_input.insert(PEER);
        assert!(!env.fires((1919, 540), (5, 0)));
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        for i in 0..10 {
            assert_eq!(env.push(&mut trigger, (1919, 540), (20, 0), i), None);
        }
        // This device is always a valid destination: the homeward
        // crossing never consults the peer table.
        env.no_input.insert(ME);
        env.phase = remote(PEER);
        assert!(env.fires((0, 360), (-5, 0)));
    }

    #[test]
    fn one_way_link_wrong_direction_never_fires() {
        let mut env = Env::new();
        // Link 1 now runs PEER → ME only.
        env.layout.links[0] = link(
            1,
            end(PEER, "p1", Side::Left),
            end(ME, "main", Side::Right),
            Direction::AToB,
        );
        assert!(!env.fires((1919, 540), (5, 0)));
        let mut trigger = EdgeTrigger::new();
        trigger.on_button(MouseButton::Left, true);
        for i in 0..10 {
            assert_eq!(env.push(&mut trigger, (1919, 540), (20, 0), i), None);
        }
        // The allowed direction: from PEER's left edge home to ME.
        env.phase = remote(PEER);
        assert!(env.fires((0, 360), (-5, 0)));

        // ME → PEER only: the same edge fires outbound but never home.
        env.layout.links[0] = link(
            1,
            end(ME, "main", Side::Right),
            end(PEER, "p1", Side::Left),
            Direction::AToB,
        );
        assert!(!env.fires((0, 360), (-5, 0)));
        env.phase = ControlPhase::Local;
        assert!(env.fires((1919, 540), (5, 0)));
    }

    #[test]
    fn reset_rearms_a_fired_edge() {
        let env = Env::new();
        let mut trigger = EdgeTrigger::new();
        assert!(env.push(&mut trigger, (1919, 540), (5, 0), 0).is_some());
        assert_eq!(env.push(&mut trigger, (1919, 540), (5, 0), 10), None);
        trigger.reset();
        assert!(env.push(&mut trigger, (1919, 540), (5, 0), 20).is_some());
    }
}
