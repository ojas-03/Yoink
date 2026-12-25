//! The production input stack: every Win32 input part the engine needs,
//! built in one place for the binary (`yoink-core` cannot name them).

use std::path::PathBuf;

use yoink_platform::{
    InputDevices, InputError, MapPlacement, SessionBadge, StripDot, TopologyOverlay,
};

use super::{
    WinCursorPresenter, WinForegroundState, WinInputCapture, WinInputInjector, WinSessionBadge,
    WinSessionEvents, WinTopologyOverlay,
};

/// Stands in for the badge when its window cannot start. The badge is
/// cosmetic (phase-3 §1.15); nothing else depends on it.
#[derive(Debug, Default)]
struct NoBadge;

impl SessionBadge for NoBadge {
    fn show(&mut self, _controller_name: &str) {}

    fn hide(&mut self) {}
}

/// Stands in for the strip mini-map when its window cannot start. The
/// strip is cosmetic; nothing else depends on it.
#[derive(Debug, Default)]
struct NoOverlay;

impl TopologyOverlay for NoOverlay {
    fn show(&mut self) {}

    fn hide(&mut self) {}

    fn set_strip(&mut self, _dots: Vec<StripDot>) {}

    fn set_placement(&mut self, _placement: MapPlacement) {}
}

/// Builds the input stack. `data_dir` holds the injector's held-key
/// journal; building the injector replays one left by a crash (I10).
///
/// `Err` when the session-events window cannot start: without lock and
/// sleep notifications a session could outlive a locked desktop, so the
/// caller must run with input sharing off rather than without them. A
/// badge window that cannot start is not an error: a no-op badge stands
/// in.
pub fn input_devices(data_dir: PathBuf) -> Result<InputDevices, InputError> {
    let session_events = WinSessionEvents::new()?;
    let badge: Box<dyn SessionBadge> = match WinSessionBadge::new() {
        Ok(badge) => Box::new(badge),
        Err(_) => Box::new(NoBadge),
    };
    let overlay: Box<dyn TopologyOverlay> = match WinTopologyOverlay::new() {
        Ok(overlay) => Box::new(overlay),
        Err(_) => Box::new(NoOverlay),
    };
    // A clipboard thread that cannot start is not an error: clipboard
    // sharing alone goes off, input sharing still works.
    let clipboard = crate::WinClipboard::new(data_dir.join("clipboard"))
        .ok()
        .map(|clip| Box::new(clip) as _);
    Ok(InputDevices {
        capture: Box::new(WinInputCapture::new()),
        injector: Box::new(WinInputInjector::new(data_dir)),
        cursor: Box::new(WinCursorPresenter::new()),
        badge,
        overlay,
        session_events: Box::new(session_events),
        foreground: Box::new(WinForegroundState::new()),
        clipboard,
    })
}
