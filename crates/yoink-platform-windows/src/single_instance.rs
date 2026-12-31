//! Single-instance machinery (spec 3.1). A named mutex marks the owning
//! process; named auto-reset events let a later launch ask the first
//! instance to raise its window, and an installer ask it to quit. All live in the `Local\`
//! namespace, so the instance is per user session, not per machine.
//!
//! Every kernel object is owned by [`OwnedHandle`], so handles can never
//! leak — including on panic or early exit (I10).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, OpenMutexW,
    SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForMultipleObjects,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, FindWindowW, PostMessageW, WM_CLOSE,
};
use windows::core::{PCWSTR, w};

/// `dwMilliseconds` value that waits forever (`INFINITE`, 0xFFFFFFFF).
const INFINITE_MS: u32 = u32::MAX;

/// Errors returned by [`acquire_single_instance`].
#[derive(Debug, thiserror::Error)]
pub enum SingleInstanceError {
    /// `name` may not be empty and may not contain `\`, which is the
    /// kernel-object namespace separator.
    #[error("invalid single-instance name {0:?}")]
    InvalidName(String),

    /// A Windows call failed; `code` is the `GetLastError` value.
    #[error("{call} failed with Win32 error {code}")]
    Win32 {
        /// The API call that failed, for diagnostics.
        call: &'static str,
        /// The `GetLastError` code at the time of failure.
        code: u32,
    },
}

/// RAII wrapper for a Win32 kernel-object handle; closes it on drop.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    /// Wraps `handle`, taking sole ownership.
    ///
    /// # Safety
    /// `handle` must be a valid kernel-object handle which this wrapper may
    /// close exactly once.
    unsafe fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    /// The raw handle, valid for as long as `self` lives.
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a kernel-object handle owned exclusively by
        // this wrapper; it is closed here exactly once and never used again.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// What another process wants from the one that is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// To show its window: somebody has started it once more.
    Focus,
    /// To quit, as its user would: there is a new version to put in its place.
    Quit,
}

/// The live single-instance claim for this process. While a guard exists,
/// [`acquire_single_instance`] calls with the same name return `None`.
///
/// Move it to the watcher thread and call [`SingleInstance::wait`] in a
/// loop; drop it to release the claim.
pub struct SingleInstance {
    /// Held for the guard's lifetime; the OS releases it on exit (I10).
    _mutex: OwnedHandle,
    /// The auto-reset events others pulse, one for each [`Asked`].
    focus: OwnedHandle,
    quit: OwnedHandle,
}

// SAFETY: Win32 kernel handles are process-wide; they may be waited on,
// signaled and closed from any thread.
unsafe impl Send for SingleInstance {}

impl SingleInstance {
    /// Blocks until another process wants something. `None` on an OS-level
    /// wait failure; callers should stop watching when that happens.
    pub fn wait(&self) -> Option<Asked> {
        let events = [self.focus.raw(), self.quit.raw()];
        // SAFETY: valid auto-reset events owned by this guard; waiting on
        // them mutates only their own state.
        let status = unsafe { WaitForMultipleObjects(&events, false, INFINITE_MS) };
        match status.0.checked_sub(WAIT_OBJECT_0.0) {
            Some(0) => Some(Asked::Focus),
            Some(1) => Some(Asked::Quit),
            _ => None,
        }
    }
}

/// Attempts to become the single instance named `name`.
///
/// - `Ok(Some(guard))` — this is the first instance; hold the guard and
///   watch it for focus signals.
/// - `Ok(None)` — an instance already owns `name` and was signaled to
///   raise its window; the caller should exit.
/// - `Err` — a Win32 call failed.
pub fn acquire_single_instance(name: &str) -> Result<Option<SingleInstance>, SingleInstanceError> {
    if name.is_empty() || name.contains('\\') {
        return Err(SingleInstanceError::InvalidName(name.to_string()));
    }
    let mutex_name = wide(&format!(r"Local\Yoink.{name}.mutex"));
    // SAFETY: `None` attributes give the object default security;
    // `mutex_name` is a live NUL-terminated UTF-16 string for the call, and
    // the returned handle is wrapped by `OwnedHandle` before any await.
    let raw = unsafe { CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr())) }
        .map_err(|_| last_error("CreateMutexW"))?;
    // SAFETY: `raw` is a valid handle returned by `CreateMutexW`.
    let mutex = unsafe { OwnedHandle::new(raw) };
    // SAFETY: `GetLastError` only reads thread-local state.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // Another instance owns the mutex; `mutex` drops and closes our
        // duplicate handle automatically.
        signal_focus(name);
        return Ok(None);
    }
    let event = |what: &str| {
        let event_name = wide(&format!(r"Local\Yoink.{name}.{what}"));
        // SAFETY: `None` attributes give default security; `event_name` is a
        // live NUL-terminated UTF-16 string for the call. The event is
        // auto-reset and starts non-signaled.
        let raw = unsafe { CreateEventW(None, false, false, PCWSTR(event_name.as_ptr())) }
            .map_err(|_| last_error("CreateEventW"))?;
        // SAFETY: `raw` is a valid handle returned by `CreateEventW`.
        Ok(unsafe { OwnedHandle::new(raw) })
    };
    Ok(Some(SingleInstance {
        _mutex: mutex,
        focus: event("focus")?,
        quit: event("quit")?,
    }))
}

/// Asks the instance named `name`, whose window has this title, to quit, and waits until
/// it has. `false` when it is still there after `patience`: its user may have been asked
/// whether to stop a copy of files.
pub fn ask_to_quit(name: &str, title: &str, patience: Duration) -> bool {
    let since = Instant::now();
    let is_there = || {
        let mutex = wide(&format!(r"Local\Yoink.{name}.mutex"));
        // SAFETY: a live name; the handle is closed at once.
        let opened =
            unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(mutex.as_ptr())) };
        // SAFETY: a valid handle that is only ours.
        opened
            .map(|raw| drop(unsafe { OwnedHandle::new(raw) }))
            .is_ok()
    };
    if !is_there() {
        return true;
    }
    if !pulse(name, "quit") {
        // An older Yoink does not know the question, but it quits with its window.
        close_window(title);
    }
    while is_there() {
        if since.elapsed() > patience {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Presses the close button of a Yoink's main window.
fn close_window(title: &str) {
    let title = wide(title);
    // SAFETY: live names. A window that is gone, or that belongs to somebody with more
    // rights, only gives an error.
    unsafe {
        if let Ok(window) = FindWindowW(w!("Zed::Window"), PCWSTR(title.as_ptr())) {
            let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Pulses the running instance's focus event. Best effort: retries briefly
/// to cover the race where the first instance owns the mutex but has not
/// created the event yet, then gives up — the caller exits regardless.
///
/// The user has just started this one, so Windows lets it come to the front. It
/// passes that on to the one that is there.
fn signal_focus(name: &str) {
    // SAFETY: a plain call. Without that right nothing changes.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    for attempt in 0..10 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(25));
        }
        if pulse(name, "focus") {
            return;
        }
    }
}

/// Pulses one of the events of the running instance. `false` when it has none.
fn pulse(name: &str, what: &str) -> bool {
    let event_name = wide(&format!(r"Local\Yoink.{name}.{what}"));
    // SAFETY: `event_name` is a live NUL-terminated UTF-16 string for the
    // call; the opened handle is wrapped below.
    let opened = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_name.as_ptr())) };
    let Ok(raw) = opened else {
        return false;
    };
    // SAFETY: `raw` is a valid event handle returned by `OpenEventW`.
    let event = unsafe { OwnedHandle::new(raw) };
    // SAFETY: `event.raw()` is a valid event handle for the call; `event`
    // closes it on return.
    unsafe { SetEvent(event.raw()) }.is_ok()
}

/// Builds a [`SingleInstanceError`] from the current `GetLastError` value.
fn last_error(call: &'static str) -> SingleInstanceError {
    // SAFETY: `GetLastError` only reads thread-local state.
    let code = unsafe { GetLastError() }.0;
    SingleInstanceError::Win32 { call, code }
}

/// Encodes `s` as a NUL-terminated UTF-16 buffer for `PCWSTR` parameters.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A kernel-object name unique to this test process run, so parallel
    /// test binaries and repeat runs never collide. Test names always use
    /// this — never the product name.
    fn unique_name(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("Test.{tag}.{}.{}", std::process::id(), nanos)
    }

    #[test]
    fn single_instance_second_acquire_returns_none() {
        let name = unique_name("second_acquire_returns_none");
        let first = acquire_single_instance(&name);
        assert!(matches!(&first, Ok(Some(_))));
        // While the first guard lives, a second acquire reports an
        // already-running instance.
        assert!(matches!(acquire_single_instance(&name), Ok(None)));
        drop(first);
        // Once the guard drops, the name is free to claim again.
        assert!(matches!(acquire_single_instance(&name), Ok(Some(_))));
    }

    /// How long one that does not quit is waited for here.
    const PATIENCE: Duration = Duration::from_millis(300);

    #[test]
    fn whoever_is_asked_to_quit_hears_it() {
        let name = unique_name("quit");
        assert!(ask_to_quit(&name, "", PATIENCE), "nobody is there");
        let first = acquire_single_instance(&name).unwrap().unwrap();
        let heard = std::thread::spawn(move || {
            let asked = first.wait();
            std::thread::sleep(PATIENCE / 2);
            asked
        });
        let since = Instant::now();
        assert!(ask_to_quit(&name, "", Duration::from_secs(5)));
        assert!(since.elapsed() >= PATIENCE / 2, "it was still there");
        assert_eq!(heard.join().unwrap(), Some(Asked::Quit));
    }

    #[test]
    fn one_that_stays_is_not_waited_for_forever() {
        let name = unique_name("stays");
        let first = acquire_single_instance(&name).unwrap().unwrap();
        assert!(!ask_to_quit(&name, "", PATIENCE));
        // It has been asked, and a second start is something else.
        assert!(matches!(acquire_single_instance(&name), Ok(None)));
        let asked = [first.wait(), first.wait()];
        assert!(asked.contains(&Some(Asked::Quit)) && asked.contains(&Some(Asked::Focus)));
    }

    #[test]
    fn acquire_rejects_names_that_would_escape_the_namespace() {
        assert!(matches!(
            acquire_single_instance("bad\\name"),
            Err(SingleInstanceError::InvalidName(_))
        ));
        assert!(matches!(
            acquire_single_instance(""),
            Err(SingleInstanceError::InvalidName(_))
        ));
    }
}
