//! The production input stack: every Win32 input part the engine needs,
//! built in one place for the binary (`yoink-core` cannot name them).

use std::path::PathBuf;

use yoink_platform::{InputDevices, InputError, SessionBadge};

use super::{
    WinCursorPresenter, WinForegroundState, WinInputCapture, WinInputInjector, WinSessionEvents,
};

/// The "controlled by" badge until P3-T9 ships its window. The badge is
/// cosmetic (phase-3 §1.15); nothing else depends on it.
#[derive(Debug, Default)]
struct NoBadge;

impl SessionBadge for NoBadge {
    fn show(&mut self, _controller_name: &str) {}

    fn hide(&mut self) {}
}

/// Builds the input stack. `data_dir` holds the injector's held-key
/// journal; building the injector replays one left by a crash (I10).
///
/// `Err` when the session-events window cannot start: without lock and
/// sleep notifications a session could outlive a locked desktop, so the
/// caller must run with input sharing off rather than without them.
pub fn input_devices(data_dir: PathBuf) -> Result<InputDevices, InputError> {
    let session_events = WinSessionEvents::new()?;
    Ok(InputDevices {
        capture: Box::new(WinInputCapture::new()),
        injector: Box::new(WinInputInjector::new(data_dir)),
        cursor: Box::new(WinCursorPresenter::new()),
        badge: Box::new(NoBadge),
        session_events: Box::new(session_events),
        foreground: Box::new(WinForegroundState::new()),
    })
}
