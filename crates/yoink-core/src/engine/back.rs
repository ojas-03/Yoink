//! Back in the room by itself (ADR 0025): after each start, and when the room was lost
//! without anybody having left it.

use yoink_proto::RoomId;

use super::Engine;
use crate::contract::{Notice, RoomState};
use crate::persistence::SavedRoom;

/// How often it is tried.
const TRY_EVERY_MS: u64 = 15_000;

/// The room this PC belongs into: the one it is in, or the one it looks for.
#[derive(Default)]
pub(super) struct Back {
    to: Option<RoomId>,
    /// When it is tried again.
    next_ms: u64,
    /// The others were asked whether one of them has it.
    asked: bool,
    /// It is seen on the network.
    seen: bool,
}

impl Engine {
    /// Once, at the beginning: into the last room, unless somebody has left it.
    pub(super) fn begin_to_go_back(&mut self) {
        let last = self.view.saved_rooms.first();
        let last = last.filter(|room| room.auto_rejoin);
        self.back.to = last.map(|room| room.room_id);
        self.go_back();
    }

    /// The room it looks for, if it is in none.
    pub(super) fn looking_for(&self) -> Option<&SavedRoom> {
        let is_in_none = self.room_state() == RoomState::Idle || self.quiet_join_active();
        self.back.to.filter(|_| is_in_none).and_then(|room| {
            let mut all = self.view.saved_rooms.iter();
            all.find(|saved| saved.room_id == room && saved.auto_rejoin)
        })
    }

    /// It is in this room now, and comes back to it.
    pub(super) fn belongs_into(&mut self, room: RoomId) {
        self.back = Back {
            to: Some(room),
            ..Back::default()
        };
        self.withdraw(|notice| *notice == Notice::DisconnectedTimeout);
    }

    /// The next step on the way back, every second.
    pub(super) fn go_back(&mut self) {
        let is_busy = self.room_state() != RoomState::Idle || self.pending_pairing.is_some();
        if is_busy || self.endpoint.is_none() {
            return;
        }
        let Some(room) = self.looking_for().cloned() else {
            return;
        };
        let now = self.clock.now_ms();
        let nobody_has_it = std::mem::take(&mut self.back.asked);
        if !(nobody_has_it && room.made_here) {
            if now < self.back.next_ms {
                return;
            }
            self.back.next_ms = now.saturating_add(TRY_EVERY_MS);
            self.begin_saved_join(room.clone(), true);
            // Somebody may have another address than last time.
            self.refresh_discovered();
            if self.room_state() != RoomState::Idle {
                self.back.asked = true;
                return;
            }
        }
        // There was nobody to ask, or nobody has it.
        if room.made_here {
            self.host_room(|machine, port| Ok(machine.reopen_room(&room, port)));
        }
    }

    /// The user does something else.
    pub(super) fn stop_going_back(&mut self) {
        self.back = Back::default();
        self.dirty = true;
    }

    /// From now on it does not go back into that room by itself.
    pub(super) fn stay_away(&mut self, room: RoomId) {
        if self.back.to == Some(room) {
            self.stop_going_back();
        }
        let mut all = self.view.saved_rooms.iter_mut();
        if let Some(saved) = all.find(|saved| saved.room_id == room && saved.auto_rejoin) {
            saved.auto_rejoin = false;
            self.store_saved_rooms();
        }
    }

    /// The rooms on the network have changed. Whoever sees his own one need not wait.
    pub(super) fn look_for_room_among(&mut self, there: impl IntoIterator<Item = RoomId>) {
        let seen = there.into_iter().any(|room| Some(room) == self.back.to);
        if seen && !self.back.seen {
            self.back.next_ms = 0;
        }
        self.back.seen = seen;
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl Engine {
    /// See `Command::SimulateAdvert`.
    pub(super) fn simulate_advert(&mut self, room: &yoink_net::discovery::AdvertisedRoom) {
        let (props, here) = (
            room.txt_properties(),
            [std::net::Ipv4Addr::LOCALHOST.into()],
        );
        super::lock(&self.discovery).upsert_raw_txt("simulated", &props, &here, room.port);
        self.refresh_discovered();
    }
}
