//! Keeps the PC from going to sleep by itself for a while.

use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::{Mutex, PoisonError};

use windows::Win32::System::Power::{
    PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
};
use windows::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::core::{PWSTR, w};

/// A power request while it is needed. The display may still turn off, and
/// the user can still put the PC to sleep. It ends with this value (I10).
#[derive(Debug, Default)]
pub struct Awake(Mutex<Option<OwnedHandle>>);

impl Awake {
    /// Makes the request, or takes it back.
    pub fn set(&self, on: bool) {
        let mut request = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !on {
            // Closing the handle ends it.
            *request = None;
        } else if request.is_none() {
            match make_request() {
                Ok(made) => *request = Some(made),
                Err(error) => tracing::warn!(%error, "the PC may go to sleep during a copy"),
            }
        }
    }
}

fn make_request() -> windows::core::Result<OwnedHandle> {
    let context = REASON_CONTEXT {
        Version: POWER_REQUEST_CONTEXT_VERSION,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 {
            // What `powercfg /requests` shows. Windows only reads it.
            SimpleReasonString: PWSTR(
                w!("Copying files to or from another PC")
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
        Ok(owned)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use windows::Win32::System::Power::{
        CallNtPowerInformation, ES_SYSTEM_REQUIRED, SystemExecutionState,
    };

    use super::*;

    #[test]
    fn windows_knows_of_the_request() {
        let awake = Awake::default();
        awake.set(true);
        awake.set(true);
        let mut state = 0u32;
        // SAFETY: the state is one `u32`.
        let status = unsafe {
            let (out, size) = (&raw mut state, size_of::<u32>() as u32);
            CallNtPowerInformation(SystemExecutionState, None, 0, Some(out.cast()), size)
        };
        assert!(status.is_ok(), "{status:?}");
        assert_ne!(state & ES_SYSTEM_REQUIRED.0, 0);
        assert!(awake.0.lock().unwrap().is_some());
        awake.set(false);
        assert!(awake.0.lock().unwrap().is_none());
    }
}
