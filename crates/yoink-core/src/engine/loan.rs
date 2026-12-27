//! The mouse and the keyboard of this PC while somebody uses a window of it from afar
//! (ADR 0024).
//!
//! Windows has one of each, so they are lent. The cursor works in that window and is not
//! seen there; a picture of it stays where this PC's own user has it. What he does
//! meanwhile reaches no program. It comes here, and is done again at his own place once
//! the window has let go of everything. He always comes first, and the other one gets
//! the gaps.

use std::collections::VecDeque;
use std::time::Duration;

use yoink_layout::PxPoint;
use yoink_platform::{InputEvent, Used, WindowId};

use super::Engine;
use crate::control::ControlPhase;

/// This PC's own user is done with the mouse after so long without a move. Only what
/// lights up under the mouse of somebody else waits for that.
const MOUSE_IDLE_MS: u64 = 1_000;
/// He writes, until he has paused for so long. Nobody takes the keyboard before that.
const TYPING_MS: u64 = 400;
/// How long the window that was used may take to give the mouse and the keyboard back.
/// What waits for that longer is not done at all.
const LATE_MS: u64 = 500;
/// How often that is looked at.
const SOON: Duration = Duration::from_millis(4);

/// Who has the mouse and the keyboard, while that is not simply this PC's own user.
pub(super) struct Loan {
    /// The window they went to last.
    window: WindowId,
    /// The cursor works there. Otherwise it is at its own place.
    at_work: bool,
    /// The hooks keep what this PC's own user does. They do not have to while his hand
    /// is on another PC.
    keeps: bool,
    /// How much of that has been done again, or never will be.
    done: u64,
    /// What has not, the first one first, and since when that waits.
    kept: VecDeque<InputEvent>,
    since_ms: u64,
}

impl Engine {
    pub(super) fn is_own_hand_here(&self) -> bool {
        !matches!(self.control_phase(), ControlPhase::Remote { .. })
    }

    /// Where the cursor of this PC is to be seen; `None` while it is on another one.
    fn cursor_here(&self) -> Option<PxPoint> {
        if self.is_cursor_hidden() {
            return None;
        }
        let control = self.control.as_ref()?;
        let visitor = control.floor_holder();
        let visitor = visitor.and_then(|peer| control.in_leg_pos(peer));
        Some(visitor.unwrap_or(self.cursor_pos))
    }

    /// Whoever uses `window` gets the mouse and the keyboard. `false`: in a moment.
    pub(super) fn lend_mouse(&mut self, window: WindowId) -> bool {
        let (at, keeps) = (self.cursor_here(), self.is_own_hand_here());
        let Some(input) = &mut self.input else {
            return false;
        };
        let loan = self.hands.loan.get_or_insert_with(|| {
            if keeps {
                input.capture.lend();
            }
            Loan {
                window,
                at_work: false,
                keeps,
                done: 0,
                kept: VecDeque::new(),
                since_ms: 0,
            }
        });
        loan.window = window;
        let is_new = !std::mem::replace(&mut loan.at_work, true);
        let hidden = input.cursor.lend(at).unwrap_or_else(|error| {
            // Then it is seen there.
            tracing::warn!(%error, "the cursor cannot be hidden");
            true
        });
        if is_new {
            self.set_used_there(window, Used::All);
        }
        hidden
    }

    /// Whether the cursor works in a window that is used from afar.
    pub(super) fn is_mouse_lent(&self) -> bool {
        self.hands.loan.as_ref().is_some_and(|loan| loan.at_work)
    }

    /// The cursor is at its own place again. The keyboard stays where it is.
    pub(super) fn mouse_home(&mut self) {
        let at = self.cursor_here();
        let Some(loan) = &mut self.hands.loan else {
            return;
        };
        let window = std::mem::take(&mut loan.at_work).then_some(loan.window);
        if let Some(input) = &mut self.input
            && let Err(error) = input.cursor.take_back(at)
        {
            tracing::warn!(%error, "the cursor could not be put back");
        }
        if let Some(window) = window {
            let acts = self.hands.acts_in(window);
            self.set_used_there(window, if acts { Used::Keys } else { Used::No });
        }
        self.end_loan();
    }

    /// It is all as if nothing had been, as soon as no window from afar has the keyboard
    /// any more, and all that this PC's own user did meanwhile is done.
    pub(super) fn end_loan(&mut self) {
        let Some(loan) = &self.hands.loan else {
            return;
        };
        if loan.at_work || !loan.kept.is_empty() {
            return;
        }
        let (window, done, keeps) = (loan.window, loan.done, loan.keeps);
        if keeps && self.is_own_hand_here() {
            // The mouse gets there for a moment longer.
            let clicks = self.clicks_into(window, self.cursor_pos);
            if clicks || self.types_into(window) {
                if clicks || !self.hands.acts_in(window) {
                    self.wake(SOON);
                }
                return;
            }
        }
        let input = self.input.as_ref().filter(|_| keeps);
        // Otherwise something more is on its way, and it ends after that.
        if input.is_none_or(|input| input.capture.end_lending(done)) {
            self.hands.loan = None;
        }
    }

    /// Whether what is typed here would go into this window, though it is out of sight.
    fn types_into(&self, window: WindowId) -> bool {
        let windows = self.catalog().filter(|_| self.is_away(window));
        windows.is_some_and(|windows| windows.keys_reach(window))
    }

    /// The same for the mouse at this place.
    fn clicks_into(&self, window: WindowId, at: PxPoint) -> bool {
        let windows = self.catalog().filter(|_| self.is_away(window));
        windows.is_some_and(|windows| windows.mouse_reaches(window, at))
    }

    /// This PC's own user did something here, and whoever uses a window may have to wait
    /// for him.
    pub(super) fn note_own_input(&mut self, event: &InputEvent) {
        if !self.is_own_hand_here() {
            return;
        }
        let now = Some(self.clock.now_ms());
        match event {
            InputEvent::Key { down: true, .. } => self.hands.typed_ms = now,
            InputEvent::Key { .. } => {}
            _ => self.hands.moved_ms = now,
        }
    }

    /// Whether the next thing that is done from afar has to wait for this PC's own user.
    pub(super) fn own_comes_first(&self, event: &InputEvent, holds: bool) -> bool {
        if !self.is_own_hand_here() {
            return false;
        }
        let waits = |loan: &Loan| !loan.kept.is_empty();
        if self.edge.is_held() || self.hands.loan.as_ref().is_some_and(waits) {
            return true;
        }
        let now = self.clock.now_ms();
        let recent = |at: Option<u64>, ms| at.is_some_and(|at| now.saturating_sub(at) < ms);
        match event {
            InputEvent::MouseMove { .. } => !holds && self.is_own_mouse_busy(),
            // These bring the window to the front.
            InputEvent::MouseButton { down: true, .. } | InputEvent::Key { down: true, .. } => {
                recent(self.hands.typed_ms, TYPING_MS)
            }
            _ => false,
        }
    }

    /// Whether this PC's own user has moved his mouse here just now.
    pub(super) fn is_own_mouse_busy(&self) -> bool {
        let now = self.clock.now_ms();
        let recent = |at: u64| now.saturating_sub(at) < MOUSE_IDLE_MS;
        self.is_own_hand_here() && self.hands.moved_ms.is_some_and(recent)
    }

    /// This PC's own user did something, and no program has got it.
    pub(super) fn on_kept(&mut self, event: InputEvent) {
        if let InputEvent::MouseDelta { dx, dy } = event {
            if !self.is_own_hand_here() {
                return;
            }
            let PxPoint { x, y } = self.cursor_pos;
            let (x, y) = (x.saturating_add(dx), y.saturating_add(dy));
            self.on_own_input(InputEvent::MouseMove { x, y });
            return self.own_mouse_moved();
        }
        let PxPoint { x, y } = self.cursor_pos;
        let event = match event {
            InputEvent::MouseButton { button, down, .. } => {
                InputEvent::MouseButton { button, down, x, y }
            }
            other => other,
        };
        let now = self.clock.now_ms();
        if let Some(loan) = &mut self.hands.loan {
            if loan.kept.is_empty() {
                loan.since_ms = now;
            }
            loan.kept.push_back(event);
        } else {
            // It is over, and this was still on its way.
            self.redo(&event);
        }
        self.on_own_input(event);
        self.redo_kept();
    }

    /// This PC's own user has moved his mouse while it was lent. His cursor goes on from
    /// where it was; but whoever holds something in the window is not disturbed. If his
    /// cursor is on another PC, the one here has nothing to do with that.
    pub(super) fn own_mouse_moved(&mut self) {
        if !self.is_own_hand_here() {
            return;
        }
        let at = self.cursor_pos;
        let busy = self.hands.holds_button();
        let lent = self.hands.loan.as_ref().map(|loan| loan.at_work);
        match (lent, &mut self.input) {
            (Some(true), Some(input)) if busy => input.cursor.move_picture(at),
            (Some(_), _) => self.mouse_home(),
            (None, _) => {}
        }
    }

    /// Does again what this PC's own user did while the mouse was lent, in its order. The
    /// window that was used lets go of it all before that.
    pub(super) fn redo_kept(&mut self) {
        while let Some(loan) = &self.hands.loan {
            let Some(event) = loan.kept.front().copied() else {
                break;
            };
            let (window, since) = (loan.window, loan.since_ms);
            let late = self.clock.now_ms().saturating_sub(since) > LATE_MS;
            let at = self.cursor_pos;
            let presses = matches!(event, InputEvent::MouseButton { down: true, .. });
            let is_key = matches!(event, InputEvent::Key { .. });
            let is_wheel = matches!(event, InputEvent::Wheel { .. });
            // The wheel leaves the keyboard alone.
            if presses || is_key && self.types_into(window) || is_wheel && self.hands.holds_button()
            {
                self.stop_acting();
            }
            // Keys do not need the mouse. But whoever had to let go of the keyboard gets it
            // all again with the next thing he does.
            let over = !is_key || !self.hands.acts_in(window);
            if over && self.is_mouse_lent() {
                self.mouse_home();
            }
            let to_window = if is_key {
                self.types_into(window)
            } else {
                self.clicks_into(window, at) || presses && self.types_into(window) && !late
            };
            if to_window && !late {
                return self.wake(SOON);
            }
            if to_window {
                tracing::info!("a window does not give the keyboard back; something is lost");
            } else {
                self.redo(&event);
            }
            if let Some(loan) = &mut self.hands.loan {
                loan.kept.pop_front();
                loan.done += 1;
            }
        }
        self.end_loan();
    }

    fn redo(&mut self, event: &InputEvent) {
        let Some(input) = &mut self.input else {
            return;
        };
        if let Err(error) = input.injector.redo(event) {
            tracing::warn!(%error, "what the own user did could not be done again");
        }
    }

    /// Somebody who comes before those who use a window needs the mouse: a visitor.
    pub(super) fn visitor_comes_first(&mut self) {
        if self.hands.loan.is_some() {
            self.stop_acting();
            self.mouse_home();
        }
    }
}
