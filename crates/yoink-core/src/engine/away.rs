//! Windows of this PC that leave its screen while another one shows them
//! (phase 7).
//!
//! Which ones do follows from the list of shown windows alone, whenever that has
//! changed. So a window comes back whatever has ended it. All that is kept here
//! besides is how it is to come back, where that is known.

use std::collections::HashMap;

use tokio::sync::mpsc;
use yoink_layout::Side;
use yoink_platform::{AwayEvent, Return, Used, WindowId};
use yoink_proto::DeviceId;

use super::Engine;
use super::net::NetEvent;
use super::windows::WindowsEvent;
use crate::control::HANDOFF_IDLE_MS;
use crate::layout_wire::proto_device;

/// The windows of this PC that are not on its screen.
#[derive(Default)]
pub(super) struct Absences {
    /// Which, on which PC, and whether that can be reached.
    gone: Vec<(WindowId, DeviceId, bool)>,
    /// How those come back that are about to.
    returns: HashMap<WindowId, Return>,
}

impl Engine {
    /// If this window comes back now, then like this. Otherwise it stays behind
    /// the one that is in use.
    pub(super) fn returns_as(&mut self, window: WindowId, how: Return) {
        self.absences.returns.insert(window, how);
    }

    /// The list of shown windows has changed: some leave, and others come back.
    pub(super) fn follow_absences(&mut self) {
        let mut returns = std::mem::take(&mut self.absences.returns);
        let there = if self.settings.windows_leave {
            self.windows_there()
        } else {
            Vec::new()
        };
        // One may also go from there to a third PC.
        let gone = &self.absences.gone;
        let known = |id, peer| gone.iter().any(|gone| (gone.0, gone.1) == (id, peer));
        let new = there.iter().filter(|(id, peer, _)| !known(*id, *peer));
        let new: Vec<(WindowId, String, Side)> = new
            .map(|(id, peer, _)| {
                let name = self.member_name(*peer).unwrap_or_default();
                (*id, name, self.side_of(*peer))
            })
            .collect();
        let Some(away) = self.input.as_mut().and_then(|input| input.away.as_mut()) else {
            return;
        };
        for (id, ..) in &self.absences.gone {
            if !there.iter().any(|(shown, ..)| shown == id) {
                away.come_back(*id, returns.remove(id).unwrap_or(Return::Behind));
            }
        }
        for (id, name, side) in &new {
            away.leave(*id, name, *side);
        }
        for (id, _, reachable) in &there {
            let before = self.absences.gone.iter().find(|(gone, ..)| gone == id);
            // A new one counts as reachable.
            if before.is_none_or(|(.., before)| *before) != *reachable {
                away.set_reachable(*id, *reachable);
            }
        }
        self.absences.gone = there;
    }

    /// Whether it is not on the screen of this PC.
    pub(super) fn is_away(&self, window: WindowId) -> bool {
        self.absences.gone.iter().any(|(gone, ..)| *gone == window)
    }

    /// The keyboard and the mouse get to a window that is away as far as whoever uses
    /// it there needs them.
    pub(super) fn set_used_there(&mut self, window: WindowId, how: Used) {
        let gone = self.is_away(window);
        let away = self.input.as_mut().and_then(|input| input.away.as_mut());
        if let Some(away) = away.filter(|_| gone) {
            away.set_used(window, how);
        }
    }

    /// Something happens here with a window that is away.
    pub(super) fn on_away(&mut self, event: AwayEvent) {
        let somebody = self.is_somebody_here();
        if matches!(event, AwayEvent::Wanted(_) | AwayEvent::InFront(_)) {
            tracing::info!(?event, somebody, "a window that is away is wanted here");
        }
        match event {
            AwayEvent::Wanted(window) => self.take_back(window),
            AwayEvent::InFront(window) if somebody => self.take_back(window),
            // Its program did that by itself. Nobody can see what he types there.
            AwayEvent::InFront(window) => self.set_used_there(window, Used::No),
            AwayEvent::Left(window) => self.on_window_left(window),
            AwayEvent::InHand(window) => self.on_home_in_hand(window),
            AwayEvent::Moved(window) => self.moved_by_its_bar(window),
        }
    }

    /// The user goes on with it here, wherever it was shown.
    fn take_back(&mut self, window: WindowId) {
        self.returns_as(window, Return::InFront);
        for number in self.numbers_of(window) {
            self.end_window(number);
        }
    }

    /// Whether somebody has used the mouse or the keyboard here just now: this
    /// PC's own user, or a visitor.
    fn is_somebody_here(&self) -> bool {
        let now = self.clock.now_ms();
        let visit = self.control.as_ref().and_then(|c| c.last_visit_ms());
        self.hands.own_until_ms > now
            || visit.is_some_and(|at| now.saturating_sub(at) < HANDOFF_IDLE_MS)
    }

    /// Where the screen of `peer` lies, seen from this one.
    fn side_of(&self, peer: DeviceId) -> Side {
        let own = self.identity.as_ref().map(|identity| identity.device_id());
        let mut links = self.layout.layout().links.iter();
        let side = links.find_map(|link| {
            let [a, b] = [&link.a, &link.b].map(|end| proto_device(end.device));
            match () {
                () if Some(a) == own && b == peer => Some(link.a.side),
                () if Some(b) == own && a == peer => Some(link.b.side),
                () => None,
            }
        });
        side.unwrap_or(Side::Right)
    }
}

/// Reports what happens with the windows that are away.
pub(super) async fn forward_away(
    events: async_channel::Receiver<AwayEvent>,
    net: mpsc::Sender<NetEvent>,
) {
    while let Ok(event) = events.recv().await {
        let event = Box::new(WindowsEvent::Away(event));
        // An engine that has stopped does not need it.
        let _ = net.send(NetEvent::Windows(event)).await;
    }
}
