//! Using a window of this PC from the one that shows it (phase 6).
//!
//! What is done over there is done here again, with the one mouse and the one
//! keyboard that Windows has. They are lent for that ([`super::loan`]): this PC's own
//! user comes first, then visitors, then whoever uses a window from afar. And all of
//! it goes into that window. If something else lies there, a click or a key brings
//! the window to the front first; if that does not work, nothing is clicked at all.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use yoink_layout::PxPoint;
use yoink_platform::{
    CursorShape, Hitch, InputError, InputEvent, MouseButton, Used, WindowCatalog, WindowFrame,
    WindowId,
};
use yoink_proto::{DeviceId, WindowAccess, WindowInput, WindowMessage, WindowUser};

use super::Engine;
use super::loan::Loan;
use super::net::NetEvent;
use super::windows::{WindowsEvent, wire_shape};
use crate::control::{ControlPhase, HANDOFF_IDLE_MS, button_from_code};

/// This PC's own user is somebody who is here for so long after he did something:
/// then what comes to the front was his doing.
const MOUSE_IDLE_MS: u64 = 1_000;
/// When something has waited for him this long, that is said.
const WAITS_MS: u64 = 2_000;
/// Who holds something down has to say so again and again, or it is let go.
const LEASE_MS: u64 = 2_000;
/// A window needs a moment to come to the front. How often that is looked at,
/// and when it is given up.
const TRY_AGAIN: Duration = Duration::from_millis(10);
const TRIES: u32 = 50;
/// The same for the mouse, which a window gets a moment after it is lent.
const TRIES_FOR_MOUSE: u32 = 8;
/// How often the look of the cursor is compared, for how long after something
/// was done. Later the control tick does it, four times a second.
const LOOK_AGAIN: Duration = Duration::from_millis(40);
const BUSY_MS: u64 = 1_000;
/// A key that no program knows.
const NO_KEY: u16 = 0xE8;
/// Alt, on its own and as the left or the right one.
pub(super) const ALT: [u16; 3] = [0x12, 0xA4, 0xA5];
/// Those that change what other keys do: Shift, Ctrl, Alt, and the Windows key.
pub(super) const CHANGERS: [u16; 11] = [
    0x10, 0x11, 0x12, 0x5B, 0x5C, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5,
];

/// What a copy or a paste may begin with, beside a click: Ctrl, the Windows key, Print
/// Screen and Insert. Somebody who only writes does not take the clipboard from others.
const BEFORE_A_COPY: [u16; 7] = [0x11, 0xA2, 0xA3, 0x5B, 0x5C, 0x2C, 0x2D];

/// Whether a copy or a paste may begin with this.
pub(super) fn may_copy(event: &InputEvent) -> bool {
    match event {
        InputEvent::MouseButton { down, .. } => *down,
        InputEvent::Key { vk, down, .. } => *down && BEFORE_A_COPY.contains(vk),
        _ => false,
    }
}

/// More than this does not wait until a window has come to the front.
const MOST_WAITING: usize = 500;
/// How long it is said that a window could not be reached.
const COVERED_MS: u64 = 3_000;
/// Visits to a window count from here, those of a cursor from 1.
const FIRST_VISIT: u32 = 1 << 30;

/// The windows of this PC in the hands of others.
#[derive(Default)]
pub(super) struct Hands {
    using: Option<Using>,
    /// How many visits there were.
    visits: u32,
    /// The window that could not be reached, and until when that is said.
    covered: Option<(u64, u64)>,
    /// The screen of this PC is locked: nothing gets to a window.
    pub(super) locked: bool,
    /// Until when this PC's own user counts as busy here.
    pub(super) own_until_ms: u64,
    /// When he last moved his mouse here, and when he typed.
    pub(super) moved_ms: Option<u64>,
    pub(super) typed_ms: Option<u64>,
    /// The mouse and the keyboard are lent.
    pub(super) loan: Option<Loan>,
    /// A look at it all is on its way.
    waking: bool,
}

/// The one window that is being used.
struct Using {
    /// Its number in the list.
    number: u64,
    window: WindowId,
    by: WindowUser,
    /// The window has the focus over there. Then it is used until it has lost
    /// that, or until somebody else comes, however long nothing happens.
    focused: bool,
    /// The user of the other PC is here like a visitor: from there, and with
    /// this number.
    visit: Option<(DeviceId, u32)>,
    heard_ms: u64,
    acted_ms: u64,
    /// Something of it has happened here already.
    acted: bool,
    /// It has the keyboard, and for that this PC's own user is a guest.
    acting: bool,
    /// This PC's own user has done something since that a copy or a paste may begin
    /// with. The clipboard here is his until the window is used again.
    own_clipboard: bool,
    /// The mouse has not been there since it was lent.
    fresh: bool,
    /// Since when something waits for this PC's own user.
    blocked_ms: Option<u64>,
    /// What waits until the window can be reached, and how often it was not.
    waiting: VecDeque<InputEvent>,
    tries: u32,
    /// Where the mouse is in the picture.
    at: PxPoint,
    /// It is beside that, and this is the nearest place. What goes up then was not let
    /// go of in the window.
    beside: bool,
    /// What is held down.
    buttons: Vec<MouseButton>,
    keys: Vec<(u16, u16, bool)>,
    /// What had to be let go of for this PC's own user, though it is still held over
    /// there. It is down again as soon as something else is done.
    interrupted: Vec<(u16, u16, bool)>,
    /// Where the window was when the first button went down. It may move with
    /// the mouse from then on.
    frame: Option<WindowFrame>,
    shape: CursorShape,
}

/// What can be done about the next event.
enum Next {
    /// This.
    Do(Vec<InputEvent>),
    /// Nothing.
    Skip,
    /// The window has to come to the front first.
    Wait,
    /// The mouse gets there in a moment.
    Soon,
}

impl Hands {
    /// Whether this window has the mouse or the keyboard.
    pub(super) fn acts_in(&self, window: WindowId) -> bool {
        let using = self.using.as_ref();
        using.is_some_and(|using| using.acting && using.window == window)
    }

    /// This PC's own user has copied something: that stays on the clipboard here.
    pub(super) fn own_copied(&mut self) {
        if let Some(using) = &mut self.using {
            using.own_clipboard = true;
        }
    }

    /// Whether whoever uses a window holds a button there.
    pub(super) fn holds_button(&self) -> bool {
        let using = self.using.as_ref();
        using.is_some_and(|using| !using.buttons.is_empty())
    }
}

impl Using {
    fn new(number: u64, window: WindowId, by: WindowUser, now: u64) -> Self {
        Self {
            number,
            window,
            by,
            focused: false,
            visit: None,
            heard_ms: now,
            acted_ms: now,
            acted: false,
            acting: false,
            own_clipboard: false,
            fresh: false,
            blocked_ms: None,
            waiting: VecDeque::new(),
            tries: 0,
            at: PxPoint::default(),
            beside: false,
            buttons: Vec::new(),
            keys: Vec::new(),
            interrupted: Vec::new(),
            frame: None,
            shape: CursorShape::default(),
        }
    }

    fn holds(&self) -> bool {
        !self.buttons.is_empty() || !self.keys.is_empty()
    }

    /// Of several moves in a row only the last one matters.
    fn wait_with(&mut self, event: InputEvent) {
        let is_move = |e: &InputEvent| matches!(e, InputEvent::MouseMove { .. });
        if let InputEvent::Key {
            scan_code,
            vk,
            extended,
            down: false,
        } = event
        {
            // Then it is up already.
            let key = (scan_code, vk, extended);
            let known = self.interrupted.len();
            self.interrupted.retain(|held| *held != key);
            if self.interrupted.len() < known {
                return;
            }
        }
        if !is_move(&event) {
            let down = true;
            let keys = self.interrupted.drain(..);
            let again = keys.map(|(scan_code, vk, extended)| InputEvent::Key {
                scan_code,
                vk,
                extended,
                down,
            });
            self.waiting.extend(again);
        }
        if is_move(&event) && self.waiting.back().is_some_and(is_move) {
            self.waiting.pop_back();
        }
        if self.waiting.len() < MOST_WAITING {
            self.waiting.push_back(event);
        }
    }

    /// The place on the screen that belongs to `self.at`.
    fn spot(&self, windows: &dyn WindowCatalog) -> Option<PxPoint> {
        let frame = self.frame.or_else(|| windows.frame(self.window))?;
        Some(PxPoint {
            x: frame.corner.x + self.at.x.clamp(0, (frame.width - 1).max(0)),
            y: frame.corner.y + self.at.y.clamp(0, (frame.height - 1).max(0)),
        })
    }

    /// The same, if the mouse reaches the window there.
    fn place(&self, windows: &dyn WindowCatalog) -> Option<PxPoint> {
        let reached = |spot| self.frame.is_some() || windows.mouse_reaches(self.window, spot);
        self.spot(windows).filter(|spot| reached(*spot))
    }

    fn next(&mut self, event: InputEvent, windows: &dyn WindowCatalog) -> Next {
        match event {
            InputEvent::MouseMove { x, y } => {
                self.at = PxPoint { x, y };
                match self.place(windows) {
                    Some(PxPoint { x, y }) => Next::Do(vec![InputEvent::MouseMove { x, y }]),
                    None if self.fresh => Next::Soon,
                    None => Next::Skip,
                }
            }
            InputEvent::MouseButton { button, down, x, y } => {
                self.at = PxPoint { x, y };
                let known = self.buttons.contains(&button);
                if !down && !known {
                    return Next::Skip;
                }
                let Some(PxPoint { x, y }) = self.place(windows) else {
                    return Next::Wait;
                };
                self.buttons.retain(|held| *held != button);
                if down {
                    self.buttons.push(button);
                }
                self.frame = if self.buttons.is_empty() {
                    None
                } else {
                    self.frame.or_else(|| windows.frame(self.window))
                };
                Next::Do(vec![InputEvent::MouseButton { button, down, x, y }])
            }
            InputEvent::Wheel { .. } => match self.place(windows) {
                None => Next::Wait,
                Some(at) if !windows.wheel_reaches(self.window, at) => Next::Soon,
                Some(PxPoint { x, y }) => Next::Do(vec![InputEvent::MouseMove { x, y }, event]),
            },
            InputEvent::Key {
                scan_code,
                vk,
                extended,
                down,
            } => {
                let key = (scan_code, vk, extended);
                let known = self.keys.contains(&key);
                if !down && !known {
                    return Next::Skip;
                }
                if down && !windows.keys_reach(self.window) {
                    return Next::Wait;
                }
                self.keys.retain(|held| *held != key);
                if down {
                    self.keys.push(key);
                }
                Next::Do(vec![event])
            }
            InputEvent::MouseDelta { .. } => Next::Skip,
        }
    }
}

/// What was done over there, as it is done here. `None` for what is no event.
fn event_of(input: WindowInput) -> Option<InputEvent> {
    Some(match input {
        WindowInput::Move { x, y } | WindowInput::Beside { x, y } => InputEvent::MouseMove {
            x: x.into(),
            y: y.into(),
        },
        WindowInput::Button { button, down, x, y } => InputEvent::MouseButton {
            button: button_from_code(button)?,
            down,
            x: x.into(),
            y: y.into(),
        },
        WindowInput::Wheel { dx, dy } => InputEvent::Wheel {
            dx: dx.into(),
            dy: dy.into(),
        },
        WindowInput::Key {
            scan_code,
            vk,
            extended,
            down,
        } => InputEvent::Key {
            scan_code,
            vk,
            extended,
            down,
        },
        WindowInput::Release
        | WindowInput::Still
        | WindowInput::Restore
        | WindowInput::Size { .. } => return None,
    })
}

impl Engine {
    /// The other PC tells what was done in window `number` over there.
    pub(super) fn on_window_input(
        &mut self,
        number: u64,
        (by, focused): (WindowUser, bool),
        input: WindowInput,
    ) {
        let Some((peer, window)) = self.shown_window(number) else {
            return;
        };
        let now = self.clock.now_ms();
        if let Some(using) = self.hands.using.as_mut().filter(|u| u.number == number) {
            (using.heard_ms, using.focused) = (now, focused);
        }
        if input == WindowInput::Release {
            return self.let_go_of(number);
        }
        if let WindowInput::Size {
            width,
            height,
            whole,
        } = input
        {
            return self.resize_window(number, (width, height), whole);
        }
        if self.may_use(number, peer) != WindowAccess::Free {
            return;
        }
        if input == WindowInput::Restore
            && let Some(windows) = self.catalog()
        {
            windows.bring_to_front(window, None);
        }
        let Some(event) = event_of(input) else {
            return;
        };
        let same = |u: &Using| u.number == number && u.by == by;
        if !self.hands.using.as_ref().is_some_and(same) {
            self.let_go();
            let mut using = Using::new(number, window, by, now);
            using.focused = focused;
            if by == WindowUser::Mine {
                self.hands.visits += 1;
                let visit = FIRST_VISIT + self.hands.visits;
                using.visit = Some((peer, visit));
                let msg = WindowMessage::Visit {
                    number: Some(visit),
                };
                self.tell_window(number, msg);
            }
            self.hands.using = Some(using);
        }
        if let Some(using) = &mut self.hands.using {
            match input {
                WindowInput::Beside { .. } => using.beside = true,
                WindowInput::Move { .. } | WindowInput::Button { down: true, .. } => {
                    using.beside = false;
                }
                _ => {}
            }
            using.wait_with(event);
        }
        self.act_in_window();
    }

    /// Whose hands use a window of this PC from afar, if any do: those of a
    /// visitor, or with `None` its own user's.
    pub(super) fn hands_here(&self) -> Option<Option<DeviceId>> {
        let using = self.hands.using.as_ref().filter(|using| using.acting)?;
        let visit = using.visit.filter(|_| !using.own_clipboard);
        Some(visit.map(|(peer, _)| peer))
    }

    /// This PC's own user may be about to copy or paste: then he finds his own clipboard here, whoever uses a window from afar.
    pub(super) fn own_clipboard_here(&mut self) {
        if let Some(using) = &mut self.hands.using
            && using.acting
            && !std::mem::replace(&mut using.own_clipboard, true)
        {
            self.clipboard_follow();
        }
    }

    /// That visitor and the number of the visit.
    pub(super) fn visit_here(&self) -> Option<(DeviceId, u32)> {
        self.hands.using.as_ref()?.visit
    }

    pub(super) fn catalog(&self) -> Option<Arc<dyn WindowCatalog>> {
        self.input.as_ref()?.windows.clone()
    }

    /// Whether another PC shows something that Windows only draws with the
    /// screen on. A locked one draws nothing anyway.
    pub(super) fn needs_screen(&self) -> bool {
        !self.hands.locked && !self.windows_shown_there().is_empty()
    }

    /// Whether whoever has window `number` can use it now.
    fn window_access(&self, number: u64, peer: DeviceId) -> WindowAccess {
        let now = self.clock.now_ms();
        let using = self.hands.using.as_ref().filter(|u| u.number == number);
        let waits = using.and_then(|using| using.blocked_ms);
        let long = waits.is_some_and(|since| now.saturating_sub(since) >= WAITS_MS);
        match self.may_use(number, peer) {
            WindowAccess::Free if long => WindowAccess::InUse,
            access => access,
        }
    }

    /// The same, however busy this PC's own user is: for him things only wait.
    fn may_use(&self, number: u64, peer: DeviceId) -> WindowAccess {
        if !self.lets_use(peer) {
            return WindowAccess::WatchOnly;
        }
        if self.hands.locked {
            return WindowAccess::Locked;
        }
        let now = self.clock.now_ms();
        let recent = |at: u64| now.saturating_sub(at) < HANDOFF_IDLE_MS;
        let visitor = self.control.as_ref().and_then(|c| c.last_visit_ms());
        // Whoever goes from one window to the next one here is the same.
        let elsewhere = |number| self.shown_window(number).is_none_or(|(on, _)| on != peer);
        let other = self.hands.using.as_ref();
        let other = other.is_some_and(|u| {
            u.number != number && u.acted && recent(u.acted_ms) && elsewhere(u.number)
        });
        if visitor.is_some_and(recent) || other {
            WindowAccess::InUse
        } else {
            WindowAccess::Free
        }
    }

    /// Whether the user lets `peer` do anything in windows of this PC.
    pub(super) fn lets_use(&self, peer: DeviceId) -> bool {
        let perms = self.settings.per_device.get(&peer.to_hex());
        let allowed = perms.is_none_or(|perms| perms.allow_control);
        self.lets_in() && allowed && !self.settings.sharing_paused
    }

    /// Does what waits, as far as the window can be reached.
    pub(super) fn act_in_window(&mut self) {
        let Some(windows) = self.catalog() else {
            return;
        };
        let now = self.clock.now_ms();
        while let Some(using) = &self.hands.using {
            let Some(event) = using.waiting.front().copied() else {
                break;
            };
            let (number, window) = (using.number, using.window);
            let goes_up = matches!(event, InputEvent::MouseButton { down: false, .. });
            if goes_up && self.brings_into(number) {
                // That drops something which is not dragged here yet.
                break;
            }
            if self.own_comes_first(&event, !using.buttons.is_empty()) {
                if let Some(using) = &mut self.hands.using {
                    match event {
                        // Something comes after it, and happens there.
                        InputEvent::MouseMove { x, y } if using.waiting.len() > 1 => {
                            using.at = PxPoint { x, y };
                            using.waiting.pop_front();
                            continue;
                        }
                        InputEvent::MouseMove { .. } => {}
                        _ => {
                            using.blocked_ms.get_or_insert(now);
                        }
                    }
                }
                self.wake(TRY_AGAIN);
                break;
            }
            let new = !self.is_mouse_lent();
            let ready = self.lend_mouse(window);
            self.start_acting(new);
            if !ready {
                return self.wake(TRY_AGAIN);
            }
            if goes_up && self.is_beside() {
                self.spoil_drag();
            }
            let Some(using) = &mut self.hands.using else {
                break;
            };
            using.blocked_ms = None;
            match using.next(event, &*windows) {
                Next::Do(events) => {
                    using.waiting.pop_front();
                    (using.tries, using.fresh) = (0, false);
                    self.do_in_window(events);
                    if goes_up {
                        self.dropped_in_window(number);
                    }
                }
                Next::Soon if using.tries < TRIES_FOR_MOUSE => {
                    using.tries += 1;
                    return self.wake(TRY_AGAIN);
                }
                Next::Skip | Next::Soon => {
                    using.waiting.pop_front();
                    (using.tries, using.fresh) = (0, false);
                }
                Next::Wait if using.tries < TRIES => {
                    using.tries += 1;
                    if using.tries == 1 {
                        let spot = using.spot(&*windows);
                        // Keys get there wherever the window is.
                        let click = spot.filter(|_| !matches!(event, InputEvent::Key { .. }));
                        windows.bring_to_front(using.window, click);
                    }
                    return self.wake(TRY_AGAIN);
                }
                Next::Wait => {
                    tracing::info!("a window does not come to the front, so it is not used");
                    using.waiting.clear();
                    using.tries = 0;
                    let until = self.clock.now_ms() + COVERED_MS;
                    self.hands.covered = Some((using.number, until));
                }
            }
        }
        self.drag_in();
        self.drag_out();
        // In the gaps between what our own user does.
        if self.is_mouse_lent() && self.is_own_mouse_busy() && !self.hands.holds_button() {
            self.mouse_home();
        }
        let busy = |u: &Using| now.saturating_sub(u.acted_ms) < BUSY_MS;
        if self.hands.using.as_ref().is_some_and(busy) {
            self.wake(LOOK_AGAIN);
        }
    }

    /// Whether whoever uses a window has gone beside it, with something in his hand.
    fn is_beside(&self) -> bool {
        let using = self.hands.using.as_ref();
        using.is_some_and(|using| using.beside && !using.buttons.is_empty())
    }

    /// Where whoever uses a window has the cursor of this PC.
    pub(super) fn place_in_window(&self) -> Option<PxPoint> {
        let windows = self.catalog()?;
        self.hands.using.as_ref()?.spot(&*windows)
    }

    /// What is dragged in the window goes along with whoever uses it when he is beside
    /// it. A program may begin with that a moment later.
    fn drag_out(&mut self) {
        let using = self.hands.using.as_ref().filter(|u| u.waiting.is_empty());
        let about = using.map(|using| (using.number, using.by));
        let Some((number, by)) = about.filter(|_| self.is_beside()) else {
            return;
        };
        if self.drags_in_window(number) || !self.drag_leaves_window(number, by) {
            return self.wake(LOOK_AGAIN);
        }
        self.nothing_dragged_in_window();
    }

    /// The button is up, whoever let go of it.
    fn nothing_dragged_in_window(&mut self) {
        if let Some(using) = &mut self.hands.using {
            (using.buttons, using.frame) = (Vec::new(), None);
        }
    }

    /// The drag that Yoink had begun there is over, so the mouse gets there again.
    pub(super) fn drag_there_is_over(&mut self) {
        self.nothing_dragged_in_window();
        let window = self.hands.using.as_ref().map(|using| using.window);
        if let Some(window) = window.filter(|_| self.is_mouse_lent()) {
            self.set_used_there(window, Used::All);
        }
    }

    /// What was brought into the window is dragged on there, as soon as the cursor is
    /// at its place.
    fn drag_in(&mut self) {
        let using = self.hands.using.as_ref();
        let Some((number, window)) = using.map(|using| (using.number, using.window)) else {
            return;
        };
        let Some(clip) = self.to_begin_in(number) else {
            return;
        };
        let (button, down) = (MouseButton::Left, true);
        let press = InputEvent::MouseButton {
            button,
            down,
            x: 0,
            y: 0,
        };
        if self.own_comes_first(&press, false) {
            return self.wake(TRY_AGAIN);
        }
        let new = !self.is_mouse_lent();
        let ready = self.lend_mouse(window);
        self.start_acting(new);
        let (Some(windows), true) = (self.catalog(), ready) else {
            return self.wake(TRY_AGAIN);
        };
        let using = self.hands.using.as_ref();
        let Some(PxPoint { x, y }) = using.and_then(|using| using.place(&*windows)) else {
            let spot = using.and_then(|using| using.spot(&*windows));
            if self.raises_for_drag() {
                windows.bring_to_front(window, spot);
            }
            return self.wake(TRY_AGAIN);
        };
        self.do_in_window(vec![InputEvent::MouseMove { x, y }]);
        // Yoink presses the button for it now. That is not for the window.
        self.set_used_there(window, Used::Keys);
        self.begin_in_window(number, &clip);
    }

    /// Its drag has begun, and Yoink holds the button down for it.
    pub(super) fn on_begun_in_window(&mut self, number: u64) {
        let windows = self.catalog();
        let using = self.hands.using.as_mut().filter(|u| u.number == number);
        let (Some(using), Some(windows)) = (using, windows) else {
            return self.end_drag_in_window();
        };
        using.buttons = vec![MouseButton::Left];
        using.frame = windows.frame(using.window);
        let (window, at) = (using.window, using.spot(&*windows));
        self.set_used_there(window, Used::All);
        // The hand has gone on meanwhile.
        if let Some(PxPoint { x, y }) = at {
            self.do_in_window(vec![InputEvent::MouseMove { x, y }]);
        }
        self.act_in_window();
    }

    /// The window gets the mouse, which is `new` there, and the keyboard.
    fn start_acting(&mut self, new: bool) {
        let Some(using) = &mut self.hands.using else {
            return;
        };
        using.fresh |= new;
        if !std::mem::replace(&mut using.acting, true) {
            self.clipboard_follow();
        }
    }

    fn do_in_window(&mut self, events: Vec<InputEvent>) {
        let now = self.clock.now_ms();
        let presses = |e: &InputEvent| {
            matches!(
                e,
                InputEvent::MouseButton { down: true, .. } | InputEvent::Key { down: true, .. }
            )
        };
        if events.iter().any(presses) {
            if let Some(using) = &mut self.hands.using
                && std::mem::take(&mut using.own_clipboard)
            {
                self.clipboard_follow();
            }
            self.clipboard_actor(true);
        }
        let (Some(using), Some(input)) = (&mut self.hands.using, &mut self.input) else {
            return;
        };
        (using.acted_ms, using.acted) = (now, true);
        let mut blocked = false;
        for event in events {
            match input.injector.inject(&event) {
                Ok(()) => {}
                Err(InputError::Blocked) => blocked = true,
                Err(error) => tracing::warn!(%error, "input for a window failed"),
            }
        }
        if blocked {
            // The lock screen, or Windows asks for an administrator.
            self.let_go();
        }
    }

    /// The cursor of this PC is on another one, and nobody visits this one.
    pub(super) fn is_cursor_hidden(&self) -> bool {
        let visited = self
            .control
            .as_ref()
            .is_some_and(|c| c.controlled_count() > 0);
        matches!(self.control_phase(), ControlPhase::Remote { .. }) && !visited
    }
}

impl Engine {
    /// Window `number` is not used any more.
    pub(super) fn let_go_of(&mut self, number: u64) {
        if self
            .hands
            .using
            .as_ref()
            .is_some_and(|u| u.number == number)
        {
            self.let_go();
        }
        self.forget_brought_into(number);
    }

    /// Whoever uses this window from afar has taken it by its own title bar. Nobody
    /// sees where it is here, so what moves is the window that shows it over there.
    pub(super) fn moved_by_its_bar(&mut self, window: WindowId) {
        let held = |u: &&Using| u.window == window && u.buttons.contains(&MouseButton::Left);
        let number = self.hands.using.as_ref().filter(held).map(|u| u.number);
        let peer = number.and_then(|number| self.shown_window(number));
        let (Some(number), Some((peer, _))) = (number, peer) else {
            return;
        };
        if !self.can_pull(peer) {
            return;
        }
        if let Some(windows) = self.catalog() {
            windows.stop_moving();
        }
        if let (Some(using), Some(input)) = (&mut self.hands.using, &mut self.input) {
            using.buttons.retain(|button| *button != MouseButton::Left);
            let corner = using.frame.map(|frame| frame.corner).unwrap_or_default();
            let (x, y) = (corner.x + using.at.x, corner.y + using.at.y);
            let (button, down) = (MouseButton::Left, false);
            let event = InputEvent::MouseButton { button, down, x, y };
            let _ = input.injector.inject(&event);
        }
        self.tell_window(number, WindowMessage::Pulled);
    }

    /// Whoever uses this window has pressed its own button for minimising it. Here nobody
    /// would notice, so its picture is minimised over there.
    pub(super) fn minimized_from_afar(&self, window: WindowId) {
        let using = self.hands.using.as_ref().filter(|u| u.window == window);
        let shown = using.and_then(|using| Some((using.number, self.shown_window(using.number)?)));
        if let Some((number, (peer, _))) = shown
            && self.can_pull(peer)
        {
            self.tell_window(number, WindowMessage::Minimize);
        }
    }

    /// Nobody uses a window from afar any more, and the mouse and the keyboard are
    /// this PC's own user's again.
    pub(super) fn let_go(&mut self) {
        self.stop_acting();
        self.forget_brought();
        if let Some(using) = self.hands.using.take()
            && using.visit.is_some()
        {
            self.tell_window(using.number, WindowMessage::Visit { number: None });
            self.clipboard_follow();
        }
        self.mouse_home();
    }

    /// Whoever uses a window has let go of everything there: nothing stays down (I3),
    /// and the keyboard goes back. What he does next gets it all again.
    pub(super) fn stop_acting(&mut self) {
        // Nobody has let go of what is dragged there, so it is not dropped.
        self.end_drag_in_window();
        if self.hands.holds_button() {
            self.spoil_drag();
        }
        let Some(using) = self.hands.using.as_mut().filter(|using| using.acting) else {
            return;
        };
        (using.acting, using.frame) = (false, None);
        using.buttons.clear();
        let keys = std::mem::take(&mut using.keys);
        let changers = keys.iter().filter(|(_, vk, _)| CHANGERS.contains(vk));
        using.interrupted.extend(changers);
        let window = using.window;
        if let Some(input) = &mut self.input {
            if keys.iter().any(|(_, vk, _)| ALT.contains(vk)) {
                // Alt on its own would open the menu of the window.
                for down in [true, false] {
                    let _ = input.injector.inject(&InputEvent::Key {
                        scan_code: 0,
                        vk: NO_KEY,
                        extended: false,
                        down,
                    });
                }
            }
            let held = input.injector.held();
            if !held.keys.is_empty() || !held.buttons.is_empty() {
                input.injector.release_all();
            }
        }
        self.set_used_there(window, Used::No);
        // Its own user finds his own clipboard again.
        self.clipboard_follow();
    }

    /// This PC's own user did something here.
    pub(super) fn own_input_here(&mut self, typing: bool) {
        if matches!(self.control_phase(), ControlPhase::Remote { .. }) {
            return;
        }
        let pause = if typing {
            HANDOFF_IDLE_MS
        } else {
            MOUSE_IDLE_MS
        };
        let until = self.clock.now_ms() + pause;
        self.hands.own_until_ms = self.hands.own_until_ms.max(until);
    }

    /// This PC's own user has sent a window away. He goes on over there, and the
    /// keys he pressed for that were no typing.
    pub(super) fn hands_over(&mut self) {
        self.hands.own_until_ms = self.clock.now_ms() + MOUSE_IDLE_MS;
        (self.hands.moved_ms, self.hands.typed_ms) = (None, None);
    }

    /// Looks at it all again after `pause`.
    pub(super) fn wake(&mut self, pause: Duration) {
        let nobody = self.hands.using.is_none() && self.hands.loan.is_none();
        if nobody || std::mem::replace(&mut self.hands.waking, true) {
            return;
        }
        let net = self.net_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(pause).await;
            let look = NetEvent::Windows(Box::new(WindowsEvent::LookAgain));
            let _ = net.send(look).await;
        });
    }

    /// Time for that.
    pub(super) fn look_at_hands(&mut self) {
        self.hands.waking = false;
        self.look_at_cursor();
        // It may just have been maximised.
        self.tell_scales();
        self.redo_kept();
        self.act_in_window();
    }

    fn look_at_cursor(&mut self) {
        if let Some(windows) = self.catalog()
            && let Some(using) = &mut self.hands.using
        {
            // A hidden one is left as it was: over there it is still in sight.
            if let Some(shape) = windows.cursor()
                && using.shape != shape
            {
                using.shape = shape;
                let (number, shape) = (using.number, wire_shape(shape));
                self.tell_window(number, WindowMessage::Cursor { shape });
            }
        }
    }

    /// The share of the control tick.
    pub(super) fn hands_tick(&mut self) {
        let now = self.clock.now_ms();
        if let Some(using) = &self.hands.using {
            let silent = using.holds() && now.saturating_sub(using.heard_ms) > LEASE_MS;
            let rests =
                using.waiting.is_empty() && now.saturating_sub(using.acted_ms) >= HANDOFF_IDLE_MS;
            let idle = rests && !using.focused && !using.holds();
            if silent {
                tracing::warn!("the PC that uses a window is silent; nothing stays down");
            }
            let number = using.number;
            let peer = self.shown_window(number).map(|(peer, _)| peer);
            let access = peer.map(|peer| self.may_use(number, peer));
            // Switched off meanwhile, or a visitor has the mouse now.
            let lost = access != Some(WindowAccess::Free);
            if silent || idle || lost {
                self.let_go();
            }
        }
        self.redo_kept();
        self.look_at_cursor();
        self.hands.covered = self.hands.covered.filter(|(_, until)| now < *until);
        let windows = self.catalog();
        for (number, peer) in self.windows_shown_there() {
            let covered = self.hands.covered.is_some_and(|(n, _)| n == number);
            let window = self.shown_window(number).map(|(_, window)| window);
            let hitch = windows.as_ref().zip(window);
            let hitch = hitch.and_then(|(windows, window)| windows.hitch(window));
            // What stands still matters also to those who only watch.
            let access = match (self.window_access(number, peer), hitch) {
                (WindowAccess::Locked, _) => WindowAccess::Locked,
                (_, Some(Hitch::Covered)) => WindowAccess::Covered,
                (WindowAccess::Free, _) if covered => WindowAccess::Covered,
                (WindowAccess::Free, Some(Hitch::Dialog)) => WindowAccess::Dialog,
                (access, _) => access,
            };
            self.tell_access(number, access);
        }
    }
}
