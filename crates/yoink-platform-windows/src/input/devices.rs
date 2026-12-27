//! The production input stack: every Win32 input part the engine needs,
//! built in one place for the binary (`yoink-core` cannot name them).

use std::ffi::OsString;
use std::path::PathBuf;

use yoink_platform::{
    GuestSprite, InputDevices, InputError, MapPlacement, RoomMap, TopologyOverlay,
};

use super::{
    WinCursorPresenter, WinForegroundState, WinInputCapture, WinInputInjector, WinSessionEvents,
    WinTopologyOverlay,
};

/// Stands in for the overlay when its window cannot start. It is
/// cosmetic; nothing else depends on it.
#[derive(Debug, Default)]
struct NoOverlay;

impl TopologyOverlay for NoOverlay {
    fn set_map(&mut self, _map: Option<RoomMap>) {}

    fn set_placement(&mut self, _placement: MapPlacement) {}

    fn set_guests(&mut self, _guests: Vec<GuestSprite>) {}
}

/// Builds the input stack. `data_dir` holds the injector's held-key
/// journal; building the injector replays one left by a crash (I10).
/// `guard` is a program with its arguments that calls
/// [`give_back_when_alone`](crate::give_back_when_alone).
///
/// `Err` when the session-events window cannot start: without lock and
/// sleep notifications a session could outlive a locked desktop, so the
/// caller must run with input sharing off rather than without them.
pub fn input_devices(data_dir: PathBuf, guard: Vec<OsString>) -> Result<InputDevices, InputError> {
    let session_events = WinSessionEvents::new()?;
    let overlay: Box<dyn TopologyOverlay> = match WinTopologyOverlay::new() {
        Ok(overlay) => Box::new(overlay),
        Err(_) => Box::new(NoOverlay),
    };
    // A clipboard thread that cannot start is not an error: clipboard
    // sharing alone goes off, input sharing still works.
    let clipboard = crate::WinClipboard::new(data_dir.join("clipboard"))
        .ok()
        .map(|clip| Box::new(clip) as _);
    // Nor is this one.
    let drags = crate::WinFileDrags::new()
        .inspect_err(|error| tracing::warn!(%error, "files cannot be dragged to other PCs"))
        .ok()
        .map(|drags| Box::new(drags) as _);
    Ok(InputDevices {
        capture: Box::new(WinInputCapture::new()),
        injector: Box::new(WinInputInjector::new(data_dir)),
        cursor: Box::new(WinCursorPresenter::new()),
        overlay,
        session_events: Box::new(session_events),
        foreground: Box::new(WinForegroundState::new()),
        clipboard,
        drags,
        windows: Some(std::sync::Arc::new(crate::WinWindowCatalog)),
        stage: crate::WinWindowStage::new().map(|stage| Box::new(stage) as _),
        away: crate::WinAwayWindows::new(guard).map(|away| Box::new(away) as _),
    })
}
