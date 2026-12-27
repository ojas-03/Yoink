//! Files that a cursor carries from PC to PC (phase-5b plan T3, ADR 0020).
//!
//! **Leaving.** With a button held, the cursor crosses only if something is
//! dragged with it. That drag ends on the PC being left, by a release of the
//! button that no program there gets anything of. On another PC a `Grab` asks
//! for it, and `Carry` says what there was.
//!
//! **Carrying.** What our own cursor carries is its [`Load`], known here for
//! as long as the button is held, wherever the cursor is. Each PC it enters
//! is told with `Carry` and lets a drag of the files begin under the cursor;
//! at home that happens here. When the cursor leaves, that drag ends without
//! a drop.
//!
//! **Dropping.** The user's own release of the button drops a copy. From then
//! on it is a paste like any other, which `files` takes care of.
//!
//! `Grab` and `Carry` ride the input channel, so no release of the button
//! can overtake them.
//!
//! A window of another PC that is shown here is one more place that files can
//! be dragged into and out of (`window`).

mod pull;
mod window;

use std::path::PathBuf;
use std::sync::Arc;

use yoink_layout::PxPoint;
use yoink_layout::crossing::Crossing;
use yoink_platform::{
    ClipboardFiles, CursorLoad, DragEvent, GuestSprite, InputDevices, InputEvent, MouseButton,
    guest_color,
};
use yoink_proto::{BUTTON_LEFT, Capabilities, Carried, DeviceId, InputMessage, Manifest};

use super::Engine;
use super::clipboard::Clip;
use super::files::ClipFiles;
use crate::control::{ControlMachine, ControlPhase};
use crate::files::TransferEnd;
use crate::layout_wire::{layout_device, proto_device};

/// How long the cursor waits at an edge for what is dragged there. Then it
/// crosses without; what comes later goes after it.
const LEAVE_MS: u64 = 400;
/// A release of the button may have come before Yoink's press, and only be
/// heard of after it, when the two are this close.
const CLOSE_MS: u64 = 100;
/// How long the answer counts that nothing is being dragged.
const STAY_MS: u64 = 50;
/// How long the tag of a cursor says why it carries nothing.
const HINT_MS: u64 = 2_500;
/// How long another PC may take to say what was dragged there.
const ANSWER_MS: u64 = 5_000;
/// How long dragged files stay on offer once nobody reads them any more. After
/// the drop, Windows may be waiting for the user to say whether to replace a
/// file.
const OFFER_MS: u64 = 600_000;
/// The virtual-key code of Escape.
const ESCAPE: u16 = 0x1B;

/// Where the load of our cursor is being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Nowhere yet: the cursor is on its way, or the files are not known.
    Nowhere,
    /// On this PC.
    Here,
    /// On another one, in this session.
    There(DeviceId, u32),
    /// On another one too, but in this window of it, which is shown here.
    In(u64),
}

/// What our own cursor carries.
struct Load {
    what: Carried,
    /// The files, once it is known which ones they are.
    clip: Option<Arc<Clip>>,
    /// The PC they were dragged out of, if not this one.
    from: Option<DeviceId>,
    /// The button that holds them.
    button: MouseButton,
    place: Place,
}

/// What a visitor's cursor has brought here.
struct Guest {
    peer: DeviceId,
    session: u32,
    copy: u64,
    /// What its tag says.
    load: CursorLoad,
    /// The files, once their list is here.
    clip: Option<Arc<Clip>>,
    /// They are in this window of another PC, which is shown here.
    within: Option<u64>,
}

/// Whose hand a drag on this PC hangs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Whose {
    /// Our own user's.
    Own,
    /// A visitor's.
    Visitor(DeviceId),
    /// That of whoever uses this window of ours from afar.
    Window(u64),
}

/// The drag that goes on on this PC.
struct Going {
    number: u64,
    whose: Whose,
    /// Since when Yoink holds the button down for it, engine clock, ms.
    begun: Option<u64>,
    clip: Arc<Clip>,
}

/// Whose cursor takes along what is being dragged here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taker {
    /// Our own.
    Own,
    /// A visitor's, in this session.
    Visitor(DeviceId, u32),
    /// The same, but it stays here: it is over a window of another PC.
    Within(DeviceId, u32),
    /// That of whoever uses this window of ours from afar, which it leaves. It may be
    /// our `own` one, over there.
    Window { number: u64, own: bool },
}

/// Where it is said what was dragged.
#[derive(Debug, Clone, Copy)]
enum Answer {
    /// As the answer to a `Grab` in this session.
    Grab(u32),
    /// Through the channel of this window.
    Window(u64),
}

/// Dragged files that a peer may fetch (I7).
struct DragOffer {
    peer: DeviceId,
    clip: Arc<Clip>,
    /// Engine clock, ms.
    until: u64,
    /// It has not been told of them yet.
    answer: Option<Answer>,
}

/// The engine's book-keeping on what cursors carry.
#[derive(Default)]
pub(super) struct DragShare {
    /// The buttons our user holds, last pressed last, and the PC each was
    /// pressed on. One whose release was missed stays until it is pressed
    /// again.
    pressed: Vec<(MouseButton, DeviceId)>,
    /// Something is held here that cannot leave, and until when that is not
    /// looked at again.
    stays: Option<u64>,
    /// A crossing that waits for what is dragged on the PC being left, and
    /// until when.
    leaving: Option<(Crossing, u64)>,
    /// The drag on this PC is being ended for this cursor.
    taking: Option<Taker>,
    /// The PC and session we have asked for what is dragged there, and until
    /// when its answer counts.
    asked: Option<(DeviceId, u32, u64)>,
    load: Option<Load>,
    guest: Option<Guest>,
    /// What was brought into a window of ours from afar.
    brought: Option<window::Brought>,
    going: Option<Going>,
    /// The number of the last one.
    last_going: u64,
    offers: Vec<DragOffer>,
    /// Escape was pressed to end the load, so its release is not for others
    /// either.
    escape: bool,
    /// Why a cursor here carries nothing (`None`: our own user's), and until
    /// when its tag says so.
    hint: Option<(Option<DeviceId>, CursorLoad, u64)>,
    /// The cursors of visitors, without what they carry.
    guests: Vec<GuestSprite>,
    /// All tags as last drawn.
    tags: Vec<GuestSprite>,
    /// Windows, which go the same way.
    pull: pull::PullShare,
}

impl DragShare {
    /// The files with this id, wherever they are still in use.
    pub(super) fn clip(&self, id: u64) -> Option<Arc<Clip>> {
        let load = self.load.iter().filter_map(|load| load.clip.as_ref());
        let guest = self.guest.iter().filter_map(|guest| guest.clip.as_ref());
        let brought = self.brought.iter().filter_map(|it| it.clip.as_ref());
        let going = self.going.iter().map(|going| &going.clip);
        let offers = self.offers.iter().map(|offer| &offer.clip);
        let mut clips = load.chain(guest).chain(brought).chain(going).chain(offers);
        clips.find(|clip| clip.id == id).cloned()
    }

    /// The files with this id, if they are on offer to `peer`.
    pub(super) fn offered_to(&self, peer: DeviceId, id: u64) -> Option<Arc<Clip>> {
        let mut offers = self.offers.iter();
        let offer = offers.find(|offer| offer.peer == peer && offer.clip.id == id);
        offer.map(|offer| Arc::clone(&offer.clip))
    }
}

/// Leaving with a button held.
impl Engine {
    /// The PC our cursor is on.
    fn pointer_on(&self) -> Option<DeviceId> {
        match self.control_phase() {
            ControlPhase::Remote { target, .. } => Some(target),
            _ => self.identity.as_ref().map(|identity| identity.device_id()),
        }
    }

    /// Whether `peer` knows what to do with `Grab` and `Carry`.
    fn drags_with(&self, peer: DeviceId) -> bool {
        let session = self.sessions.get(&peer);
        session.is_some_and(|s| s.capabilities.contains(Capabilities::DRAG))
    }

    /// Our cursor is about to cross with a button held. `true` when it may do
    /// so at once. Otherwise it stays, or crosses in a moment.
    pub(super) fn leaves_with_button(&mut self, crossing: &Crossing) -> bool {
        if self.drag.leaving.is_some() {
            return false;
        }
        if self.drag.load.is_some() {
            self.pick_up_again();
            return true;
        }
        if self.pulls() {
            return true;
        }
        let here = self.pointer_on();
        // It was pressed on another PC, so nothing is dragged with it here.
        let pressed = self.drag.pressed.last();
        if pressed.is_none_or(|(_, on)| Some(*on) != here) {
            return true;
        }
        let now = self.clock.now_ms();
        if self.drag.stays.is_some_and(|until| now < until) {
            self.edge.reset();
            return false;
        }
        let until = now + LEAVE_MS;
        if let ControlPhase::Remote {
            target, session, ..
        } = self.control_phase()
        {
            if !self.drags_with(target) {
                return true;
            }
            let at = self.control.as_ref().map(ControlMachine::vpos);
            let PxPoint { x, y } = at.unwrap_or_default();
            let to = proto_device(crossing.to);
            let grab = if self.can_pull(target) {
                InputMessage::GrabFor { session, x, y, to }
            } else {
                InputMessage::Grab { session, x, y }
            };
            self.send_input(target, grab, false);
            self.drag.asked = Some((target, session, until + ANSWER_MS));
            self.drag.leaving = Some((*crossing, until));
            return false;
        }
        let input = self.input.as_ref();
        let Some(drags) = input.and_then(|input| input.drags.as_ref()) else {
            return true;
        };
        if drags.dragging() && self.take_here(self.cursor_pos, Taker::Own) {
            self.drag.leaving = Some((*crossing, until));
            return false;
        }
        if let Some(at_once) = self.pulls_out(crossing, until) {
            return at_once;
        }
        self.stay();
        false
    }

    /// The button is held for something that cannot leave this PC: the cursor
    /// stays too, and may be pushed against the edge again.
    fn stay(&mut self) {
        let until = self.clock.now_ms() + STAY_MS;
        if self.drag.stays.replace(until).is_none() {
            tracing::info!("cursor stays: a button is held and nothing is dragged with it");
        }
        self.edge.reset();
    }

    /// The crossing that has waited for a drag goes ahead.
    fn leave_now(&mut self) {
        if let Some((crossing, _)) = self.drag.leaving.take() {
            self.cross(crossing);
        }
    }

    /// Ends what is being dragged here at `at`, for `taker` to take along.
    /// `false` when it cannot be ended without some program getting it.
    fn take_here(&mut self, at: PxPoint, taker: Taker) -> bool {
        let buttons = self.held_by(taker);
        if buttons.is_empty() || !self.catch_drag(at) {
            return false;
        }
        self.release_all_of(taker, at, buttons);
        self.drag.taking = Some(taker);
        true
    }

    /// Sees to it that no program gets what is dragged here when the button goes up at
    /// `at` next.
    fn catch_drag(&mut self, at: PxPoint) -> bool {
        let Some(input) = &mut self.input else {
            return false;
        };
        let ready = input.drags.as_ref().is_some_and(|drags| drags.take(at));
        if ready {
            // The program that drags looks again where the cursor is once it has
            // moved, and only then notices what has appeared there.
            let beside = if at.y > 0 { at.y - 1 } else { at.y + 1 };
            let _ = input
                .injector
                .inject(&InputEvent::MouseMove { x: at.x, y: beside });
        }
        ready
    }

    /// The buttons that `taker` holds here.
    fn held_by(&self, taker: Taker) -> Vec<MouseButton> {
        let injected = |input: &InputDevices| input.injector.held().buttons.into_iter().collect();
        match taker {
            Taker::Own => self.drag.pressed.iter().map(|(held, _)| *held).collect(),
            _ => self.input.as_ref().map(injected).unwrap_or_default(),
        }
    }

    /// Releases all that `taker` holds here, though his hand still does.
    fn release_here(&mut self, taker: Taker) {
        let at = match taker {
            Taker::Own => None,
            Taker::Visitor(peer, _) | Taker::Within(peer, _) => {
                self.control.as_ref().and_then(|c| c.in_leg_pos(peer))
            }
            Taker::Window { .. } => self.place_in_window(),
        };
        let buttons = self.held_by(taker);
        self.release_all_of(taker, at.unwrap_or(self.cursor_pos), buttons);
    }

    fn release_all_of(&mut self, taker: Taker, at: PxPoint, buttons: Vec<MouseButton>) {
        let Some(input) = &mut self.input else {
            return;
        };
        for button in buttons {
            let _ = input.injector.inject(&InputEvent::MouseButton {
                button,
                down: false,
                x: at.x,
                y: at.y,
            });
            if taker == Taker::Own
                && let Some(control) = &mut self.control
            {
                control.released_here(button);
            }
        }
    }

    /// What was dragged here has been taken: these files, or something else.
    fn on_taken(&mut self, files: Vec<PathBuf>) {
        let Some(taker) = self.drag.taking.take() else {
            return;
        };
        tracing::info!(top = files.len(), ?taker, "what was dragged here was taken");
        let clip = (!files.is_empty())
            .then(|| Arc::new(Clip::of_files(rand::random(), None, ClipFiles::here(files))));
        match taker {
            Taker::Own => {
                // Let go of in the meantime, the files just stay.
                if let Some((button, _)) = self.drag.pressed.last().copied() {
                    let copy = clip.as_ref().map(|clip| clip.id);
                    self.drag.load = Some(Load {
                        what: copy.map_or(Carried::Other, unknown_files),
                        clip: clip.clone(),
                        from: None,
                        button,
                        place: Place::Nowhere,
                    });
                }
                let leaving = self.drag.leaving.as_ref();
                let to = leaving.map(|(crossing, _)| proto_device(crossing.to));
                let into = || self.picture_at(self.cursor_pos).map(|into| into.peer);
                let to = to.or_else(into).or_else(|| self.pointer_on());
                if let (Some(clip), Some(to)) = (&clip, to) {
                    self.look_through(clip, to);
                }
                self.leave_now();
                self.drag_tick();
            }
            Taker::Within(peer, session) => self.on_taken_within(peer, session, clip),
            Taker::Window { number, own } => self.on_taken_out(number, own, clip),
            Taker::Visitor(peer, session) => {
                let what = match &clip {
                    None => Carried::Other,
                    Some(_) if !self.shares_files_with(peer) => Carried::Refused,
                    Some(clip) => {
                        // It hears of them once they have been looked through.
                        self.offer_dragged(clip, peer, Some(Answer::Grab(session)));
                        self.look_through(clip, peer);
                        return;
                    }
                };
                self.send_input(peer, InputMessage::Carry { session, what }, true);
            }
        }
    }
}

/// Files that have not been counted yet.
fn unknown_files(copy: u64) -> Carried {
    Carried::Files {
        copy,
        files: 0,
        bytes: 0,
    }
}

fn is_window(what: Carried) -> bool {
    matches!(
        what,
        Carried::Window { .. } | Carried::Home { .. } | Carried::Handed { .. }
    )
}

/// What a cursor that carries `clip` says of it; `None` while it is not known.
fn about(clip: &Clip) -> Option<Carried> {
    let list = clip.files.as_ref()?.list()?;
    Some(Carried::Files {
        copy: clip.id,
        files: list.files() as u32,
        bytes: list.total_bytes(),
    })
}

/// Carrying: the load of our own cursor.
impl Engine {
    /// The drags' share of the control tick, also run whenever the control
    /// state changes.
    pub(super) fn drag_tick(&mut self) {
        let now = self.clock.now_ms();
        let waited = |(_, until): &(Crossing, u64)| now >= *until;
        if self.drag.leaving.as_ref().is_some_and(waited) {
            tracing::info!("cursor crosses; what is dragged takes longer");
            self.leave_now();
        }
        self.hand_over();
        self.pull_tick(now);
        self.receive_guest();
        self.brought_tick(now);
        self.drop_drag_offers(now);
        self.show_tags();
    }

    /// Lets the load of our cursor be dragged where the cursor is now.
    fn hand_over(&mut self) {
        let Some(load) = &self.drag.load else {
            return;
        };
        let has_files = matches!(load.what, Carried::Files { .. });
        let mut into = None;
        let place = match self.control_phase() {
            ControlPhase::Entering { .. } => return,
            ControlPhase::Remote {
                target, session, ..
            } => Place::There(target, session),
            ControlPhase::Local => {
                into = self.picture_at(self.cursor_pos).filter(|_| has_files);
                into.map_or(Place::Here, |into| Place::In(into.number))
            }
        };
        let was = load.place;
        if was == place {
            return;
        }
        let mut what = load.what;
        if let Carried::Files { .. } = what {
            // Its list may still be on its way.
            let Some((clip, known)) = load
                .clip
                .clone()
                .and_then(|clip| Some((clip.clone(), about(&clip)?)))
            else {
                return;
            };
            what = known;
            match place {
                Place::There(peer, _) if self.shares_files_with(peer) => {
                    self.offer_dragged(&clip, peer, None);
                }
                Place::There(..) => what = Carried::Refused,
                // A visitor uses this PC's cursor until our user moves it.
                Place::Here | Place::In(_) if self.floor_is_taken() => return,
                Place::Here => {
                    self.leave_place(was);
                    self.begin_drag(Whose::Own, &clip);
                }
                Place::In(_) => {
                    self.leave_place(was);
                    if let Some(into) = into {
                        self.bring_into(into, &clip, what);
                    }
                    self.keep_escape(true);
                }
                Place::Nowhere => return,
            }
        }
        if let Place::There(peer, session) = place
            && self.drags_with(peer)
        {
            tracing::info!(peer = %peer.short_hex(), ?what, "cursor carries");
            self.send_input(peer, InputMessage::Carry { session, what }, false);
        }
        if let Some(load) = &mut self.drag.load {
            (load.place, load.what) = (place, what);
        }
        if let (Place::Here, Some(why)) = (place, why_not(what)) {
            self.hint(None, why);
        }
    }

    /// Whether a visitor moves the cursor here.
    fn floor_is_taken(&self) -> bool {
        let control = self.control.as_ref();
        control.is_some_and(|control| control.floor_holder().is_some())
    }

    /// Our cursor takes its load along again.
    fn pick_up_again(&mut self) {
        if let Some(load) = &mut self.drag.load {
            let was = std::mem::replace(&mut load.place, Place::Nowhere);
            self.leave_place(was);
        }
    }

    /// Our own drag is over at this place, without a drop.
    fn leave_place(&mut self, place: Place) {
        match place {
            Place::Here => self.end_drag_here(),
            Place::In(number) => {
                self.out_of_picture(number);
                self.keep_escape(false);
            }
            // Another PC ends the drag there by itself.
            Place::There(..) | Place::Nowhere => {}
        }
    }

    /// Our own user pressed or released a button, on whichever PC.
    pub(super) fn on_own_button(&mut self, button: MouseButton, down: bool) {
        self.drag.stays = None;
        self.drag.pressed.retain(|(held, _)| *held != button);
        if down {
            let on = self.pointer_on();
            self.drag.pressed.extend(on.map(|on| (button, on)));
            return;
        }
        if button == MouseButton::Left {
            self.own_pull_ends();
        }
        let load = self.drag.load.take_if(|load| load.button == button);
        let files = |load: &Load| matches!(load.what, Carried::Files { .. });
        let place = load.filter(files).map(|load| load.place);
        match place {
            Some(Place::Here) => {}
            Some(Place::In(number)) => {
                self.keep_escape(false);
                return self.drop_into(number, self.cursor_pos, None);
            }
            Some(Place::Nowhere) if self.control_phase() == ControlPhase::Local => {
                return self.hint(None, CursorLoad::TooEarly);
            }
            // On another PC the release goes there as every one does.
            _ => return,
        }
        let begun = self.drag.going.as_ref().and_then(|going| going.begun);
        let Some(begun) = begun else {
            // The drag has not begun yet, so there is nothing to drop.
            self.end_drag_here();
            self.hint(None, CursorLoad::TooEarly);
            return;
        };
        // This drops the files, all by itself if the drag hangs on the same
        // button and was there to notice.
        self.drag.going = None;
        self.keep_escape(false);
        let just_now = self.clock.now_ms() - begun < CLOSE_MS;
        if button != MouseButton::Left || just_now {
            self.release_left(self.cursor_pos);
        }
        self.show_tags();
    }

    /// Escape ends what our cursor carries. `true` when this press or release
    /// of a key was for that, and for nobody else.
    pub(super) fn escape_ends_load(&mut self, vk: u16, down: bool) -> bool {
        if vk != ESCAPE {
            return false;
        }
        if !down {
            return std::mem::take(&mut self.drag.escape);
        }
        if self.escape_ends_pull() {
            tracing::info!("Escape: the cursor pulls no window any more");
            self.drag.escape = true;
            return true;
        }
        let Some(load) = self.drag.load.take() else {
            return self.drag.escape;
        };
        tracing::info!("Escape: the cursor carries nothing any more");
        match load.place {
            Place::There(peer, session) if self.drags_with(peer) => {
                let what = Carried::Nothing;
                self.send_input(peer, InputMessage::Carry { session, what }, false);
            }
            place => self.leave_place(place),
        }
        self.drag.escape = true;
        self.show_tags();
        true
    }

    /// Nothing is carried any more, by anyone.
    pub(super) fn drop_loads(&mut self) {
        self.pick_up_again();
        self.leave_picture();
        self.end_drag_here();
        self.drag.load = None;
        self.drag.guest = None;
        self.drag.brought = None;
        self.drag.leaving = None;
        self.drag.taking = None;
        self.drag.pressed.clear();
        self.drop_pulls();
    }
}

/// The drag that goes on on this PC, whoever's cursor it hangs on.
impl Engine {
    /// Lets a drag of `clip` begin under the cursor.
    fn begin_drag(&mut self, whose: Whose, clip: &Arc<Clip>) {
        // It needs the mouse, which a window has while something is held in it.
        self.take_mouse_from_windows();
        let shown = clip.files.as_ref().map(ClipFiles::shown);
        let drags = self.input.as_ref().and_then(|input| input.drags.as_ref());
        let (Some(files), Some(drags)) = (shown, drags) else {
            return;
        };
        self.drag.last_going += 1;
        let number = self.drag.last_going;
        let away = matches!(files, ClipboardFiles::Away(_));
        tracing::info!(?whose, away, "a drag goes on here");
        drags.carry(number, files);
        self.keep_escape(whose == Whose::Own);
        self.drag.going = Some(Going {
            number,
            whose,
            begun: None,
            clip: Arc::clone(clip),
        });
        if let Some(from) = clip.from.filter(|_| away) {
            self.fetch_ahead(clip, from);
        }
    }

    /// Windows has heard something of a drag here.
    pub(super) fn on_drag_event(&mut self, event: DragEvent) {
        match event {
            DragEvent::Taken(files) => self.on_taken(files),
            DragEvent::Begun(number) => self.on_drag_begun(number),
        }
    }

    /// The drag with this number has begun, and Yoink has pressed the button
    /// for it.
    fn on_drag_begun(&mut self, number: u64) {
        let now = self.clock.now_ms();
        let going = self.drag.going.as_mut().filter(|g| g.number == number);
        let Some(going) = going else {
            // Nobody wants it any more.
            let there = self.place_in_window().filter(|_| self.is_mouse_lent());
            self.release_left(there.unwrap_or(self.cursor_pos));
            return;
        };
        going.begun = Some(now);
        let whose = going.whose;
        // Our own user's hand is right here, and its release is enough.
        let hand = self.drag.load.as_ref().map(|load| load.button);
        let by_hand = whose == Whose::Own && hand == Some(MouseButton::Left);
        if let Some(input) = self.input.as_mut().filter(|_| !by_hand) {
            input.injector.adopt(MouseButton::Left);
        }
        if let Whose::Window(number) = whose {
            self.on_begun_in_window(number);
        }
    }

    /// Ends the drag that goes on here, if one does, without a drop.
    fn end_drag_here(&mut self) {
        let Some(going) = self.drag.going.take() else {
            return;
        };
        self.keep_escape(false);
        let drags = self.input.as_ref().and_then(|input| input.drags.as_ref());
        if let Some(drags) = drags {
            drags.cancel();
        }
        // Windows only looks up when something happens with the mouse. One
        // that has not begun yet is seen to when it does.
        if going.begun.is_some() {
            let control = self.control.as_ref();
            let at = match going.whose {
                Whose::Own => None,
                Whose::Visitor(peer) => control.and_then(|c| c.in_leg_pos(peer)),
                Whose::Window(_) => self.place_in_window(),
            };
            self.release_left(at.unwrap_or(self.cursor_pos));
        }
    }

    /// Lets go of the button that a drag here hangs on.
    fn release_left(&mut self, PxPoint { x, y }: PxPoint) {
        if let Some(input) = &mut self.input {
            let _ = input.injector.inject(&InputEvent::MouseButton {
                button: MouseButton::Left,
                down: false,
                x,
                y,
            });
        }
    }

    fn keep_escape(&self, on: bool) {
        if let Some(input) = &self.input {
            input.capture.keep_escape(on);
        }
    }
}

/// What visitors' cursors carry.
impl Engine {
    /// A message about something that is carried. `true` when it was for
    /// here, and not for the control machine.
    pub(super) fn on_drag_message(
        &mut self,
        peer: DeviceId,
        msg: &InputMessage,
        opened: bool,
    ) -> bool {
        match *msg {
            InputMessage::Grab { session, x, y } => {
                if !opened {
                    self.on_grab(peer, session, PxPoint { x, y }, peer);
                }
                true
            }
            InputMessage::GrabFor { session, x, y, to } => {
                if !opened {
                    self.on_grab(peer, session, PxPoint { x, y }, to);
                }
                true
            }
            InputMessage::Carry { session, what } => {
                if opened {
                    self.on_grab_answered(peer, session, what);
                } else {
                    self.on_brought(peer, session, what);
                }
                true
            }
            // Let go before the drag has begun here, there is nothing to
            // drop. The files stay where they are.
            InputMessage::Button {
                button,
                down: false,
                x,
                y,
                ..
            } if !opened => {
                if button == BUTTON_LEFT {
                    self.visitor_pull_ends(peer, PxPoint { x, y });
                }
                let his = |taker: &mut Taker| matches!(taker, Taker::Within(p, _) if *p == peer);
                self.drag.taking.take_if(his);
                let whose = Whose::Visitor(peer);
                let begun = |going: &Going| going.whose == whose && going.begun.is_some();
                let begun = self.drag.going.as_ref().is_some_and(begun);
                let guest = self.drag.guest.as_ref();
                let within = guest.is_some_and(|guest| guest.within.is_some());
                if !begun && !within && self.forget_guest(peer) {
                    self.hint(Some(peer), CursorLoad::TooEarly);
                }
                false
            }
            _ => false,
        }
    }

    /// A visitor's cursor leaves for `to` over the edge at `at`, with a button held.
    fn on_grab(&mut self, peer: DeviceId, session: u32, at: PxPoint, to: DeviceId) {
        let control = self.control.as_ref();
        let moves_cursor = control.is_some_and(|control| {
            control.in_leg_session(peer) == Some(session) && control.floor_holder() == Some(peer)
        });
        if !moves_cursor || self.gives_guest_along(peer, session) {
            return;
        }
        let drags = self.input.as_ref().and_then(|input| input.drags.as_ref());
        let dragging = drags.is_some_and(|drags| drags.dragging());
        let taker = Taker::Visitor(peer, session);
        // It is told of a window once that is out of sight.
        if dragging && self.take_here(at, taker) || self.takes_window(to, taker) {
            return;
        }
        let what = Carried::Nothing;
        self.send_input(peer, InputMessage::Carry { session, what }, true);
    }

    /// The PC that our cursor leaves says what was dragged there.
    fn on_grab_answered(&mut self, peer: DeviceId, session: u32, what: Carried) {
        let now = self.clock.now_ms();
        let ours = |asked: &mut (DeviceId, u32, u64)| {
            (asked.0, asked.1) == (peer, session) && now < asked.2
        };
        if self.drag.asked.take_if(ours).is_none() {
            return;
        }
        if what == Carried::Nothing {
            if self.drag.leaving.take().is_some() {
                self.stay();
            }
            return;
        }
        if is_window(what) {
            self.on_window_taken(peer, what);
            self.leave_now();
            return self.drag_tick();
        }
        if let Some((button, _)) = self.drag.pressed.last().copied() {
            self.now_carries(peer, what, button);
        }
        self.leave_now();
        self.drag_tick();
    }

    /// Our own cursor carries what was dragged on `peer`, with this button.
    fn now_carries(&mut self, peer: DeviceId, what: Carried, button: MouseButton) {
        let what = match what {
            Carried::Files { copy, .. } if self.shares_files_with(peer) => {
                self.ask_for_files(peer, copy);
                what
            }
            Carried::Files { .. } => Carried::Refused,
            other => other,
        };
        self.drag.load = Some(Load {
            what,
            clip: None,
            from: Some(peer),
            button,
            place: Place::Nowhere,
        });
    }

    /// A visitor's cursor has brought something along.
    fn on_brought(&mut self, peer: DeviceId, session: u32, what: Carried) {
        let live = self.control.as_ref().and_then(|c| c.in_leg_session(peer));
        if live != Some(session) {
            return;
        }
        self.forget_guest(peer);
        if is_window(what) {
            return self.on_window_brought(peer, what);
        }
        let shared = self.shares_files_with(peer);
        let (copy, load) = match (what, counted(what)) {
            (Carried::Files { copy, .. }, Some(load)) if shared => (copy, load),
            (what, load) => {
                let refused = load.map(|_| CursorLoad::NotShared);
                if let Some(why) = refused.or_else(|| why_not(what)) {
                    self.hint(Some(peer), why);
                }
                return;
            }
        };
        tracing::info!(peer = %peer.short_hex(), ?what, "a visitor carries files");
        // Back where they came from, they are at hand.
        let own = self.drag.offered_to(peer, copy);
        if own.is_none() {
            self.ask_for_files(peer, copy);
        }
        self.drag.guest = Some(Guest {
            peer,
            session,
            copy,
            load,
            clip: own,
            within: None,
        });
        self.receive_guest();
        self.show_tags();
    }

    /// Whatever `peer`'s cursor carries here stays where it was. `true` when
    /// that was something.
    fn forget_guest(&mut self, peer: DeviceId) -> bool {
        let is_his = |guest: &Guest| guest.peer == peer;
        if self.drag.guest.as_ref().is_some_and(is_his) {
            self.leave_picture();
        }
        let guest = self.drag.guest.take_if(|guest| guest.peer == peer);
        let going = self.drag.going.as_ref();
        if going.is_some_and(|going| going.whose == Whose::Visitor(peer)) {
            self.end_drag_here();
        }
        self.show_tags();
        guest.is_some()
    }
}

/// Visitors' drags, and files on offer.
impl Engine {
    /// Lets the drag that a visitor has brought along go on here, once it is
    /// known what it is and that visitor moves the cursor.
    fn receive_guest(&mut self) {
        let (Some(control), Some(guest)) = (&self.control, &self.drag.guest) else {
            return;
        };
        let peer = guest.peer;
        if control.in_leg_session(peer) != Some(guest.session) {
            self.leave_picture();
            self.drag.guest = None;
            return;
        }
        let known = guest.clip.clone();
        let known = known.and_then(|clip| Some((about(&clip)?, clip)));
        let Some((what, clip)) = known.filter(|_| control.floor_holder() == Some(peer)) else {
            return;
        };
        let at = control.in_leg_pos(peer);
        let (into, was) = (at.and_then(|at| self.picture_at(at)), guest.within);
        if was.is_some() && was == into.map(|into| into.number) {
            return;
        }
        self.leave_picture();
        if let Some(guest) = &mut self.drag.guest {
            guest.within = into.map(|into| into.number);
            guest.load = counted(what).unwrap_or(guest.load);
        }
        let his = |going: &Going| going.whose == Whose::Visitor(peer);
        if let Some(into) = into {
            if self.drag.going.as_ref().is_some_and(his) {
                self.end_drag_here();
            }
            self.bring_into(into, &clip, what);
        } else if self.drag.going.is_none() {
            self.begin_drag(Whose::Visitor(peer), &clip);
        }
        self.show_tags();
    }

    /// What a visitor's hand did, before it happens here: `None` when it is
    /// not to happen.
    pub(super) fn visitor_event(&mut self, event: InputEvent) -> Option<InputEvent> {
        let InputEvent::MouseButton {
            button,
            down: false,
            x,
            y,
        } = event
        else {
            return Some(event);
        };
        if let Some(guest) = self.drag.guest.take_if(|guest| guest.within.is_some()) {
            let number = guest.within.unwrap_or_default();
            self.drop_into(number, PxPoint { x, y }, Some(guest.peer));
            return None;
        }
        let visits = |going: &mut Going| matches!(going.whose, Whose::Visitor(_));
        if self.drag.going.take_if(visits).is_some() {
            // Whichever button they held it with: this drops the files.
            self.drag.guest = None;
            self.show_tags();
            return Some(InputEvent::MouseButton {
                button: MouseButton::Left,
                down: false,
                x,
                y,
            });
        }
        // A button that was pressed on another PC is not released here: it
        // could open a menu.
        let input = self.input.as_ref()?;
        let held = input.injector.held().buttons.contains(&button);
        held.then_some(event)
    }

    /// Every button is about to be released here, because a visitor has left
    /// or somebody else moves the cursor now. That must not drop anything.
    pub(super) fn before_release_all(&mut self) {
        let visits = |going: &Going| matches!(going.whose, Whose::Visitor(_));
        if self.drag.going.as_ref().is_some_and(visits) {
            self.end_drag_here();
        }
        self.leave_picture();
        self.visitors_put_down();
    }

    /// The list of a peer's dragged files came, or not.
    pub(super) fn on_dragged_files_listed(
        &mut self,
        peer: DeviceId,
        id: u64,
        result: Result<Manifest, TransferEnd>,
    ) {
        let asked_for = |load: &&mut Load| {
            let same = matches!(load.what, Carried::Files { copy, .. } if copy == id);
            load.from == Some(peer) && same && load.clip.is_none()
        };
        let load = self.drag.load.as_mut().filter(asked_for).is_some();
        let brought = |guest: &&mut Guest| (guest.peer, guest.copy) == (peer, id);
        let guest = self.drag.guest.as_mut().filter(brought).is_some();
        let into_window = |it: &&mut window::Brought| (it.peer, it.copy) == (peer, id);
        let into_window = self.drag.brought.as_mut().filter(into_window).is_some();
        if !load && !guest && !into_window {
            return;
        }
        let files = result.ok();
        let files = files.and_then(|list| self.incoming_files(peer, id, list));
        let clip = files.map(|files| Arc::new(Clip::of_files(id, Some(peer), files)));
        if clip.is_none() {
            tracing::warn!(peer = %peer.short_hex(), "dragged files did not arrive");
        }
        if load {
            match (&clip, &mut self.drag.load) {
                (Some(clip), Some(load)) => load.clip = Some(Arc::clone(clip)),
                _ => self.drag.load = None,
            }
        }
        if guest {
            match (&clip, &mut self.drag.guest) {
                (Some(clip), Some(guest)) => guest.clip = Some(Arc::clone(clip)),
                _ => self.drag.guest = None,
            }
        }
        if into_window {
            match (clip, &mut self.drag.brought) {
                (Some(clip), Some(brought)) => brought.clip = Some(clip),
                _ => self.drag.brought = None,
            }
            self.act_in_window();
        }
        self.drag_tick();
    }

    /// Dragged files have been looked through here, or cannot be offered.
    pub(super) fn on_dragged_files_found(&mut self, id: u64, offered: bool) {
        let mut answers = Vec::new();
        for offer in &mut self.drag.offers {
            if offer.clip.id == id
                && let Some(answer) = offer.answer.take()
            {
                let what = about(&offer.clip).unwrap_or(Carried::Other);
                answers.push((offer.peer, answer, what));
            }
        }
        for (peer, answer, what) in answers {
            self.answer(peer, answer, what);
        }
        if !offered {
            self.drag.offers.retain(|offer| offer.clip.id != id);
            let same = |clip: &Option<Arc<Clip>>| clip.as_ref().is_some_and(|clip| clip.id == id);
            self.drag.load.take_if(|load| same(&load.clip));
            self.drag.guest.take_if(|guest| same(&guest.clip));
        }
        self.drag_tick();
    }

    /// Dragged files are on this PC now.
    pub(super) fn on_dragged_files_fetched(&self, id: u64, files: &[PathBuf]) {
        let going = self.drag.going.as_ref().filter(|going| going.clip.id == id);
        let drags = self.input.as_ref().and_then(|input| input.drags.as_ref());
        if let (Some(going), Some(drags)) = (going, drags) {
            drags.fetched(going.number, files.to_vec());
        }
    }

    /// Lets `peer` fetch the files of `clip`. With `answer` it is told of them
    /// once they have been looked through.
    fn offer_dragged(&mut self, clip: &Arc<Clip>, peer: DeviceId, answer: Option<Answer>) {
        let until = self.clock.now_ms() + OFFER_MS;
        let offers = &mut self.drag.offers;
        offers.retain(|offer| offer.peer != peer || offer.clip.id != clip.id);
        offers.push(DragOffer {
            peer,
            clip: Arc::clone(clip),
            until,
            answer,
        });
    }

    /// Takes back what nobody needs any more, or may have any more.
    fn drop_drag_offers(&mut self, now: u64) {
        let mut offers = std::mem::take(&mut self.drag.offers);
        let load = self.drag.load.as_ref().and_then(|load| load.clip.as_ref());
        offers.retain_mut(|offer| {
            let list = offer.clip.files.as_ref().and_then(ClipFiles::list);
            let carried = load.is_some_and(|clip| clip.id == offer.clip.id);
            if carried || list.is_none_or(|list| self.files.is_sending(&list)) {
                offer.until = now + OFFER_MS;
            }
            now < offer.until && self.keeps_offering_files_to(offer.peer)
        });
        self.drag.offers = offers;
    }
}

/// What the tags beside the cursors here say.
impl Engine {
    /// Visitors' cursors have moved, come or gone.
    pub(super) fn set_visitors(&mut self, guests: Vec<GuestSprite>) {
        self.drag.guests = guests;
        self.show_tags();
    }

    /// Our own user's cursor has moved on this PC. Its tag goes with it.
    pub(super) fn own_cursor_moved(&mut self) {
        self.own_drag_moved();
        if self.own_load().is_some() {
            self.show_tags();
        }
    }

    /// Tells `person` for a moment why their cursor here carries nothing.
    pub(super) fn hint(&mut self, person: Option<DeviceId>, why: CursorLoad) {
        let until = self.clock.now_ms() + HINT_MS;
        self.drag.hint = Some((person, why, until));
        self.show_tags();
    }

    /// What our own user's cursor carries on this PC.
    fn own_load(&self) -> Option<CursorLoad> {
        let here = |load: &&Load| matches!(load.place, Place::Here | Place::In(_));
        let load = self.drag.load.as_ref().filter(here);
        let load = load.and_then(|load| counted(load.what));
        load.or_else(|| self.hinted(None))
    }

    fn hinted(&self, person: Option<DeviceId>) -> Option<CursorLoad> {
        let hint = self.drag.hint.filter(|(who, ..)| *who == person);
        hint.map(|(_, why, _)| why)
    }

    /// Draws every cursor's tag as it should be, if it is not.
    fn show_tags(&mut self) {
        let now = self.clock.now_ms();
        self.drag.hint = self.drag.hint.filter(|(.., until)| now < *until);
        let mut tags = self.drag.guests.clone();
        for tag in &mut tags {
            let peer = proto_device(tag.device);
            let guest = self.drag.guest.as_ref().filter(|guest| guest.peer == peer);
            tag.load = guest
                .map(|guest| guest.load)
                .or_else(|| self.hinted(Some(peer)));
        }
        let me = self.identity.as_ref().map(|identity| identity.device_id());
        let at_home = self.control_phase() == ControlPhase::Local && !self.floor_is_taken();
        if let (Some(me), Some(load), true) = (me, self.own_load(), at_home) {
            let device = layout_device(me);
            tags.push(GuestSprite {
                name: String::new(),
                load: Some(load),
                color: guest_color(&device),
                x: self.cursor_pos.x,
                y: self.cursor_pos.y,
                floor: true,
                device,
            });
        }
        if let Some(input) = self.input.as_mut().filter(|_| tags != self.drag.tags) {
            input.overlay.set_guests(tags.clone());
            self.drag.tags = tags;
        }
    }
}

/// What a tag says of files that are carried.
fn counted(what: Carried) -> Option<CursorLoad> {
    let Carried::Files { files, bytes, .. } = what else {
        return None;
    };
    let files = files.into();
    Some(CursorLoad::Files { files, bytes })
}

/// What it says when something was dragged but does not come along.
fn why_not(what: Carried) -> Option<CursorLoad> {
    match what {
        Carried::Other => Some(CursorLoad::NotFiles),
        Carried::Refused => Some(CursorLoad::NotShared),
        Carried::Nothing
        | Carried::Files { .. }
        | Carried::Window { .. }
        | Carried::Handed { .. }
        | Carried::Home { .. } => None,
    }
}
