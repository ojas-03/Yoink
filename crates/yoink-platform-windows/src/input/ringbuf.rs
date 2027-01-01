//! Single-producer single-consumer lock-free rings of `Copy` events.
//!
//! Two drop policies (phase-3 §1.4):
//!
//! * [`Ring::push_overwrite`] — the droppable *motion* rings. A full
//!   ring drops the *oldest* event: latest-wins, the newest event always
//!   lands, and hook-rate traffic can never stall the callback (I4).
//! * [`Ring::try_push`] — the non-droppable *event* ring. A full ring
//!   reports `false` and the caller fails open: a session must never
//!   silently lose a key, button or control event.
//!
//! One producer, one consumer per ring; both sides are wait-free —
//! pushes from inside the hook callbacks do atomics only.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Slots per ring; one is kept empty as the full/empty sentinel, so the
/// usable depth is `CAP - 1`.
const CAP: usize = 4_096;

/// A fixed-capacity SPSC ring. `const`-constructible so the callback
/// rings can live in `static`s.
pub struct Ring<T: Copy> {
    /// Next write slot (producer only).
    head: AtomicUsize,
    /// Next read slot (consumer only).
    tail: AtomicUsize,
    /// Events lost by [`Ring::push_overwrite`].
    dropped: AtomicUsize,
    // SAFETY: `buf` is written only through `push_overwrite`/`try_push`
    // (single producer) and read only through `pop` (single consumer).
    // The head/tail Release/Acquire ordering publishes each slot before
    // it is read and retires it before it is rewritten.
    buf: UnsafeCell<[MaybeUninit<T>; CAP]>,
}

// SAFETY: see `buf` — producer and consumer threads are distinct and
// fixed; slot access is synchronised by head/tail ordering, with one
// liveness assumption: a `pop` must complete within `CAP - 1` further
// `push_overwrite` calls. If the consumer were preempted for that long
// mid-read, the producer could lap the ring and rewrite the slot being
// read — a torn read of a multi-word `T` would be UB. `CAP` is sized
// so that requires seconds of preemption inside a ~10 ns window under
// sustained 1 kHz input, and the drain thread sleeps at most 16 ms
// between passes; the
// assumption is therefore sound in practice, but it is a
// bounded-liveness contract on the caller, not a proven property.
unsafe impl<T: Copy> Sync for Ring<T> {}

impl<T: Copy> Ring<T> {
    /// An empty ring.
    pub const fn new() -> Self {
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            buf: UnsafeCell::new([const { MaybeUninit::uninit() }; CAP]),
        }
    }

    /// Producer-side, droppable: never blocks; on a full ring the oldest
    /// event is dropped (and counted) so the newest always lands.
    #[inline]
    pub fn push_overwrite(&self, ev: T) {
        let head = self.head.load(Ordering::Relaxed);
        let next = (head + 1) & (CAP - 1);
        if next == self.tail.load(Ordering::Acquire) {
            // Full: drop the oldest to make room for the newest.
            self.tail.store((next + 1) & (CAP - 1), Ordering::Release);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: single producer; slot `head` is not readable by the
        // consumer until `head` is published with Release ordering.
        unsafe { (*self.buf.get())[head].write(ev) };
        self.head.store(next, Ordering::Release);
    }

    /// Producer-side, non-droppable: never blocks; returns `false` on a
    /// full ring without touching anything — the caller fails open.
    #[inline]
    pub fn try_push(&self, ev: T) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let next = (head + 1) & (CAP - 1);
        if next == self.tail.load(Ordering::Acquire) {
            return false;
        }
        // SAFETY: as in `push_overwrite`.
        unsafe { (*self.buf.get())[head].write(ev) };
        self.head.store(next, Ordering::Release);
        true
    }

    /// Consumer-side.
    pub fn pop(&self) -> Option<T> {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: single consumer; slot `tail` was published by the
        // producer's Release store and is not rewritten until `tail`
        // advances past it (the producer only overwrites the oldest
        // slot, and only after reading this `tail` store).
        let ev = unsafe { (*self.buf.get())[tail].assume_init() };
        self.tail.store((tail + 1) & (CAP - 1), Ordering::Release);
        Some(ev)
    }

    /// Events dropped by [`Ring::push_overwrite`] so far.
    #[cfg(test)]
    fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Events currently queued (`CAP - 1` when full).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.head
            .load(Ordering::Relaxed)
            .wrapping_sub(self.tail.load(Ordering::Relaxed))
            & (CAP - 1)
    }
}

impl<T: Copy> Default for Ring<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::input::state::{self, SharedState};
    use yoink_platform::{CaptureEvent, CaptureMode, InputEvent};

    fn move_event(x: i32) -> CaptureEvent {
        CaptureEvent::Input(InputEvent::MouseMove { x, y: 0 })
    }

    fn key_event(down: bool) -> CaptureEvent {
        CaptureEvent::Input(InputEvent::Key {
            scan_code: 0x1e,
            vk: 0x41,
            extended: false,
            down,
        })
    }

    #[test]
    fn motion_ring_droppable_latest_wins_event_ring_never_drops() {
        // Droppable: a full motion ring loses the oldest events and the
        // newest always lands (latest-wins coalescing below the ring).
        let motion = Ring::new();
        for x in 0..CAP as i32 + 8 {
            motion.push_overwrite(move_event(x));
        }
        assert_eq!(motion.len(), CAP - 1);
        assert_eq!(motion.dropped(), 9);
        // The oldest survivors are pushes 9..; newest is the last push.
        assert_eq!(motion.pop(), Some(move_event(9)));
        let mut last = None;
        while let Some(ev) = motion.pop() {
            last = Some(ev);
        }
        assert_eq!(last, Some(move_event(CAP as i32 + 7)));

        // Non-droppable: a full event ring refuses the push and keeps
        // everything it already holds.
        let events = Ring::new();
        for _ in 0..CAP - 1 {
            assert!(events.try_push(key_event(true)));
        }
        assert!(!events.try_push(key_event(false)));
        assert_eq!(events.len(), CAP - 1);
        assert_eq!(events.pop(), Some(key_event(true)));
    }

    #[test]
    fn non_droppable_overflow_clears_swallow_fail_open() {
        let ring = Ring::new();
        let state = SharedState::new();
        state.set_mode(CaptureMode::Swallow);

        for _ in 0..CAP - 1 {
            assert!(state::queue_event(&ring, &state, key_event(true)));
        }
        // The next key cannot be queued: fail open rather than lose it
        // silently — swallowing stops and the watchdog flags the trip
        // so the drain thread emits `WatchdogTripped`.
        assert!(!state::queue_event(&ring, &state, key_event(true)));
        assert!(!state.swallowing());
        assert!(state.watchdog_tripped());
        // Nothing held was lost.
        assert_eq!(ring.len(), CAP - 1);
    }
}
