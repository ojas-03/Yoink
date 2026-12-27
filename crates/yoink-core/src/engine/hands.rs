//! Using a window of this PC from the one that shows it (phase 6).
//!
//! What is done over there is done here again, with the one mouse and the one
//! keyboard that Windows has. So it follows the rules for visiting cursors (ADR
//! 0011): this PC's own user comes first, then visitors, then whoever uses a
//! window from afar. And all of it goes into that window. If something else
//! lies there, a click or a key brings the window to the front first; if that
//! does not work, nothing is clicked at all.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use yoink_layout::PxPoint;
use yoink_platform::{
    CursorShape, Hitch, InputError, InputEvent, MouseButton, WindowCatalog, WindowFrame, WindowId,
};
use yoink_proto::{DeviceId, WindowAccess, WindowInput, WindowMessage, WindowUser};

use super::Engine;
use super::net::NetEvent;
use super::windows::{WindowsEvent, wire_shape};
use crate::control::{ControlPhase, HANDOFF_IDLE_MS, button_from_code};

/// This PC's own user is done with the mouse after so long without a move. Less
/// than for a visiting cursor: whoever sends a window from here goes on over
/// there at once. While typing it is as long as there, or the next word would
/// go to the wrong window.
const MOUSE_IDLE_MS: u64 = 1_000;
/// Who holds something down has to say so again and again, or it is let go.
const LEASE_MS: u64 = 2_000;
/// A window needs a moment to come to the front. How often that is looked at,
/// and when it is given up.
const TRY_AGAIN: Duration = Duration::from_millis(10);
const TRIES: u32 = 50;
/// How often the look of the cursor is compared, for how long after something
/// was done. Later the control tick does it, four times a second.
const LOOK_AGAIN: Duration = Duration::from_millis(40);
const BUSY_MS: u64 = 1_000;
/// A key that no program knows.
const NO_KEY: u16 = 0xE8;
/// Alt, on its own and as the left or the right one.
const ALT: [u16; 3] = [0x12, 0xA4, 0xA5];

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
    /// What waits until the window can be reached, and how often it was not.
    waiting: VecDeque<InputEvent>,
    tries: u32,
    /// Where the mouse is in the picture.
    at: PxPoint,
    /// What is held down.
    buttons: Vec<MouseButton>,
    keys: Vec<(u16, u16, bool)>,
    /// Where the window was when the first button went down. It may move with
    /// the mouse from then on.
    frame: Option<WindowFrame>,
    /// The hidden cursor of this PC came out for it.
    cursor_out: bool,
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
            waiting: VecDeque::new(),
            tries: 0,
            at: PxPoint::default(),
            buttons: Vec::new(),
            keys: Vec::new(),
            frame: None,
            cursor_out: false,
            shape: CursorShape::default(),
        }
    }

    fn holds(&self) -> bool {
        !self.buttons.is_empty() || !self.keys.is_empty()
    }

    /// Of several moves in a row only the last one matters.
    fn wait_with(&mut self, event: InputEvent) {
        let is_move = |e: &InputEvent| matches!(e, InputEvent::MouseMove { .. });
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
                let place = self.place(windows);
                place.map_or(Next::Skip, |PxPoint { x, y }| {
                    Next::Do(vec![InputEvent::MouseMove { x, y }])
                })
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
            InputEvent::Wheel { .. } => self.place(windows).map_or(Next::Wait, |at| {
                let PxPoint { x, y } = at;
                Next::Do(vec![InputEvent::MouseMove { x, y }, event])
            }),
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
        WindowInput::Move { x, y } => InputEvent::MouseMove {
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
        WindowInput::Release | WindowInput::Still | WindowInput::Restore => return None,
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
        if self.window_access(number, peer) != WindowAccess::Free {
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
            self.let_go(true);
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
            self.set_used_there(window, true);
            self.clipboard_follow();
        }
        if let Some(using) = &mut self.hands.using {
            using.wait_with(event);
        }
        self.act_in_window();
    }

    /// Whose hands use a window of this PC from afar, if any do: those of a
    /// visitor, or with `None` its own user's.
    pub(super) fn hands_here(&self) -> Option<Option<DeviceId>> {
        let using = self.hands.using.as_ref()?;
        Some(using.visit.map(|(peer, _)| peer))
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

    /// Whether whoever has window `number` may use it now.
    fn window_access(&self, number: u64, peer: DeviceId) -> WindowAccess {
        let perms = self.settings.per_device.get(&peer.to_hex());
        let allowed = perms.is_none_or(|perms| perms.allow_control);
        if !self.settings.allow_control || !allowed || self.settings.sharing_paused {
            return WindowAccess::WatchOnly;
        }
        if self.hands.locked {
            return WindowAccess::Locked;
        }
        let now = self.clock.now_ms();
        let recent = |at: u64| now.saturating_sub(at) < HANDOFF_IDLE_MS;
        let away = matches!(self.control_phase(), ControlPhase::Remote { .. });
        let own = !away && now < self.hands.own_until_ms;
        let visitor = self.control.as_ref().and_then(|c| c.last_visit_ms());
        let other = self.hands.using.as_ref();
        let other = other.is_some_and(|u| u.number != number && u.acted && recent(u.acted_ms));
        if own || visitor.is_some_and(recent) || other {
            WindowAccess::InUse
        } else {
            WindowAccess::Free
        }
    }

    /// Does what waits, as far as the window can be reached.
    fn act_in_window(&mut self) {
        let Some(windows) = self.catalog() else {
            return;
        };
        while let Some(using) = &mut self.hands.using {
            let Some(event) = using.waiting.front().copied() else {
                break;
            };
            match using.next(event, &*windows) {
                Next::Do(events) => {
                    using.waiting.pop_front();
                    using.tries = 0;
                    self.do_in_window(events);
                }
                Next::Skip => {
                    using.waiting.pop_front();
                }
                Next::Wait if using.tries < TRIES => {
                    using.tries += 1;
                    if using.tries == 1 {
                        let spot = using.spot(&*windows);
                        // Keys get there wherever the window is.
                        let click = spot.filter(|_| !matches!(event, InputEvent::Key { .. }));
                        windows.bring_to_front(using.window, click);
                        // What hides the cursor may be what lies there.
                        self.cursor_out(spot);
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
        let now = self.clock.now_ms();
        let busy = |u: &Using| now.saturating_sub(u.acted_ms) < BUSY_MS;
        if self.hands.using.as_ref().is_some_and(busy) {
            self.wake(LOOK_AGAIN);
        }
    }

    /// If the cursor of this PC is hidden, it comes out here.
    fn cursor_out(&mut self, spot: Option<PxPoint>) {
        let hidden = self.is_cursor_hidden();
        if let (Some(using), Some(input), Some(spot)) =
            (&mut self.hands.using, &mut self.input, spot)
            && hidden
            && !using.cursor_out
        {
            using.cursor_out = true;
            if let Err(error) = input.cursor.show_at(spot) {
                tracing::warn!(%error, "the cursor could not be shown");
            }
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
            self.clipboard_actor(true);
        }
        let spot = events.iter().find_map(|event| match *event {
            InputEvent::MouseMove { x, y } | InputEvent::MouseButton { x, y, .. } => {
                Some(PxPoint { x, y })
            }
            _ => None,
        });
        self.cursor_out(spot);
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
            self.let_go(false);
        }
    }

    /// The cursor of this PC is on another one, and nobody visits this one.
    fn is_cursor_hidden(&self) -> bool {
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
            self.let_go(true);
        }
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

    /// Nobody uses a window from afar any more. Nothing stays down (I3), and
    /// the cursor goes back to where it was, unless its user has it `back`
    /// already.
    pub(super) fn let_go(&mut self, back: bool) {
        let Some(using) = self.hands.using.take() else {
            return;
        };
        if using.visit.is_some() {
            self.tell_window(using.number, WindowMessage::Visit { number: None });
        }
        self.give_back(&using, back);
        self.set_used_there(using.window, false);
        // Its own user finds his own clipboard again.
        self.clipboard_follow();
    }

    fn give_back(&mut self, using: &Using, back: bool) {
        let hidden = self.is_cursor_hidden();
        let local = matches!(self.control_phase(), ControlPhase::Local);
        let Some(input) = &mut self.input else {
            return;
        };
        if using.holds() {
            if using.keys.iter().any(|(_, vk, _)| ALT.contains(vk)) {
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
            input.injector.release_all();
        }
        if using.cursor_out && hidden {
            if let Err(error) = input.cursor.hide().and_then(|()| input.cursor.park()) {
                tracing::warn!(%error, "the cursor could not be hidden");
            }
        } else if back && local && using.acted {
            let PxPoint { x, y } = self.cursor_pos;
            let _ = input.injector.inject(&InputEvent::MouseMove { x, y });
        }
    }

    /// This PC's own user did something here: he comes first, at once.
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
        self.let_go(false);
    }

    /// This PC's own user has sent a window away. He goes on over there, and the
    /// keys he pressed for that were no typing.
    pub(super) fn hands_over(&mut self) {
        self.hands.own_until_ms = self.clock.now_ms() + MOUSE_IDLE_MS;
    }

    /// Looks at it all again after `pause`.
    fn wake(&mut self, pause: Duration) {
        if self.hands.using.is_none() || std::mem::replace(&mut self.hands.waking, true) {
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
            let rests = now.saturating_sub(using.acted_ms) >= HANDOFF_IDLE_MS;
            let idle = rests && !using.focused && !using.holds();
            if silent {
                tracing::warn!("the PC that uses a window is silent; nothing stays down");
            }
            let number = using.number;
            let peer = self.shown_window(number).map(|(peer, _)| peer);
            let access = peer.map(|peer| self.window_access(number, peer));
            // Switched off meanwhile, or a visitor has the mouse now.
            let lost = access != Some(WindowAccess::Free);
            if silent || idle || lost {
                self.let_go(access != Some(WindowAccess::InUse));
            }
        }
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
