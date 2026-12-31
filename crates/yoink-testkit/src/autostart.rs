//! A made-up Windows that starts Yoink, or does not.

use std::sync::{Arc, Mutex, PoisonError};

use yoink_platform::{Autostart, StartState};

/// `Arc`-shared, so a clone kept by the test looks at the engine's copy.
#[derive(Debug, Clone, Default)]
pub struct FakeAutostart(Arc<Mutex<(StartState, bool)>>);

impl FakeAutostart {
    /// Windows says this from now on.
    pub fn say(&self, state: StartState) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0 = state;
    }

    /// Windows changes nothing any more.
    pub fn refuse(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
    }
}

impl Autostart for FakeAutostart {
    fn state(&self) -> StartState {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    fn set(&self, on: bool) -> Result<(), String> {
        let mut now = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if now.1 {
            return Err("access is denied".to_owned());
        }
        now.0 = if on { StartState::On } else { StartState::Off };
        Ok(())
    }
}
