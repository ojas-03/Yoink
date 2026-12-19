//! The I1 watchdog: a stalled or dead engine must never keep input
//! swallowed.
//!
//! The engine writes a heartbeat ~10×/s while capture runs. Both hook
//! callbacks gate every swallow on [`gate_swallow`] — when the last beat
//! is `WATCHDOG_MS` stale the callback stops swallowing, clears
//! `SWALLOW` and flags [`SharedState::fail_open`] so the drain thread
//! emits [`CaptureEvent::WatchdogTripped`]. The decision lives here as a
//! pure function so the whole policy is unit-testable without hooks.
//!
//! Keyboard and mouse share the same check: a dead engine must not
//! leave keys swallowed either, and the I2 panic hotkey stays reachable
//! regardless because the chord is matched before the swallow decision.

use super::state::{SharedState, WATCHDOG_MS};

/// Whether a heartbeat stamped `beat_ms` is still fresh at `now_ms`
/// within `window_ms`. Pure — both callbacks and the tests share it.
#[inline]
pub const fn swallow_permitted(beat_ms: u64, now_ms: u64, window_ms: u64) -> bool {
    now_ms.saturating_sub(beat_ms) < window_ms
}

/// The callback-side swallow gate: returns `true` while `SWALLOW` is
/// armed and the heartbeat is fresh. On the first stale check fails
/// open — clears `SWALLOW`, flags the watchdog (the drain thread emits
/// [`CaptureEvent::WatchdogTripped`]) — and returns `false`, so the
/// event passes to `CallNextHookEx`.
///
/// Identical on the keyboard and mouse paths.
#[inline]
pub fn gate_swallow(state: &SharedState, now_ms: u64) -> bool {
    if !state.swallowing() {
        return false;
    }
    if swallow_permitted(state.heartbeat_ms(), now_ms, WATCHDOG_MS) {
        return true;
    }
    state.fail_open();
    false
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::input::state::SharedState;
    use yoink_platform::{CaptureEvent, CaptureMode, InputCapture};
    use yoink_testkit::FakeInputCapture;

    #[test]
    fn stalled_engine_restores_input_within_2s() {
        // The pure staleness function: fresh inside the window, stale
        // exactly at it.
        assert!(swallow_permitted(1_000, 2_999, WATCHDOG_MS));
        assert!(!swallow_permitted(1_000, 3_000, WATCHDOG_MS));

        // The scripted fake models the same contract for engine tests:
        // a heartbeat 2 s stale drops the mode to `Observe` and emits
        // `WatchdogTripped`.
        let (sink, rx) = async_channel::unbounded();
        let mut capture = FakeInputCapture::new();
        let heartbeat = capture.start(sink).unwrap();
        capture.set_mode(CaptureMode::Swallow);
        heartbeat.beat();

        capture.advance_ms(WATCHDOG_MS - 1);
        assert_eq!(capture.modes().last().copied(), Some(CaptureMode::Swallow));

        capture.advance_ms(1);
        assert_eq!(capture.modes().last().copied(), Some(CaptureMode::Observe));
        assert_eq!(rx.try_recv().unwrap(), CaptureEvent::WatchdogTripped);
    }

    #[test]
    fn fresh_heartbeat_keeps_swallowing() {
        // Pure side.
        assert!(swallow_permitted(5_000, 5_000, WATCHDOG_MS));
        assert!(swallow_permitted(
            5_000,
            5_000 + WATCHDOG_MS - 1,
            WATCHDOG_MS
        ));

        // Callback gate: fresh beats keep the swallow armed.
        let state = SharedState::new();
        state.set_mode(CaptureMode::Swallow);
        state.beat(10_000);
        assert!(gate_swallow(&state, 10_500));
        assert!(state.swallowing());

        // And the fake stays in `Swallow` while beats keep landing.
        let (sink, rx) = async_channel::unbounded();
        let mut capture = FakeInputCapture::new();
        let heartbeat = capture.start(sink).unwrap();
        capture.set_mode(CaptureMode::Swallow);
        for _ in 0..30 {
            heartbeat.beat();
            capture.advance_ms(100);
        }
        assert_eq!(capture.modes().last().copied(), Some(CaptureMode::Swallow));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn stale_heartbeat_also_restores_keyboard_swallow() {
        // Both callbacks run the same gate; exercising it twice
        // stands in for the keyboard and mouse paths.
        let state = SharedState::new();
        state.set_mode(CaptureMode::Swallow);
        state.beat(1_000);

        // Mouse-path check at 2 s stale: fails open.
        assert!(!gate_swallow(&state, 1_000 + WATCHDOG_MS));
        assert!(!state.swallowing());
        assert!(state.watchdog_tripped());
        // Keyboard-path check on the same (now cleared) state also
        // passes the event through.
        assert!(!gate_swallow(&state, 1_000 + WATCHDOG_MS + 1));
    }
}
