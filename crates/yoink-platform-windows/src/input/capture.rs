//! [`InputCapture`] for Windows: the LL hook thread, the raw-input
//! thread and a drain thread that feeds the [`CaptureSink`].
//!
//! Thread layout (phase-3 §1.4):
//!
//! * `yoink-input` — both LL hooks, the message pump, the liveness
//!   probes and the stall watch (`hooks.rs`).
//! * `yoink-input-raw` — the message-only `RIDEV_INPUTSINK` window
//!   (`raw.rs`).
//! * `yoink-input-drain` — pops the SPSC rings, blends the two sources
//!   of motion (`blend.rs`) and `try_send`s into the sink, and emits [`CaptureEvent::WatchdogTripped`] on the
//!   rising edge of the fail-open flag. Polling the rings is cheap;
//!   callbacks themselves stay atomics-only.
//!
//! `YOINK_NO_HOOKS=1` (spec 4.3) skips hook installation entirely so a
//! debugger cannot freeze the developer's input: capture runs as a stub
//! — no threads, no events — while the trait calls still succeed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use yoink_platform::{
    CaptureConfig, CaptureEvent, CaptureMode, CaptureSink, InputCapture, InputError, InputEvent,
    InputHeartbeat,
};

use super::blend::{MotionBlend, RawReport};
use super::hooks::{self, HookThread};
use super::raw::{self, RawThread};
use super::state::{self, EVENT_RING, HOOK_DELTA_RING, MOTION_RING, RAW_MOTION_RING, STATE};

/// The Win32 [`InputCapture`]: low-level keyboard/mouse hooks plus a
/// raw-input delta sink feeding a [`CaptureSink`] (phase-3 §1.4).
///
/// Low-level hooks are process-global; only one instance may be
/// started at a time.
#[derive(Debug, Default)]
pub struct WinInputCapture {
    /// The hook thread while started.
    hooks: Option<HookThread>,
    /// The raw-input thread while started.
    raw: Option<RawThread>,
    /// The ring-drain thread while started.
    drain: Option<JoinHandle<()>>,
    /// Stops the drain thread.
    drain_stop: Arc<AtomicBool>,
}

impl WinInputCapture {
    /// A capture in the stopped state.
    pub fn new() -> Self {
        Self::default()
    }
}

impl InputCapture for WinInputCapture {
    fn forget_held(&self) {
        STATE.forget_held();
    }

    fn keep_escape(&self, on: bool) {
        STATE.keep_escape(on);
    }

    fn start(&mut self, sink: CaptureSink) -> Result<Arc<dyn InputHeartbeat>, InputError> {
        self.stop();
        STATE.reset();
        // A fresh beat on start: the engine begins its own heartbeat
        // task right away, and an early `Swallow` must not trip on a
        // never-written zero.
        STATE.beat(state::now_ms());
        if no_hooks_env() {
            return Ok(Arc::new(WinInputHeartbeat));
        }
        match hooks::spawn() {
            Ok(hooks) => self.hooks = Some(hooks),
            Err(code) => return Err(InputError::Os(code)),
        }
        match raw::spawn() {
            Ok(raw) => self.raw = Some(raw),
            Err(code) => {
                if let Some(hooks) = self.hooks.take() {
                    hooks.stop();
                }
                return Err(InputError::Os(code));
            }
        }
        self.drain_stop.store(false, Ordering::SeqCst);
        let stop = Arc::clone(&self.drain_stop);
        let drain = thread::Builder::new()
            .name("yoink-input-drain".to_string())
            .spawn(move || run_drain(sink, stop))
            .map_err(|e| {
                // Trait contract: on Err nothing stays installed — tear
                // the raw and hook threads back down.
                if let Some(raw) = self.raw.take() {
                    raw.stop();
                }
                if let Some(hooks) = self.hooks.take() {
                    hooks.stop();
                }
                InputError::Os(e.raw_os_error().unwrap_or(0) as u32)
            })?;
        self.drain = Some(drain);
        Ok(Arc::new(WinInputHeartbeat))
    }

    fn set_mode(&self, mode: CaptureMode) {
        STATE.set_mode(mode);
    }

    fn heartbeat(&self) {
        STATE.beat(state::now_ms());
    }

    fn configure(&self, config: CaptureConfig) {
        STATE.set_hotkeys(config.panic_hotkey, config.lock_cursor_hotkey);
    }

    fn stop(&mut self) {
        // Stop swallowing first so in-flight callbacks pass through.
        STATE.clear_swallow();
        if let Some(hooks) = self.hooks.take() {
            hooks.stop();
        }
        if let Some(raw) = self.raw.take() {
            raw.stop();
        }
        if let Some(drain) = self.drain.take() {
            self.drain_stop.store(true, Ordering::SeqCst);
            let _ = drain.join();
        }
        STATE.reset();
    }
}

impl Drop for WinInputCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `YOINK_NO_HOOKS=1` skips hook installation (spec 4.3).
fn no_hooks_env() -> bool {
    std::env::var("YOINK_NO_HOOKS").ok().as_deref() == Some("1")
}

/// The cloneable heartbeat handle [`InputCapture::start`] returns: a
/// plain token — the beat lands on the shared state block.
#[derive(Debug)]
pub struct WinInputHeartbeat;

impl InputHeartbeat for WinInputHeartbeat {
    fn beat(&self) {
        STATE.beat(state::now_ms());
    }
}

/// Drain-thread body: moves everything the producers queued into the
/// sink (try-send only — the engine side can always keep up or drop on
/// its own terms) and reports watchdog trips once each.
fn run_drain(sink: CaptureSink, stop: Arc<AtomicBool>) {
    let mut trip_reported = STATE.watchdog_tripped();
    let mut blend = MotionBlend::default();
    let mut reports: Vec<RawReport> = Vec::new();
    let start = Instant::now();
    let pass_on = |step: Option<(i32, i32)>| {
        if let Some((dx, dy)) = step {
            let _ = sink.try_send(CaptureEvent::Input(InputEvent::MouseDelta { dx, dy }));
        }
    };
    loop {
        let mut drained = false;
        while let Some(event) = MOTION_RING.pop() {
            let _ = sink.try_send(event);
            drained = true;
        }
        // Raw reports alone move the cursor, unless the hook may lead.
        let led = STATE.parked() && STATE.swallowing();
        if !led {
            blend.forget();
        }
        // The hook saw what a report tells before the report was written:
        // taking the reports out first leaves none without its movements.
        while let Some(report) = RAW_MOTION_RING.pop() {
            reports.push(report);
        }
        while let Some(moved) = HOOK_DELTA_RING.pop() {
            if led {
                pass_on(blend.hooked(moved, start.elapsed()));
            }
            drained = true;
        }
        for report in reports.drain(..) {
            pass_on(if led {
                blend.raw(report, start.elapsed())
            } else {
                Some((report.dx, report.dy))
            });
            drained = true;
        }
        if led {
            pass_on(blend.settle(start.elapsed()));
        }
        while let Some(event) = EVENT_RING.pop() {
            let at_the_cursor = matches!(
                event,
                CaptureEvent::Input(InputEvent::MouseButton { .. } | InputEvent::Wheel { .. })
            );
            if led && at_the_cursor {
                pass_on(blend.hurry(start.elapsed()));
            }
            let _ = sink.try_send(event);
            drained = true;
        }
        let tripped = STATE.watchdog_tripped();
        if tripped && !trip_reported {
            let _ = sink.try_send(CaptureEvent::WatchdogTripped);
        }
        trip_reported = tripped;
        if stop.load(Ordering::SeqCst) {
            // Final pass above already drained; producers joined before
            // `stop` is set.
            return;
        }
        if !drained {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::input::state::WATCHDOG_MS;
    use crate::input::watchdog::{gate_swallow, swallow_permitted};
    use yoink_testkit::FakeInputCapture;

    #[test]
    fn engine_deadlock_simulated_by_stale_heartbeat() {
        // Platform side, as the callbacks see it: swallow armed, the
        // engine beating every 100 ms — then the engine deadlocks and
        // the beats stop.
        let state = state::SharedState::new();
        state.set_mode(CaptureMode::Swallow);
        state.beat(10_000);
        // While the beat is fresh the gate keeps swallowing.
        assert!(gate_swallow(&state, 10_100));
        assert!(gate_swallow(&state, 10_000 + WATCHDOG_MS - 1));
        // At 2 s stale the next hooked event fails open: passed through,
        // swallow cleared, watchdog flagged — the drain thread would now
        // emit `WatchdogTripped`.
        assert!(!gate_swallow(&state, 10_000 + WATCHDOG_MS));
        assert!(!state.swallowing());
        assert!(state.watchdog_tripped());
        assert!(!swallow_permitted(10_000, 12_000, WATCHDOG_MS));

        // The same contract through the scripted fake: beats land until
        // the simulated engine dies; within 2 s of the last beat the
        // fake drops to `Observe` and reports the trip.
        let (sink, rx) = async_channel::unbounded();
        let mut capture = FakeInputCapture::new();
        let heartbeat = capture.start(sink).unwrap();
        capture.set_mode(CaptureMode::Swallow);
        // ~2 s of healthy beats — the engine is alive.
        for _ in 0..20 {
            heartbeat.beat();
            capture.advance_ms(100);
        }
        assert_eq!(capture.modes().last().copied(), Some(CaptureMode::Swallow));
        // The engine deadlocks: no more beats. 1.999 s after the last
        // beat input is still swallowed; at 2 s it is restored.
        capture.advance_ms(WATCHDOG_MS - 101);
        assert_eq!(capture.modes().last().copied(), Some(CaptureMode::Swallow));
        capture.advance_ms(1);
        assert_eq!(capture.modes().last().copied(), Some(CaptureMode::Observe));
        assert_eq!(rx.try_recv().unwrap(), CaptureEvent::WatchdogTripped);
    }
}
