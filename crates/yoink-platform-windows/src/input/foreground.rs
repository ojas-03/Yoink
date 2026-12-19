//! Exclusive-fullscreen detection for the edge trigger (phase-3 §1.10).

use windows::Win32::UI::Shell::{
    QUERY_USER_NOTIFICATION_STATE, QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN,
    SHQueryUserNotificationState,
};
use yoink_platform::ForegroundState;

/// [`ForegroundState`] over `SHQueryUserNotificationState`: a Direct3D
/// exclusive-fullscreen app or any fullscreen/presentation-mode app
/// (`QUNS_BUSY`) suppresses crossings. Stateless; the shell is asked on
/// every call, which the trigger makes only when a push would count.
#[derive(Debug, Default, Clone, Copy)]
pub struct WinForegroundState;

impl WinForegroundState {
    /// The detector.
    pub fn new() -> Self {
        Self
    }
}

impl ForegroundState for WinForegroundState {
    fn exclusive_fullscreen(&self) -> bool {
        // SAFETY: no inputs; the wrapper owns the out-parameter. A failed
        // query reads as "not fullscreen" — crossing stays possible, and
        // nothing is swallowed until the target grants.
        unsafe { SHQueryUserNotificationState() }.is_ok_and(suppresses)
    }
}

/// Whether a notification state means an app owns the screen.
fn suppresses(state: QUERY_USER_NOTIFICATION_STATE) -> bool {
    state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_BUSY
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Shell::{
        QUNS_ACCEPTS_NOTIFICATIONS, QUNS_APP, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE,
        QUNS_QUIET_TIME,
    };

    use super::*;

    #[test]
    fn only_fullscreen_states_suppress() {
        assert!(suppresses(QUNS_RUNNING_D3D_FULL_SCREEN));
        assert!(suppresses(QUNS_BUSY));
        for state in [
            QUNS_NOT_PRESENT,
            QUNS_PRESENTATION_MODE,
            QUNS_ACCEPTS_NOTIFICATIONS,
            QUNS_QUIET_TIME,
            QUNS_APP,
        ] {
            assert!(!suppresses(state), "{state:?}");
        }
    }

    #[test]
    fn live_query_answers() {
        // Whatever the desktop shows, the call must return, not fault.
        let _ = WinForegroundState::new().exclusive_fullscreen();
    }
}
