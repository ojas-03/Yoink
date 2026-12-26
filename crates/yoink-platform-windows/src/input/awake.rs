//! Keeps the PC, or its screen too, from turning off by itself for a while.

use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::{Mutex, PoisonError};

use windows::Win32::System::Power::{
    ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, PowerCreateRequest, PowerRequestDisplayRequired,
    PowerRequestSystemRequired, PowerSetRequest, SetThreadExecutionState,
};
use windows::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::core::{PWSTR, w};
use yoink_platform::StayOn;

/// A power request while it is needed. The user can still turn off the screen
/// or put the PC to sleep. It ends with this value (I10).
#[derive(Debug, Default)]
pub struct Awake(Mutex<(StayOn, Option<OwnedHandle>)>);

impl Awake {
    /// Makes the request, or takes it back.
    pub fn set(&self, what: StayOn) {
        let mut now = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if now.0 == what {
            return;
        }
        // Closing the old handle ends that request.
        *now = (what, None);
        if what != StayOn::Nothing {
            match request(what == StayOn::WithScreen) {
                Ok(made) => now.1 = Some(made),
                Err(error) => tracing::warn!(%error, "the PC may turn off meanwhile"),
            }
        }
    }
}

/// As if somebody had touched the PC: neither it nor its screen turns off soon.
pub fn touch() {
    // SAFETY: a plain call. Without `ES_CONTINUOUS` it only counts for now.
    unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) };
}

fn request(screen: bool) -> windows::core::Result<OwnedHandle> {
    let context = REASON_CONTEXT {
        Version: POWER_REQUEST_CONTEXT_VERSION,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 {
            // What `powercfg /requests` shows. Windows only reads it.
            SimpleReasonString: PWSTR(
                w!("Another PC copies files or shows a window of this one")
                    .as_ptr()
                    .cast_mut(),
            ),
        },
    };
    // SAFETY: `context` and its text live through the call, which copies them.
    // The handle is new and owned by nobody else.
    unsafe {
        let request = PowerCreateRequest(&context)?;
        let owned = OwnedHandle::from_raw_handle(request.0);
        PowerSetRequest(request, PowerRequestSystemRequired)?;
        if screen {
            PowerSetRequest(request, PowerRequestDisplayRequired)?;
        }
        Ok(owned)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use windows::Win32::System::Power::{CallNtPowerInformation, SystemExecutionState};

    use super::*;

    /// What Windows says is needed now, by whomever.
    fn needed() -> u32 {
        let mut state = 0u32;
        // SAFETY: the state is one `u32`.
        let status = unsafe {
            let (out, size) = (&raw mut state, size_of::<u32>() as u32);
            CallNtPowerInformation(SystemExecutionState, None, 0, Some(out.cast()), size)
        };
        assert!(status.is_ok(), "{status:?}");
        state
    }

    #[test]
    fn windows_knows_of_the_request() {
        let awake = Awake::default();
        let held = || awake.0.lock().unwrap().1.is_some();
        for _ in 0..2 {
            awake.set(StayOn::Awake);
            assert_ne!(needed() & ES_SYSTEM_REQUIRED.0, 0);
            assert!(held());
        }
        awake.set(StayOn::WithScreen);
        let both = ES_SYSTEM_REQUIRED.0 | ES_DISPLAY_REQUIRED.0;
        assert_eq!(needed() & both, both);
        awake.set(StayOn::Awake);
        assert!(held());
        awake.set(StayOn::Nothing);
        assert!(!held());
    }
}
