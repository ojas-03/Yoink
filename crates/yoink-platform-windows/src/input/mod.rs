//! Input capture (phase-3 P3-T2, §1.2–§1.4).
//!
//! The capture path is three threads plus shared atomic state:
//!
//! * [`hooks`] — the input thread: `WH_KEYBOARD_LL` + `WH_MOUSE_LL`,
//!   the message pump, the two-hook liveness probes and the stall watch.
//! * [`raw`] — the raw-input thread: a message-only `RIDEV_INPUTSINK`
//!   window delivering mouse deltas the clamped hook position cannot
//!   express.
//! * [`capture`] — [`WinInputCapture`], the [`InputCapture`] impl wiring
//!   both threads plus the ring drain into a [`CaptureSink`].
//!
//! Injection (phase-3 P3-T3, §1.5) is [`inject`]: [`WinInputInjector`]
//! sends `SendInput` batches built against the cached monitor bounds,
//! tracks held keys/buttons for `release_all` (I3) and mirrors held
//! keys to the [`journal`] crash file (I10).
//!
//! [`foreground`] answers the edge trigger's exclusive-fullscreen
//! question (§1.10) through `SHQueryUserNotificationState`.
//!
//! Cursor presentation (phase-3 P3-T6, §1.6) is [`cursor`]:
//! [`WinCursorPresenter`] hides the cursor under a shim window on its
//! own thread while `Remote`.
//!
//! [`overlay`] draws what others see of a visit (phase-3b, §P3b-B and
//! C): [`WinTopologyOverlay`] shows the room map and visiting cursors in
//! click-through topmost windows on its own thread; [`canvas`] is its
//! soft-edged drawing.
//!
//! Session and power notifications (phase-3 P3-T8, §1.14) are
//! [`sys_events`]: [`WinSessionEvents`] runs its own hidden window and
//! pump, independent of whether capture is started. [`awake`] keeps the PC
//! from going to sleep while another one needs it.
//!
//! Pure, separately testable pieces: [`state`] (the shared atomics the
//! callbacks read), [`ringbuf`] (the two SPSC rings by drop policy),
//! [`watchdog`] (the I1 staleness gate), [`hotkey`] (chord matching) and
//! [`probe`] (per-hook miss counting).

mod awake;
mod blend;
pub(crate) mod canvas;
mod capture;
mod cursor;
mod devices;
mod foreground;
mod hooks;
mod hotkey;
mod inject;
mod journal;
mod order;
mod overlay;
mod picture;
mod probe;
mod raw;
mod ringbuf;
mod state;
mod sys_events;
mod watchdog;

pub(crate) use awake::touch;
pub use capture::{WinInputCapture, WinInputHeartbeat};
pub use cursor::WinCursorPresenter;
pub use devices::input_devices;
pub use foreground::WinForegroundState;
pub use inject::WinInputInjector;
pub(crate) use inject::{has_released, is_down, left_button, move_cursor};
pub use overlay::WinTopologyOverlay;
pub(crate) use picture::own_cursor;
pub use sys_events::WinSessionEvents;
