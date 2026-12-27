//! Files that are dragged out of a window of another PC, and into one (phase 7 plan,
//! T4d).
//!
//! **Out.** The cursor leaves the picture with the button held (`WindowInput::Beside`).
//! The PC of the window ends what is dragged there, as at an edge of the screen, and
//! says what it was. On the PC that shows it the drag goes on with the same files.
//!
//! **In.** A picture is one more place that a cursor can carry files to. The PC that
//! shows it tells the other one with `Carry`, and then where the cursor is and when the
//! button goes up. The drag goes on over there in the window itself, with the mouse that
//! is lent to whoever uses it (`loan`).

use std::sync::Arc;

use yoink_layout::PxPoint;
use yoink_platform::{CursorLoad, InputEvent, MouseButton, ShownId, ShownInput};
use yoink_proto::{Carried, DeviceId, InputMessage, WindowMessage, WindowUser};

use super::super::Engine;
use super::super::clipboard::Clip;
use super::{
    ANSWER_MS, Answer, Going, Guest, Load, Place, Taker, Whose, about, unknown_files, why_not,
};

/// A place in the picture of a window of another PC.
#[derive(Debug, Clone, Copy)]
pub(super) struct Into {
    /// The window's number.
    pub(super) number: u64,
    /// The PC it is from.
    pub(super) peer: DeviceId,
    at: PxPoint,
}

/// What was brought into a window of this PC from afar.
pub(super) struct Brought {
    number: u64,
    pub(super) peer: DeviceId,
    pub(super) copy: u64,
    /// The files, once their list is here.
    pub(super) clip: Option<Arc<Clip>>,
    /// When it is given up if the drag has not begun by then, engine clock, ms.
    until: u64,
    /// The window was brought to the front for it.
    raised: bool,
}

/// On the PC that shows the window.
impl Engine {
    /// The picture that is to be seen at this place, if files can go into it.
    pub(super) fn picture_at(&self, at: PxPoint) -> Option<Into> {
        if !self.shows_windows() {
            return None;
        }
        let stage = self.input.as_ref()?.stage.as_ref()?;
        let (ShownId(number), at) = stage.under(at)?;
        let peer = self.usable_here(number)?;
        let takes_files = self.can_pull(peer) && self.shares_files_with(peer);
        takes_files.then_some(Into { number, peer, at })
    }

    /// Whether a program here drags something over a picture that files can go into.
    fn drags_into_picture(&self, at: PxPoint) -> bool {
        // What is held in a picture is dragged on another PC.
        let busy = self.drag.taking.is_some() || self.drag.leaving.is_some();
        if busy || self.is_held_in_picture() || self.picture_at(at).is_none() {
            return false;
        }
        self.is_dragging_here()
    }

    /// Whether a program of this PC drags something.
    fn is_dragging_here(&self) -> bool {
        let drags = self.input.as_ref().and_then(|input| input.drags.as_ref());
        drags.is_some_and(|drags| drags.dragging())
    }

    /// Our own user has moved his cursor here, maybe with something in his hand.
    pub(super) fn own_drag_moved(&mut self) {
        let at = self.cursor_pos;
        if self.drag.load.is_some() {
            self.hand_over();
            if let Some(Load {
                place: Place::In(number),
                ..
            }) = self.drag.load
            {
                self.move_in_picture(number, at);
            }
            return;
        }
        let (here, pressed) = (self.pointer_on(), self.drag.pressed.last());
        if pressed.is_some_and(|(_, on)| Some(*on) == here) && self.drags_into_picture(at) {
            self.take_here(at, Taker::Own);
        }
    }

    /// The same for a visitor who moves the cursor here.
    pub(in super::super) fn visitor_drag_moved(&mut self, at: PxPoint) {
        if self.drag.guest.is_some() {
            self.receive_guest();
            let within = self.drag.guest.as_ref().and_then(|guest| guest.within);
            if let Some(number) = within {
                self.move_in_picture(number, at);
            }
            return;
        }
        let holds = self.input.as_ref().is_some_and(|input| {
            let held = input.injector.held();
            !held.buttons.is_empty()
        });
        let control = self.control.as_ref();
        let visitor = control.and_then(|control| {
            let peer = control.floor_holder()?;
            Some((peer, control.in_leg_session(peer)?))
        });
        if let Some((peer, session)) = visitor
            && holds
            && self.drags_into_picture(at)
        {
            self.take_here(at, Taker::Within(peer, session));
        }
    }

    /// What a visitor dragged here was taken, to go into a picture.
    pub(super) fn on_taken_within(
        &mut self,
        peer: DeviceId,
        session: u32,
        clip: Option<Arc<Clip>>,
    ) {
        let Some(clip) = clip else {
            return self.hint(Some(peer), CursorLoad::NotFiles);
        };
        self.look_through(&clip, peer);
        self.drag.guest = Some(Guest {
            peer,
            session,
            copy: clip.id,
            load: CursorLoad::Files { files: 0, bytes: 0 },
            clip: Some(clip),
            within: None,
        });
        self.receive_guest();
    }

    /// A cursor that carries these files is over a picture now.
    pub(super) fn bring_into(&mut self, into: Into, clip: &Arc<Clip>, what: Carried) {
        let Into {
            number,
            peer,
            at: PxPoint { x, y },
        } = into;
        tracing::info!(peer = %peer.short_hex(), "files are dragged into a window of another PC");
        self.offer_dragged(clip, peer, None);
        self.set_held_in_picture(number, true);
        self.pass_on(number, ShownInput::Event(InputEvent::MouseMove { x, y }));
        self.tell_window(number, WindowMessage::Carry { what });
    }

    /// It has moved there.
    fn move_in_picture(&mut self, number: u64, at: PxPoint) {
        let into = self.picture_at(at).filter(|into| into.number == number);
        if let Some(PxPoint { x, y }) = into.map(|into| into.at) {
            self.pass_on(number, ShownInput::Event(InputEvent::MouseMove { x, y }));
        }
    }

    /// It is not there any more, and nothing was dropped.
    pub(super) fn out_of_picture(&mut self, number: u64) {
        let what = Carried::Nothing;
        self.set_held_in_picture(number, false);
        self.tell_window(number, WindowMessage::Carry { what });
    }

    /// The same for what a visitor's cursor has brought into one.
    pub(super) fn leave_picture(&mut self) {
        let guest = self.drag.guest.as_mut();
        if let Some(number) = guest.and_then(|guest| guest.within.take()) {
            self.out_of_picture(number);
        }
    }

    /// The button goes up over the picture, so the files are dropped there. `None` is
    /// our own user.
    pub(super) fn drop_into(&mut self, number: u64, at: PxPoint, whose: Option<DeviceId>) {
        let into = self.picture_at(at).filter(|into| into.number == number);
        if let Some(PxPoint { x, y }) = into.map(|into| into.at) {
            let (button, down) = (MouseButton::Left, false);
            let release = InputEvent::MouseButton { button, down, x, y };
            self.pass_on(number, ShownInput::Event(release));
        } else {
            self.out_of_picture(number);
            self.hint(whose, CursorLoad::TooEarly);
        }
        self.show_tags();
    }

    /// A visitor leaves with files that he has taken up here, over a picture. His own PC
    /// does not know of them yet.
    pub(super) fn gives_guest_along(&mut self, peer: DeviceId, session: u32) -> bool {
        let guest = self.drag.guest.as_ref().filter(|guest| guest.peer == peer);
        let Some(clip) = guest.and_then(|guest| guest.clip.clone()) else {
            return false;
        };
        let Some(what) = about(&clip) else {
            return false;
        };
        self.forget_guest(peer);
        let shared = self.shares_files_with(peer);
        if shared {
            self.offer_dragged(&clip, peer, None);
        }
        let what = if shared { what } else { Carried::Refused };
        self.send_input(peer, InputMessage::Carry { session, what }, true);
        true
    }

    /// The PC of a window that is shown here says what our own user has dragged out of
    /// it.
    pub(in super::super) fn on_dragged_out(&mut self, peer: DeviceId, what: Carried) {
        let (here, pressed) = (self.pointer_on(), self.drag.pressed.last());
        let held = pressed.filter(|(_, on)| Some(*on) == here);
        let Some(button) = held.map(|(button, _)| *button) else {
            // Let go of in the meantime, the files just stay.
            return self.hint(None, why_not(what).unwrap_or(CursorLoad::TooEarly));
        };
        self.now_carries(peer, what, button);
        self.drag_tick();
    }
}

/// On the PC of the window: out of it.
impl Engine {
    /// Whoever uses window `number` is beside it, with a button held. What is dragged
    /// in there leaves it with him; `false` when that is nothing.
    pub(in super::super) fn drag_leaves_window(&mut self, number: u64, by: WindowUser) -> bool {
        let stays = by == WindowUser::Other || self.drag.taking.is_some();
        if stays || !self.is_dragging_here() {
            return false;
        }
        let own = by == WindowUser::Yours;
        let at = self.place_in_window();
        at.is_some_and(|at| self.take_here(at, Taker::Window { number, own }))
    }

    /// If something is dragged in the window that is used from afar, no program gets it
    /// when the button goes up next.
    pub(in super::super) fn spoil_drag(&mut self) {
        if self.is_dragging_here()
            && let Some(at) = self.place_in_window()
        {
            self.catch_drag(at);
        }
    }

    /// What was dragged in window `number` has left it: these files, or something else.
    pub(super) fn on_taken_out(&mut self, number: u64, own: bool, clip: Option<Arc<Clip>>) {
        let Some((peer, _)) = self.shown_window(number) else {
            return;
        };
        if own {
            // Our own cursor is over there, and what it carries is known here.
            let Some((button, _)) = self.drag.pressed.last().copied() else {
                return;
            };
            let copy = clip.as_ref().map(|clip| clip.id);
            self.drag.load = Some(Load {
                what: copy.map_or(Carried::Other, unknown_files),
                clip: clip.clone(),
                from: None,
                button,
                place: Place::Nowhere,
            });
            if let Some(clip) = &clip {
                self.look_through(clip, peer);
            }
            return self.drag_tick();
        }
        let answer = Answer::Window(number);
        match clip {
            None => self.answer(peer, answer, Carried::Other),
            Some(_) if !self.shares_files_with(peer) => {
                self.answer(peer, answer, Carried::Refused);
            }
            Some(clip) => {
                // It hears of them once they have been looked through.
                self.offer_dragged(&clip, peer, Some(answer));
                self.look_through(&clip, peer);
            }
        }
    }

    /// Tells `peer` what was dragged here.
    pub(super) fn answer(&mut self, peer: DeviceId, how: Answer, what: Carried) {
        match how {
            Answer::Grab(session) => {
                self.send_input(peer, InputMessage::Carry { session, what }, true);
            }
            Answer::Window(number) => self.tell_window(number, WindowMessage::Carry { what }),
        }
    }
}

/// On the PC of the window: into it.
impl Engine {
    /// Whoever uses window `number` brings files into it, or has taken them out again.
    pub(in super::super) fn on_dragged_in(&mut self, number: u64, peer: DeviceId, what: Carried) {
        self.forget_brought();
        let Carried::Files { copy, .. } = what else {
            return;
        };
        if !self.shares_files_with(peer) {
            return;
        }
        // Back where they came from, they are at hand.
        let clip = self.drag.offered_to(peer, copy);
        if clip.is_none() {
            self.ask_for_files(peer, copy);
        }
        let until = self.clock.now_ms() + ANSWER_MS;
        self.drag.brought = Some(Brought {
            number,
            peer,
            copy,
            clip,
            until,
            raised: false,
        });
        self.act_in_window();
    }

    fn goes_on_in(&self, number: u64) -> Option<&Going> {
        let going = self.drag.going.as_ref();
        going.filter(|going| going.whose == Whose::Window(number))
    }

    /// Whether something was brought into this window whose drag has not begun yet. What
    /// drops it has to wait.
    pub(in super::super) fn brings_into(&self, number: u64) -> bool {
        let brought = self.drag.brought.as_ref();
        let begun = |going: &Going| going.begun.is_some();
        brought.is_some_and(|it| it.number == number) && !self.goes_on_in(number).is_some_and(begun)
    }

    /// The files of that, if their drag can begin now.
    pub(in super::super) fn to_begin_in(&self, number: u64) -> Option<Arc<Clip>> {
        let brought = self
            .drag
            .brought
            .as_ref()
            .filter(|it| it.number == number)?;
        let clip = brought.clip.as_ref()?;
        self.drag.going.is_none().then(|| Arc::clone(clip))
    }

    /// Whether the window has to come to the front for it, which is tried once.
    pub(in super::super) fn raises_for_drag(&mut self) -> bool {
        let brought = self.drag.brought.as_mut();
        brought.is_some_and(|it| !std::mem::replace(&mut it.raised, true))
    }

    /// The cursor is in the window, so it begins.
    pub(in super::super) fn begin_in_window(&mut self, number: u64, clip: &Arc<Clip>) {
        self.begin_drag(Whose::Window(number), clip);
    }

    /// Whether the drag in this window is Yoink's own.
    pub(in super::super) fn drags_in_window(&self, number: u64) -> bool {
        self.goes_on_in(number).is_some()
    }

    /// The button went up in the window: that has dropped it.
    pub(in super::super) fn dropped_in_window(&mut self, number: u64) {
        if self.drags_in_window(number) {
            (self.drag.going, self.drag.brought) = (None, None);
        }
    }

    /// Whoever uses a window has to let go of all there. Nothing is dropped, and once it
    /// is his turn again, the drag begins again.
    pub(in super::super) fn end_drag_in_window(&mut self) {
        let in_window = |going: &Going| matches!(going.whose, Whose::Window(_));
        if self.drag.going.as_ref().is_some_and(in_window) {
            self.end_drag_here();
            self.drag_there_is_over();
        }
    }

    /// Nothing is brought into a window any more.
    pub(in super::super) fn forget_brought(&mut self) {
        self.end_drag_in_window();
        self.drag.brought = None;
    }

    /// The same if it was this window.
    pub(in super::super) fn forget_brought_into(&mut self, number: u64) {
        let brought = self.drag.brought.as_ref();
        if brought.is_some_and(|it| it.number == number) {
            self.forget_brought();
        }
    }

    /// The share of the control tick: what does not begin is given up.
    pub(super) fn brought_tick(&mut self, now: u64) {
        let brought = self.drag.brought.as_ref();
        let late = brought.filter(|it| now >= it.until).map(|it| it.number);
        if late.is_some_and(|number| self.brings_into(number)) {
            tracing::info!("what was brought into a window could not be dragged there");
            self.forget_brought();
            self.act_in_window();
        }
    }
}
