//! Single-producer single-consumer lock-free ring of `Ev`s.
//!
//! Producer: the hook callback (or the raw-input wndproc). Consumer: the
//! draining thread. A full ring drops events and counts the drop — capture
//! never stalls (invariant I4).

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::state::{Ev, EV_EMPTY};

const N: usize = 8192; // power of two

pub struct Ring {
    head: AtomicUsize, // next write slot (producer only)
    tail: AtomicUsize, // next read slot (consumer only)
    dropped: AtomicUsize,
    // SAFETY: `buf` is only ever written through `push` (single producer) and
    // read through `pop` (single consumer). The head/tail release/acquire
    // ordering publishes each slot before it is read.
    buf: UnsafeCell<[Ev; N]>,
}

// SAFETY: see `buf` — the producer and consumer threads are distinct and
// fixed; slot access is synchronised by head/tail ordering.
unsafe impl Sync for Ring {}

impl Ring {
    pub const fn new() -> Self {
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            buf: UnsafeCell::new([EV_EMPTY; N]),
        }
    }

    /// Producer-side. Never blocks; drops when full.
    #[inline]
    pub fn push(&self, ev: Ev) {
        let head = self.head.load(Ordering::Relaxed);
        let next = (head + 1) & (N - 1);
        if next == self.tail.load(Ordering::Acquire) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // SAFETY: single producer; slot `head` is not readable by the
        // consumer until `head` is published with Release ordering below.
        unsafe { (*self.buf.get())[head] = ev };
        self.head.store(next, Ordering::Release);
    }

    /// Consumer-side.
    pub fn pop(&self) -> Option<Ev> {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: single consumer; slot `tail` was published by the producer's
        // Release store and will not be written until we advance `tail`.
        let ev = unsafe { (*self.buf.get())[tail] };
        self.tail.store((tail + 1) & (N - 1), Ordering::Release);
        Some(ev)
    }

    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }
}
