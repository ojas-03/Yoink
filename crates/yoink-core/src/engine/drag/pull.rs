//! Windows that the mouse pulls from PC to PC (phase-7 plan T4).
//!
//! It goes as with files: with a button held, the cursor crosses only if
//! something comes along, and that goes with it until the button is released. A
//! window leaves the screen of its own PC before that, so nobody sees it jump
//! back to where it was. Where it arrives, Yoink presses the button on its bar,
//! and from then on Windows itself moves it.

use std::time::Duration;

use yoink_layout::PxPoint;
use yoink_layout::crossing::Crossing;
use yoink_platform::{AwayEvent, InHand, InputEvent, MouseButton, Return, ShownId, WindowId};
use yoink_proto::{BUTTON_LEFT, Capabilities, Carried, DeviceId, InputMessage};

use super::super::Engine;
use super::super::net::NetEvent;
use super::super::windows::WindowsEvent;
use super::{CLOSE_MS, Place, Taker};
use crate::contract::WindowTrouble;
use crate::control::ControlPhase;
use crate::layout_wire::proto_device;

/// How long it takes at most until a window is in the hand.
const WAIT_MS: u64 = 5_000;
/// How long the cursor may take to be on the bar of a window that follows it, and how
/// often that is looked at.
const PRESS_MS: u64 = 1_000;
const PRESS_AGAIN: Duration = Duration::from_millis(3);

/// A window that our own cursor pulls along.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pulled {
    /// One of this PC, wherever it is shown, and how large it was in the hand here:
    /// one that has filled the screen is larger again by now.
    Mine(WindowId, (u32, u32)),
    /// One of another PC, on its way to be shown here or back.
    Theirs(Picture),
}

/// A window of another PC that is or will be shown here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Picture {
    from: DeviceId,
    /// Its name between that PC and the one that shows it.
    id: u64,
    size: (u32, u32),
    /// The PC that shows it from now on, if it was handed on by the one that did. The
    /// cursor may still be on its way there.
    to: Option<DeviceId>,
}

impl Picture {
    /// What is said of one that a third PC shows from now on.
    fn as_handed(self, grip: u16) -> Carried {
        let (width, height) = wire_size(self.size);
        Carried::Handed {
            owner: self.from,
            id: self.id,
            width,
            height,
            grip,
        }
    }
}

fn wire_size((width, height): (u32, u32)) -> (u16, u16) {
    let pixels = |side: u32| side.clamp(1, u16::MAX.into()) as u16;
    (pixels(width), pixels(height))
}

struct Load {
    what: Pulled,
    grip: u16,
    place: Place,
    /// It was let go of on the way. It lies where the cursor arrives.
    thrown: bool,
}

/// A window of this PC that is about to leave it.
struct Leaving {
    window: WindowId,
    size: (u32, u32),
    grip: u16,
    /// For whose cursor it goes, and where to.
    taker: Taker,
    to: DeviceId,
    thrown: bool,
}

/// A window in somebody's hand on this PC, or about to be.
struct Hand {
    /// Whose: a visitor's, or with `None` our own user's.
    person: Option<DeviceId>,
    what: Pulled,
    grip: u16,
    /// It follows the cursor.
    follows: bool,
    /// Since when Yoink holds the button down on it, engine clock, ms.
    begun: Option<u64>,
    /// Where it was let go of before that.
    released: Option<PxPoint>,
    /// It is not waited for any longer than until then.
    until: u64,
}

/// The windows that are being pulled.
#[derive(Default)]
pub(super) struct PullShare {
    load: Option<Load>,
    /// One of this PC that is not out of sight yet.
    leaving: Option<Leaving>,
    hand: Option<Hand>,
    /// The one that is moved here may not go. That is said once for each press.
    refused: bool,
}

/// Out: a window that is moved here with the button held.
impl Engine {
    pub(in super::super) fn can_pull(&self, peer: DeviceId) -> bool {
        let session = self.sessions.get(&peer);
        session.is_some_and(|s| s.capabilities.contains(Capabilities::PULL))
    }

    /// Our cursor pulls a window along: it may cross anywhere.
    pub(super) fn pulls(&self) -> bool {
        self.drag.pull.load.is_some()
    }

    /// Our cursor is about to cross here, and no files are dragged with it. If a
    /// window comes along: whether the cursor may cross at once. Otherwise it does
    /// so in a moment.
    pub(super) fn pulls_out(&mut self, crossing: &Crossing, until: u64) -> Option<bool> {
        if !self.takes_window(proto_device(crossing.to), Taker::Own) {
            return None;
        }
        let waits = self.drag.pull.leaving.is_some();
        self.drag.leaving = waits.then_some((*crossing, until));
        Some(!waits)
    }

    /// The window that is moved here goes along with the cursor of `taker` to `to`,
    /// if there is one and it may.
    pub(super) fn takes_window(&mut self, to: DeviceId, taker: Taker) -> bool {
        let stage = self.input.as_ref().and_then(|input| input.stage.as_ref());
        if let Some(InHand { window, grip }) = stage.and_then(|stage| stage.moved()) {
            return self.goes_home(window, grip, to, taker)
                || self.goes_on(window, grip, to, taker);
        }
        let moved = self.catalog().and_then(|windows| windows.moved());
        let Some(InHand { window, grip }) = moved.filter(|_| !self.drag.pull.refused) else {
            return false;
        };
        // Two members of a room need not be connected yet.
        let goes = if self.can_pull(to) || !self.sessions.contains_key(&to) {
            self.start_showing(window, to, true)
        } else {
            Err(WindowTrouble::OldVersion)
        };
        if let Err(why) = goes {
            self.drag.pull.refused = true;
            self.raise_trouble(to, why);
            return false;
        }
        tracing::info!(peer = %to.short_hex(), ?taker, "a window is pulled over the edge");
        let size = self.size_of(window);
        self.drag.pull.leaving = Some(Leaving {
            window,
            size,
            grip,
            taker,
            to,
            thrown: false,
        });
        self.publish_windows();
        if !self.is_away(window) {
            // It stays in sight, so there is nothing to wait for.
            let left = WindowsEvent::Away(AwayEvent::Left(window));
            let _ = self.net_tx.try_send(NetEvent::Windows(Box::new(left)));
        }
        true
    }

    /// The window that shows one of `to` here is pulled there. Or it is taken along by the
    /// user of its own PC, wherever he goes: there it is known what to do with it.
    fn goes_home(&mut self, shown: ShownId, grip: u16, to: DeviceId, taker: Taker) -> bool {
        let his = |from| from == to || matches!(taker, Taker::Visitor(peer, _) if peer == from);
        let Some((from, id)) = self.shown_from(shown).filter(|(from, _)| his(*from)) else {
            return false;
        };
        if !self.can_pull(from) {
            return false;
        }
        tracing::info!(peer = %from.short_hex(), ?taker, "a window is pulled home");
        if let Some(window) = self.shown_here(from, id) {
            window.leave_hand();
        }
        self.release_here(taker);
        match taker {
            Taker::Own => {
                let (size, to) = ((0, 0), None);
                self.drag.pull.load = Some(Load {
                    what: Pulled::Theirs(Picture { from, id, size, to }),
                    grip,
                    place: Place::Nowhere,
                    thrown: false,
                });
            }
            Taker::Visitor(peer, session) => {
                let what = Carried::Home { id, grip };
                self.send_input(peer, InputMessage::Carry { session, what }, true);
            }
            // Windows only go with a cursor over an edge.
            Taker::Within(..) | Taker::Window { .. } => {}
        }
        true
    }

    /// The window that shows one of a third PC here is pulled on to `to`. From now on
    /// that PC shows it there, and this one has no part in it any more.
    fn goes_on(&mut self, shown: ShownId, grip: u16, to: DeviceId, taker: Taker) -> bool {
        let ShownId(number) = shown;
        let Some((from, old)) = self.shown_from(shown) else {
            return false;
        };
        let Some(window) = self.shown_here(from, old).filter(|_| self.can_pull(from)) else {
            return false;
        };
        tracing::info!(peer = %to.short_hex(), ?taker, "a window of a third PC is pulled on");
        let (id, size) = (rand::random(), window.size().unwrap_or((1, 1)));
        window.leave_hand();
        self.release_here(taker);
        self.hand_on(number, to, id);
        let to = Some(to);
        let picture = Picture { from, id, size, to };
        match taker {
            Taker::Own => {
                self.drag.pull.load = Some(Load {
                    what: Pulled::Theirs(picture),
                    grip,
                    place: Place::Nowhere,
                    thrown: false,
                });
            }
            Taker::Visitor(peer, session) => {
                let what = picture.as_handed(grip);
                self.send_input(peer, InputMessage::Carry { session, what }, true);
            }
            Taker::Within(..) | Taker::Window { .. } => {}
        }
        true
    }

    /// A window of this PC is out of sight now, or stays in sight: the cursor that
    /// pulls it need not wait any longer.
    pub(in super::super) fn on_window_left(&mut self, window: WindowId) {
        let is_it = |leaving: &mut Leaving| leaving.window == window;
        let Some(leaving) = self.drag.pull.leaving.take_if(is_it) else {
            return;
        };
        let (grip, taker) = (leaving.grip, leaving.taker);
        let what = match taker {
            Taker::Visitor(peer, _) => {
                self.as_carried((window, leaving.size), leaving.to, grip, leaving.to != peer)
            }
            _ => None,
        };
        if let Some(windows) = self.catalog() {
            windows.stop_moving();
        }
        self.release_here(taker);
        match taker {
            Taker::Own => {
                self.drag.pull.load = Some(Load {
                    what: Pulled::Mine(window, leaving.size),
                    grip,
                    place: Place::Nowhere,
                    thrown: leaving.thrown,
                });
                self.leave_now();
                self.drag_tick();
            }
            Taker::Visitor(peer, session) => {
                let what = what.unwrap_or(Carried::Nothing);
                self.send_input(peer, InputMessage::Carry { session, what }, true);
            }
            Taker::Within(..) | Taker::Window { .. } => {}
        }
    }

    /// What is said of a window of this PC that `peer` is to show, to that PC or to a
    /// `third` one whose cursor takes it there.
    fn as_carried(
        &self,
        (window, size): (WindowId, (u32, u32)),
        peer: DeviceId,
        grip: u16,
        third: bool,
    ) -> Option<Carried> {
        let id = self.name_there(window, peer)?;
        if third {
            let from = self.identity.as_ref()?.device_id();
            let to = Some(peer);
            return Some(Picture { from, id, size, to }.as_handed(grip));
        }
        let (width, height) = wire_size(size);
        Some(Carried::Window {
            id,
            width,
            height,
            grip,
        })
    }

    /// How large a window of this PC is.
    fn size_of(&self, window: WindowId) -> (u32, u32) {
        let frame = self.catalog().and_then(|windows| windows.frame(window));
        let side = |side: i32| side.max(1) as u32;
        frame.map_or((1, 1), |frame| (side(frame.width), side(frame.height)))
    }

    /// It was let go of before it went anywhere, so it stays.
    fn stays_home(&mut self, window: WindowId) {
        self.returns_as(window, Return::InFront);
        for number in self.numbers_of(window) {
            self.end_window(number);
        }
        self.publish_windows();
    }
}

/// Along: what our own cursor pulls, from PC to PC.
impl Engine {
    /// The PC that our cursor leaves has let go of a window for it.
    pub(super) fn on_window_taken(&mut self, peer: DeviceId, what: Carried) {
        let held = self
            .drag
            .pressed
            .iter()
            .any(|(b, _)| *b == MouseButton::Left);
        let place = Place::Nowhere;
        match self.pulled(peer, what) {
            Some((Pulled::Mine(window, _), _)) if !held => self.stays_home(window),
            Some((what, grip)) => {
                let thrown = !held;
                self.drag.pull.load = Some(Load {
                    what,
                    grip,
                    place,
                    thrown,
                });
            }
            None => {}
        }
    }

    /// The window that `peer` means.
    fn pulled(&self, peer: DeviceId, what: Carried) -> Option<(Pulled, u16)> {
        match what {
            Carried::Window {
                id,
                width,
                height,
                grip,
            } => {
                let size = (width.into(), height.into());
                let (from, to) = (peer, None);
                Some((Pulled::Theirs(Picture { from, id, size, to }), grip))
            }
            Carried::Handed {
                owner,
                id,
                width,
                height,
                grip,
            } => {
                let size = (width.into(), height.into());
                // It goes to where the cursor does.
                let leaving = self.drag.leaving.as_ref();
                let to = leaving.map(|(crossing, _)| proto_device(crossing.to));
                let (from, to) = (owner, to.or_else(|| self.pointer_on()));
                Some((Pulled::Theirs(Picture { from, id, size, to }), grip))
            }
            Carried::Home { id, grip } => {
                let window = self.ours_there(peer, id)?;
                Some((Pulled::Mine(window, self.size_of(window)), grip))
            }
            _ => None,
        }
    }

    /// What our cursor pulls goes to where the cursor is now.
    pub(super) fn pull_over(&mut self) {
        let place = match self.control_phase() {
            ControlPhase::Entering { .. } => return,
            ControlPhase::Remote {
                target, session, ..
            } => Place::There(target, session),
            ControlPhase::Local => Place::Here,
        };
        let load = self.drag.pull.load.as_mut().filter(|l| l.place != place);
        let Some(Load {
            what, grip, thrown, ..
        }) = load
        else {
            return;
        };
        let (what, grip, thrown) = (*what, *grip, *thrown);
        let to = match what {
            Pulled::Theirs(picture) => picture.to,
            Pulled::Mine(..) => None,
        };
        if let (Some(to), Place::There(on, _)) = (to, place)
            && to != on
        {
            // Not there yet.
            return;
        }
        // Once it is in the hand, it is a window that is moved like any other. But
        // one of this PC is known here, wherever it goes.
        self.drag.pull.load = None;
        match (what, place) {
            (_, Place::Nowhere | Place::In(_)) => {}
            (Pulled::Mine(window, _), Place::Here) if thrown => self.stays_home(window),
            (Pulled::Mine(window, _), Place::Here) => {
                self.comes_home(window, None, grip);
            }
            (Pulled::Mine(window, size), Place::There(peer, session)) => {
                // First of all, as only so many can be shown at a time.
                for (number, on) in self.shown_on(window) {
                    if on != peer {
                        self.end_window(number);
                    }
                }
                if let Err(why) = self.start_showing(window, peer, true) {
                    self.raise_trouble(peer, why);
                    return self.stays_home(window);
                }
                self.publish_windows();
                let Some(carried) = self.as_carried((window, size), peer, grip, false) else {
                    return;
                };
                self.send_input(
                    peer,
                    InputMessage::Carry {
                        session,
                        what: carried,
                    },
                    false,
                );
                if thrown {
                    return self.let_go_there(peer, session);
                }
                self.drag.pull.load = Some(Load {
                    what,
                    grip,
                    place,
                    thrown,
                });
            }
            (Pulled::Theirs(_), Place::Here) => {
                self.put_in_hand(None, what, grip);
                if thrown {
                    self.put_down(None, self.cursor_pos);
                }
            }
            (Pulled::Theirs(picture), Place::There(peer, session)) if peer == picture.from => {
                let what = Carried::Home {
                    id: picture.id,
                    grip,
                };
                self.send_input(peer, InputMessage::Carry { session, what }, false);
                self.is_held_on(peer);
                if thrown {
                    self.let_go_there(peer, session);
                }
            }
            (Pulled::Theirs(picture), Place::There(peer, session))
                if picture.to == Some(peer) && self.can_pull(peer) =>
            {
                let what = picture.as_handed(grip);
                self.send_input(peer, InputMessage::Carry { session, what }, false);
                self.is_held_on(peer);
                if thrown {
                    self.let_go_there(peer, session);
                }
            }
            // It was put down on the PC in between, or comes up there by itself.
            (Pulled::Theirs(_), Place::There(..)) => {}
        }
    }

    /// What came along to `peer` is let go of where our cursor is there.
    fn let_go_there(&mut self, peer: DeviceId, session: u32) {
        let PxPoint { x, y } = self.control.as_ref().map(|c| c.vpos()).unwrap_or_default();
        let release = InputMessage::Button {
            session,
            button: BUTTON_LEFT,
            down: false,
            x,
            y,
        };
        self.send_input(peer, release, false);
    }

    /// The button that our user holds holds something on that PC now, though it was
    /// pressed on another one.
    fn is_held_on(&mut self, device: DeviceId) {
        for (button, on) in &mut self.drag.pressed {
            if *button == MouseButton::Left {
                *on = device;
            }
        }
    }

    /// Our own user has released the left button, wherever the cursor is.
    pub(super) fn own_pull_ends(&mut self) {
        self.drag.pull.refused = false;
        // The push over the edge counts, however short it was.
        if let Some(leaving) = &mut self.drag.pull.leaving {
            leaving.thrown |= leaving.taker == Taker::Own;
        }
        // Once it is there, the release goes there as every one does.
        let on_its_way = |load: &Load| load.place == Place::Nowhere;
        self.drag.pull.load.take_if(|load| !on_its_way(load));
        if let Some(load) = &mut self.drag.pull.load {
            load.thrown = true;
        }
        self.put_down(None, self.cursor_pos);
    }

    /// Escape ends it: a window of this PC comes home. `false` for one of another
    /// PC, whose Windows sees to that.
    pub(super) fn escape_ends_pull(&mut self) -> bool {
        let mine = |load: &mut Load| matches!(load.what, Pulled::Mine(..));
        let load = self.drag.pull.load.take_if(mine);
        let Some(Pulled::Mine(window, _)) = load.map(|load| load.what) else {
            return false;
        };
        for number in self.numbers_of(window) {
            self.end_window(number);
        }
        self.publish_windows();
        true
    }

    /// Nothing is pulled any more, by anyone.
    pub(super) fn drop_pulls(&mut self) {
        self.drag.pull = PullShare::default();
    }
}

/// In: a window in the hand of whoever moves the cursor here.
impl Engine {
    /// The cursor of `peer` has brought a window along.
    pub(super) fn on_window_brought(&mut self, peer: DeviceId, what: Carried) {
        let from = match what {
            Carried::Handed { owner, .. } => owner,
            _ => peer,
        };
        if !self.may_share_windows_with(from) {
            return;
        }
        // Its first movement may still be on its way.
        let at = self.control.as_ref().and_then(|c| c.in_leg_pos(peer));
        if let (Some(PxPoint { x, y }), Some(input)) = (at, &mut self.input) {
            let _ = input.injector.inject(&InputEvent::MouseMove { x, y });
        }
        match self.pulled(peer, what) {
            Some((Pulled::Mine(window, _), grip)) => self.comes_home(window, Some(peer), grip),
            Some((what, grip)) => self.put_in_hand(Some(peer), what, grip),
            None => {}
        }
    }

    /// A window of this PC comes home in the hand of `person`.
    fn comes_home(&mut self, window: WindowId, person: Option<DeviceId>, grip: u16) {
        let was_away = self.is_away(window);
        self.returns_as(window, Return::InHand(grip));
        for number in self.numbers_of(window) {
            self.end_window(number);
        }
        if was_away {
            self.put_in_hand(person, Pulled::Mine(window, self.size_of(window)), grip);
        }
        self.publish_windows();
    }

    fn put_in_hand(&mut self, person: Option<DeviceId>, what: Pulled, grip: u16) {
        let until = self.clock.now_ms() + WAIT_MS;
        self.drag.pull.hand = Some(Hand {
            person,
            what,
            grip,
            follows: false,
            begun: None,
            released: None,
            until,
        });
        self.fill_hand();
    }

    /// If the window of another PC that somebody is to have in his hand is here now,
    /// he gets it.
    pub(in super::super) fn fill_hand(&mut self) {
        let Some(hand) = self.drag.pull.hand.as_ref().filter(|h| h.begun.is_none()) else {
            return;
        };
        let Pulled::Theirs(picture) = hand.what else {
            return;
        };
        let (grip, released) = (hand.grip, hand.released);
        if let Some(window) = self.shown_here(picture.from, picture.id) {
            match released {
                None => window.take_in_hand(picture.size, grip),
                Some(at) => window.put_down(picture.size, grip, at),
            }
        }
    }

    /// A window follows the cursor of the hand that it is for.
    fn on_in_hand(&mut self, is_it: impl FnOnce(&Pulled) -> bool) {
        let until = self.clock.now_ms() + PRESS_MS;
        let hand = self.drag.pull.hand.as_mut();
        let waits = |h: &&mut Hand| h.begun.is_none() && h.released.is_none() && is_it(&h.what);
        if let Some(hand) = hand.filter(waits) {
            (hand.follows, hand.until) = (true, until);
            self.press_in_hand();
        }
    }

    /// Presses the button on that window, so that Windows moves it from now on. As the
    /// hand goes on meanwhile, not before the cursor is right on its bar: nothing else
    /// is ever pressed. And only once, as a second press on a title bar would make the
    /// window fill the screen. If it gets lost, the window goes on following.
    pub(in super::super) fn press_in_hand(&mut self) {
        let hand = self.drag.pull.hand.as_ref();
        let waits = |h: &&Hand| h.follows && h.begun.is_none() && h.released.is_none();
        let Some(hand) = hand.filter(waits) else {
            return;
        };
        let person = hand.person;
        if !self.is_at_hand(hand.what) {
            let net = self.net_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(PRESS_AGAIN).await;
                let again = NetEvent::Windows(Box::new(WindowsEvent::PressInHand));
                let _ = net.send(again).await;
            });
            return;
        }
        let at = person.and_then(|peer| self.control.as_ref()?.in_leg_pos(peer));
        let pressed = self.input.as_mut().map(|input| match at {
            // Our own user's hand is right here, and its release is enough.
            None => input.injector.press_for_hand(MouseButton::Left),
            Some(PxPoint { x, y }) => input.injector.inject(&InputEvent::MouseButton {
                button: MouseButton::Left,
                down: true,
                x,
                y,
            }),
        });
        if let Some(Err(error)) = pressed {
            tracing::warn!(%error, "a window could not be taken into the hand");
        }
        let now = self.clock.now_ms();
        if let Some(hand) = &mut self.drag.pull.hand {
            hand.begun = Some(now);
        }
        if let Some(identity) = self.identity.as_ref().filter(|_| person.is_none()) {
            let here = identity.device_id();
            self.is_held_on(here);
        }
    }

    /// Whether the cursor is on the bar of a window that follows it.
    fn is_at_hand(&self, what: Pulled) -> bool {
        let input = self.input.as_ref();
        match what {
            Pulled::Theirs(picture) => {
                let id = self.id_here(picture.from, picture.id);
                let stage = input.and_then(|input| input.stage.as_ref());
                id.zip(stage)
                    .is_some_and(|(id, stage)| stage.is_at_hand(id))
            }
            Pulled::Mine(window, _) => {
                let away = input.and_then(|input| input.away.as_ref());
                away.is_some_and(|away| away.is_at_hand(window))
            }
        }
    }

    pub(in super::super) fn on_shown_in_hand(&mut self, shown: ShownId) {
        let of = self.shown_from(shown);
        self.on_in_hand(|what| matches!(what, Pulled::Theirs(p) if Some((p.from, p.id)) == of));
    }

    pub(in super::super) fn on_home_in_hand(&mut self, window: WindowId) {
        self.on_in_hand(|what| matches!(what, Pulled::Mine(own, _) if *own == window));
    }

    /// `person` has released the left button at `at`, and with it the window in the
    /// hand.
    fn put_down(&mut self, person: Option<DeviceId>, at: PxPoint) {
        let now = self.clock.now_ms();
        let hand = self.drag.pull.hand.as_mut();
        let Some(hand) = hand.filter(|h| h.person == person && h.released.is_none()) else {
            return;
        };
        if let Some(begun) = hand.begun {
            // This lets go of it by itself, if the button was down by then.
            self.drag.pull.hand = None;
            if person.is_none() && now - begun < CLOSE_MS {
                self.release_left(at);
            }
            return;
        }
        hand.released = Some(at);
        if let Pulled::Mine(window, _) = hand.what {
            let away = self.input.as_mut().and_then(|input| input.away.as_mut());
            if let Some(away) = away {
                away.let_go(window);
            }
        }
        self.fill_hand();
    }

    /// A visitor has released the left button at `at`. The release itself happens
    /// here as every one does.
    pub(super) fn visitor_pull_ends(&mut self, peer: DeviceId, at: PxPoint) {
        self.drag.pull.refused = false;
        // One that is about to leave does so all the same.
        self.put_down(Some(peer), at);
    }

    /// Every button is about to be released here: what a visitor holds is put down.
    pub(super) fn visitors_put_down(&mut self) {
        let person = self.drag.pull.hand.as_ref().and_then(|hand| hand.person);
        if let Some(peer) = person {
            let at = self.control.as_ref().and_then(|c| c.in_leg_pos(peer));
            self.put_down(Some(peer), at.unwrap_or(self.cursor_pos));
        }
    }

    /// The pulling's share of the control tick.
    pub(super) fn pull_tick(&mut self, now: u64) {
        self.pull_over();
        let over = |hand: &mut Hand| hand.begun.is_none() && now >= hand.until;
        self.drag.pull.hand.take_if(over);
    }
}
