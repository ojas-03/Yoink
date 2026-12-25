//! What keeps a cursor on a PC. The user is told where there is
//! something to change; the log always says why, so that one log settles
//! a "my cursor cannot leave" report.

use std::collections::BTreeSet;
use std::fmt::Write;

use yoink_layout::crossing::{obstructed_links, pressed_edge};
use yoink_layout::{LinkId, PxPoint, PxVector, Side, Span};

use super::Engine;
use crate::contract::Notice;
use crate::control::ControlPhase;
use crate::edge::{EdgeInputs, EdgeTrigger};
use crate::layout_wire::{layout_device, proto_device};

/// How long a cursor is pushed against an edge before it counts as held.
const HELD_MS: u64 = 600;
/// A pause this long ends the push.
const PAUSE_MS: u64 = 300;
/// Held cursors are logged at most this often.
const LOG_EVERY_MS: u64 = 15_000;

/// Cursor moves without any raw movement until it counts as missing.
const MOVES_WITHOUT_RAW: u32 = 500;

/// What was already said about edges.
pub(super) struct EdgeWatch {
    /// The push going on: when it began and when it last moved.
    push: Option<(u64, u64)>,
    /// When a held cursor was last logged.
    logged_ms: Option<u64>,
    /// This PC's obstructed links the user has been told about.
    obstructed: BTreeSet<(LinkId, Side)>,
    /// The screens as last logged.
    screens: String,
    /// Cursor moves seen while no raw movement had come; `None` once it
    /// has.
    moves: Option<u32>,
}

impl Default for EdgeWatch {
    fn default() -> Self {
        Self {
            push: None,
            logged_ms: None,
            obstructed: BTreeSet::new(),
            screens: String::new(),
            moves: Some(0),
        }
    }
}

impl EdgeWatch {
    /// The cursor or the pointer (`raw`) moved. Crossing takes raw
    /// movement: only that goes on once the cursor stands at an edge. A
    /// pointer that sends none (some tablets and virtual machines) can
    /// never get out, and [`Self::held`] would never hear of it.
    pub(super) fn moved(&mut self, raw: bool) {
        self.moves = self
            .moves
            .filter(|_| !raw)
            .map(|moves| moves.saturating_add(1));
        if self.moves == Some(MOVES_WITHOUT_RAW) {
            tracing::warn!("this PC's pointer reports no raw movement; its cursor cannot cross");
        }
    }

    /// A raw delta did not cross. Once the cursor has been pressed
    /// against the outside of its PC for [`HELD_MS`], the log gets the
    /// reason. Cheap: this runs on every pointer move.
    pub(super) fn held(
        &mut self,
        trigger: &EdgeTrigger,
        ctx: &EdgeInputs<'_>,
        pos: PxPoint,
        delta: PxVector,
        now: u64,
    ) {
        let device = match ctx.phase {
            ControlPhase::Remote { target, .. } => target,
            _ => ctx.self_id,
        };
        let monitors = ctx.displays.get(&layout_device(device));
        let Some(side) = monitors.and_then(|m| pressed_edge(m, pos, delta)) else {
            self.push = None;
            return;
        };
        let since = match self.push {
            Some((since, last)) if now.saturating_sub(last) <= PAUSE_MS => since,
            _ => now,
        };
        self.push = Some((since, now));
        let recently = |at: u64| now.saturating_sub(at) < LOG_EVERY_MS;
        if now.saturating_sub(since) < HELD_MS || self.logged_ms.is_some_and(recently) {
            return;
        }
        self.logged_ms = Some(now);
        let reason = trigger.why_held(ctx, pos, delta);
        tracing::info!(on = %device.short_hex(), ?side, x = pos.x, y = pos.y, reason, "cursor held at the screen edge");
    }
}

impl Engine {
    /// The layout or a PC's monitors changed: logs them, and tells the
    /// user once when another monitor of this PC now stands between it
    /// and a linked PC. The cursor then moves onto that monitor and gets
    /// stuck at its far side (alpha build 21: "the host can't leave").
    pub(super) fn screens_changed(&mut self) {
        let screens = self.describe_screens();
        if screens != self.edge_watch.screens {
            tracing::info!(%screens, "screen layout");
            self.edge_watch.screens = screens;
        }
        let Some(me) = self.identity.as_ref().map(|i| i.device_id()) else {
            return;
        };
        let (layout, displays) = (self.layout.layout(), self.layout.displays());
        let obstructed = obstructed_links(layout, displays, &layout_device(me));
        let told = std::mem::replace(
            &mut self.edge_watch.obstructed,
            obstructed
                .iter()
                .map(|(link, side, _)| (*link, *side))
                .collect(),
        );
        for (link, side, to) in obstructed {
            let peer = proto_device(to);
            if !told.contains(&(link, side))
                && let Some(peer_name) = self.member_name(peer)
            {
                self.raise(Notice::EdgeObstructed { peer_name, side });
            }
        }
    }

    /// Every PC's monitors (size and position, the main one starred) and
    /// the links between their edges, for the log.
    fn describe_screens(&self) -> String {
        let (layout, displays) = (self.layout.layout(), self.layout.displays());
        let mut out = String::new();
        for (device, monitors) in displays.iter() {
            let _ = write!(out, "{}[", proto_device(*device).short_hex());
            for (i, m) in monitors.iter().enumerate() {
                let (gap, main) = (
                    if i > 0 { " " } else { "" },
                    if m.primary { "*" } else { "" },
                );
                let (w, h) = (m.rect.width(), m.rect.height());
                let _ = write!(
                    out,
                    "{gap}#{}{main} {w}x{h}@{},{}",
                    i + 1,
                    m.rect.left,
                    m.rect.top
                );
            }
            out.push_str("] ");
        }
        for link in &layout.links {
            for (joint, end) in [("| ", &link.a), ("= ", &link.b)] {
                let monitors = displays.get(&end.device).unwrap_or_default();
                let number = monitors.iter().position(|m| m.id == end.monitor);
                let number = number.map_or_else(|| "?".to_owned(), |i| (i + 1).to_string());
                let device = proto_device(end.device).short_hex();
                let _ = write!(out, "{joint}{device}#{number} {:?} ", end.side);
                if end.span != Span::FULL {
                    let _ = write!(out, "({}-{}) ", end.span.start, end.span.end);
                }
            }
        }
        out.trim_end().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use yoink_layout::{DisplayMap, Layout, Monitor, MonitorId, PxRect};
    use yoink_proto::DeviceId;

    use super::*;

    /// A held cursor is logged after a moment, not again for a while, and
    /// never for a push that only just began or that leads to another
    /// monitor of the same PC.
    #[test]
    fn held_cursors_are_logged_once_in_a_while() {
        let me = DeviceId([1; 32]);
        let monitor = |name: &str, left: i32| Monitor {
            id: MonitorId(name.to_owned()),
            rect: PxRect {
                left,
                top: 0,
                right: left + 1000,
                bottom: 800,
            },
            scale_percent: 100,
            primary: left == 0,
        };
        let mut displays = DisplayMap::new();
        displays.set(layout_device(me), vec![monitor("a", 0), monitor("b", 1000)]);
        let layout = Layout::default();
        let ctx = EdgeInputs {
            layout: &layout,
            displays: &displays,
            self_id: me,
            phase: ControlPhase::Local,
            cursor_locked: false,
            sharing_paused: false,
            foreground: None,
            cannot_enter: &|_| false,
        };
        let trigger = EdgeTrigger::new();
        let mut watch = EdgeWatch::default();
        let mut push = |from: u64, to: u64, x: i32| {
            for now in (from..=to).step_by(8) {
                let (pos, delta) = (PxPoint { x, y: 400 }, PxVector { dx: 3, dy: 0 });
                watch.held(&trigger, &ctx, pos, delta, now);
            }
            watch.logged_ms
        };
        assert_eq!(push(0, 5_000, 999), None, "the other monitor is there");
        assert_eq!(push(10_000, 10_500, 1999), None, "too short");
        assert_eq!(push(11_000, 11_500, 1999), None, "a new push");
        let logged = push(11_508, 14_000, 1999);
        assert!(logged.is_some_and(|at| (11_600..11_620).contains(&at)));
        assert_eq!(push(14_008, 26_000, 1999), logged);
        assert!(push(26_008, 27_000, 1999) > logged);
    }

    /// Missing raw movement is only counted until the first arrives.
    #[test]
    fn raw_movement_settles_the_question() {
        let mut watch = EdgeWatch::default();
        for _ in 0..700 {
            watch.moved(false);
        }
        assert_eq!(watch.moves, Some(700));
        watch.moved(true);
        watch.moved(false);
        assert_eq!(watch.moves, None);
    }
}
