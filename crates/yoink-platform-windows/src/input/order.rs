//! Hands on what the hook and the raw input saw in the order in which the hand
//! did it.
//!
//! Each kind has a ring of its own, so a button and the movements after it can
//! be found at the same time. The hook counts its movements, and all else says
//! after which of them it came: a button goes down where the cursor was then,
//! not where it has gone since.

use std::collections::VecDeque;
use std::time::Duration;

use yoink_platform::{CaptureEvent, InputEvent};

use super::blend::{HookMove, MotionBlend, RawReport};
use super::ringbuf::Ring;

/// An event, and the last movement the hook had counted by then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Queued {
    pub after: u32,
    pub event: CaptureEvent,
}

/// Where the producers put things.
pub struct Rings<'a> {
    pub places: &'a Ring<Queued>,
    pub reports: &'a Ring<RawReport>,
    pub moves: &'a Ring<HookMove>,
    pub events: &'a Ring<Queued>,
}

/// See the module documentation. Used by the drain thread alone.
#[derive(Debug, Default)]
pub struct Order {
    blend: MotionBlend,
    /// Taken out of the rings, and not handed on yet.
    places: VecDeque<Queued>,
    reports: VecDeque<RawReport>,
    moves: VecDeque<HookMove>,
}

fn take<T: Copy>(ring: &Ring<T>) -> impl Iterator<Item = T> {
    std::iter::from_fn(|| ring.pop())
}

/// The first of these if it was there by the time of movement `limit`. The count
/// starts over some day.
fn due<T: Copy>(all: &mut VecDeque<T>, number: impl Fn(T) -> u32, limit: u32) -> Option<T> {
    let first = all.front().copied()?;
    let is_due = limit.wrapping_sub(number(first)) as i32 >= 0;
    is_due.then(|| all.pop_front()).flatten()
}

fn hand_on(step: Option<(i32, i32)>, out: &mut impl FnMut(CaptureEvent)) {
    if let Some((dx, dy)) = step {
        out(CaptureEvent::Input(InputEvent::MouseDelta { dx, dy }));
    }
}

impl Order {
    /// Hands on what is there, and returns whether there was anything. `known`
    /// is the last movement that had been counted before the call: whatever is
    /// not found this time comes after it. The hook may lead the cursor while it
    /// is hidden for another PC (`led`).
    pub fn pass(
        &mut self,
        rings: &Rings<'_>,
        (known, led): (u32, bool),
        now: Duration,
        out: &mut impl FnMut(CaptureEvent),
    ) -> bool {
        let events: Vec<Queued> = take(rings.events).collect();
        // The hook saw what a report tells before the report was written:
        // taking the reports out first leaves none without its movements.
        self.reports.extend(take(rings.reports));
        self.moves.extend(take(rings.moves));
        self.places.extend(take(rings.places));
        if !led {
            // Raw reports alone move the cursor.
            self.blend.forget();
            self.moves.clear();
        }
        let motion = self.reports.len() + self.moves.len() + self.places.len();
        let any = !events.is_empty() || motion > 0;
        for Queued { after, event } in events {
            self.move_until(after, led, now, out);
            let at_the_cursor = matches!(
                event,
                CaptureEvent::Input(InputEvent::MouseButton { .. } | InputEvent::Wheel { .. })
            );
            if led && at_the_cursor {
                hand_on(self.blend.hurry(now), out);
            }
            out(event);
        }
        self.move_until(known, led, now, out);
        if led {
            hand_on(self.blend.settle(now), out);
        }
        any
    }

    fn move_until(
        &mut self,
        limit: u32,
        led: bool,
        now: Duration,
        out: &mut impl FnMut(CaptureEvent),
    ) {
        while let Some(place) = due(&mut self.places, |place| place.after, limit) {
            out(place.event);
        }
        while let Some(moved) = due(&mut self.moves, |moved| moved.seq, limit) {
            hand_on(self.blend.hooked(moved, now), out);
        }
        while let Some(report) = due(&mut self.reports, |report| report.seen, limit) {
            let step = if led {
                self.blend.raw(report, now)
            } else {
                Some((report.dx, report.dy))
            };
            hand_on(step, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use yoink_layout::PxPoint;
    use yoink_platform::MouseButton;

    use super::*;

    /// What the hand does, as the hook and the raw input put it into the rings.
    struct Hand {
        places: Ring<Queued>,
        reports: Ring<RawReport>,
        moves: Ring<HookMove>,
        events: Ring<Queued>,
        count: u32,
    }

    impl Hand {
        fn new(count: u32) -> Self {
            Self {
                places: Ring::new(),
                reports: Ring::new(),
                moves: Ring::new(),
                events: Ring::new(),
                count,
            }
        }

        fn moves(&mut self, dx: i32) {
            self.count = self.count.wrapping_add(1);
            let (seq, seen) = (self.count, self.count);
            self.moves.push_overwrite(HookMove { seq, dx, dy: 0 });
            self.reports.push_overwrite(RawReport { seen, dx, dy: 0 });
            let event = InputEvent::MouseMove { x: dx, y: 0 };
            self.places.push_overwrite(Queued {
                after: seq,
                event: CaptureEvent::Input(event),
            });
        }

        fn presses(&mut self, down: bool) {
            let (button, PxPoint { x, y }) = (MouseButton::Left, PxPoint::default());
            let event = CaptureEvent::Input(InputEvent::MouseButton { button, down, x, y });
            let after = self.count;
            assert!(self.events.try_push(Queued { after, event }));
        }

        /// How far the cursor had gone at each press and release, and in all.
        fn path(&self, order: &mut Order, known: u32, led: bool) -> (Vec<i32>, i32) {
            let rings = Rings {
                places: &self.places,
                reports: &self.reports,
                moves: &self.moves,
                events: &self.events,
            };
            let (mut at, mut buttons) = (0, Vec::new());
            order.pass(
                &rings,
                (known, led),
                Duration::ZERO,
                &mut |event| match event {
                    CaptureEvent::Input(InputEvent::MouseDelta { dx, .. }) => at += dx,
                    CaptureEvent::Input(InputEvent::MouseButton { .. }) => buttons.push(at),
                    _ => {}
                },
            );
            (buttons, at)
        }
    }

    /// A drag that is found all at once, as after a pause of this thread: the
    /// button goes down where the hand was, and comes up where it was then.
    #[test]
    fn buttons_stay_where_they_were_pressed() {
        for led in [true, false] {
            // Also when the count starts over in the middle.
            for count in [0, u32::MAX - 12] {
                let mut hand = Hand::new(count);
                (0..5).for_each(|_| hand.moves(3));
                hand.presses(true);
                (0..20).for_each(|_| hand.moves(4));
                hand.presses(false);
                (0..5).for_each(|_| hand.moves(-2));
                let path = hand.path(&mut Order::default(), hand.count, led);
                assert_eq!(path, (vec![15, 95], 85), "led: {led}");
            }
        }
    }

    /// A button that is pressed while the rings are looked at is found the next
    /// time. The movements after it wait for that.
    #[test]
    fn movements_wait_for_a_button_that_was_missed() {
        for led in [true, false] {
            let mut hand = Hand::new(0);
            (0..5).for_each(|_| hand.moves(3));
            let known = hand.count;
            (0..5).for_each(|_| hand.moves(4));
            let mut order = Order::default();
            assert_eq!(hand.path(&mut order, known, led), (vec![], 15));
            // It came right after the last known one.
            let late = Queued {
                after: known,
                event: CaptureEvent::Input(InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                    x: 0,
                    y: 0,
                }),
            };
            assert!(hand.events.try_push(late));
            assert_eq!(hand.path(&mut order, hand.count, led), (vec![0], 20));
        }
    }

    /// Places on this PC's own screen keep their order too.
    #[test]
    fn places_come_before_and_after_a_button() {
        let mut hand = Hand::new(0);
        hand.moves(1);
        hand.presses(true);
        hand.moves(2);
        let rings = Rings {
            places: &hand.places,
            reports: &hand.reports,
            moves: &hand.moves,
            events: &hand.events,
        };
        let mut seen = Vec::new();
        let any = Order::default().pass(&rings, (2, false), Duration::ZERO, &mut |event| {
            seen.push(match event {
                CaptureEvent::Input(InputEvent::MouseMove { x, .. }) => x,
                CaptureEvent::Input(InputEvent::MouseButton { .. }) => 0,
                _ => return,
            });
        });
        assert!(any);
        assert_eq!(seen, [1, 0, 2]);
        assert!(!Order::default().pass(&rings, (2, false), Duration::ZERO, &mut |_| {}));
    }
}
