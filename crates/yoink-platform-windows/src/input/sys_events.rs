//! Session and power notifications (phase-3 §1.14): a hidden window on
//! its own `yoink-session-events` thread, registered with
//! `WTSRegisterSessionNotification` and receiving `WM_POWERBROADCAST`.
//! Every notification becomes a [`SessionEvent`] the engine turns into
//! a fail-open end of every control session (I1).
//!
//! Divergence from §1.14, which suggests reusing the raw-input window:
//! that window lives only while capture is started (not at all under
//! `YOINK_NO_HOOKS` or in a remote session), but a lock or suspend must
//! end a `ControlledBy` leg whether or not capture runs. It is also
//! message-only, and message-only windows never receive broadcasts such
//! as `WM_POWERBROADCAST`. So this window is a never-shown top-level
//! tool window with its own pump.
//!
//! Modern Standby (S0 low-power idle) machines often never send
//! `PBT_APMSUSPEND`; their sleep shows only as the console display
//! turning off. So the window also registers for
//! `GUID_CONSOLE_DISPLAY_STATE`: display off counts as `Suspended`, and
//! display on as `Resumed` once a suspend was seen. A device under
//! control keeps receiving input, so its display never idles off
//! mid-session: display off means nobody is using it.
//!
//! Callback discipline matches the hooks: `catch_unwind` around the
//! wndproc (I5) and a non-blocking `try_send` only (I4).

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, ERROR_TIMEOUT, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
    UnregisterPowerSettingNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, GetSystemMetrics, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    RegisterClassW, SM_REMOTESESSION, TranslateMessage, UnregisterClassW, WINDOW_STYLE, WM_CLOSE,
    WM_POWERBROADCAST, WM_QUIT, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_EX_TOOLWINDOW,
    WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{PCWSTR, w};

use yoink_platform::{InputError, SessionEvent, SessionEvents, StayOn};

use super::awake::Awake;

/// Window class of the notification window.
const CLASS: PCWSTR = w!("Yoink.SessionEvents");
/// Notifications buffered for the engine; past this they drop rather
/// than block the window proc. A burst is a handful of events.
const EVENT_QUEUE: usize = 16;
/// Bound on each setup step and on the teardown wait in `Drop`.
const THREAD_TIMEOUT: Duration = Duration::from_secs(5);

/// Maps window messages to [`SessionEvent`]s. Stateful only to fold the
/// resume pair: `PBT_APMRESUMEAUTOMATIC` always follows a wake and
/// `PBT_APMRESUMESUSPEND` follows it when a user is present, so only the
/// first resume after a suspend is reported. A resume with no suspend
/// seen still reports — an extra fail-open end is harmless.
#[derive(Debug, Default)]
struct EventMapper {
    /// A resume was reported since the last suspend.
    resumed: bool,
    /// A suspend (or display off) was reported and no resume since:
    /// display-on alone reports `Resumed` only then, so the current
    /// state sent at registration is not an event.
    suspended: bool,
}

impl EventMapper {
    /// The event for `msg`/`wparam`, if it is one.
    fn map(&mut self, msg: u32, wparam: usize) -> Option<SessionEvent> {
        let code = u32::try_from(wparam).ok()?;
        match (msg, code) {
            (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK) => Some(SessionEvent::Locked),
            (WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK) => Some(SessionEvent::Unlocked),
            // The session left the physical console: an RDP takeover
            // (followed by `WTS_REMOTE_CONNECT`) or a user switch. Either
            // way this desk's input no longer reaches it.
            (WM_WTSSESSION_CHANGE, WTS_REMOTE_CONNECT | WTS_CONSOLE_DISCONNECT) => {
                Some(SessionEvent::BecameRemote)
            }
            (WM_WTSSESSION_CHANGE, WTS_REMOTE_DISCONNECT | WTS_CONSOLE_CONNECT) => {
                Some(SessionEvent::BecameConsole)
            }
            (WM_POWERBROADCAST, PBT_APMSUSPEND) => Some(self.suspend()),
            (WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) => self.resume(),
            _ => None,
        }
    }

    /// A `GUID_CONSOLE_DISPLAY_STATE` value: 0 off, 1 on, 2 dimmed.
    fn map_display(&mut self, state: u32) -> Option<SessionEvent> {
        match state {
            0 => Some(self.suspend()),
            1 if self.suspended => self.resume(),
            _ => None,
        }
    }

    fn suspend(&mut self) -> SessionEvent {
        self.resumed = false;
        self.suspended = true;
        SessionEvent::Suspended
    }

    fn resume(&mut self) -> Option<SessionEvent> {
        self.suspended = false;
        (!std::mem::replace(&mut self.resumed, true)).then_some(SessionEvent::Resumed)
    }
}

/// The display state carried by a `PBT_POWERSETTINGCHANGE` broadcast,
/// if it is the console display setting.
///
/// # Safety
/// `lparam` must be null or point at a `POWERBROADCAST_SETTING` whose
/// `Data` holds `DataLength` bytes, as in a `WM_POWERBROADCAST` /
/// `PBT_POWERSETTINGCHANGE` message being handled.
unsafe fn display_state(lparam: LPARAM) -> Option<u32> {
    let setting = lparam.0 as *const POWERBROADCAST_SETTING;
    if setting.is_null() {
        return None;
    }
    // SAFETY: per the contract above the header is readable in place;
    // the value spans `DataLength` >= 4 bytes from `Data`, read
    // unaligned.
    unsafe {
        let header = &*setting;
        (header.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && header.DataLength >= 4).then(|| {
            std::ptr::addr_of!((*setting).Data)
                .cast::<u32>()
                .read_unaligned()
        })
    }
}

/// What the window proc needs: the mapper and the engine-bound sender.
struct Sink {
    mapper: EventMapper,
    tx: async_channel::Sender<SessionEvent>,
}

thread_local! {
    /// The notification thread's [`Sink`]; the window proc runs on the
    /// thread that created the window, so no other thread touches it.
    static SINK: RefCell<Option<Sink>> = const { RefCell::new(None) };
}

/// The Win32 [`SessionEvents`]: lock/unlock, console/remote switches and
/// suspend/resume from a hidden window on its own thread (phase-3
/// §1.14). Dropping it unregisters and destroys the window on that
/// thread; the event channel closes once the thread is gone.
#[derive(Debug)]
pub struct WinSessionEvents {
    /// The single event queue every `events()` call clones.
    events: async_channel::Receiver<SessionEvent>,
    /// Win32 id of the notification thread. It cannot be reused while
    /// `handle` keeps the thread object open.
    tid: u32,
    /// Disconnects once the thread has torn its window down.
    exited: mpsc::Receiver<Result<u32, u32>>,
    handle: Option<JoinHandle<()>>,
    awake: Awake,
}

impl WinSessionEvents {
    /// Starts the notification thread. `Err` carries `GetLastError`
    /// from the failed setup step (`ERROR_TIMEOUT` for a thread that
    /// never reported); nothing stays registered.
    pub fn new() -> Result<Self, InputError> {
        let (tx, events) = async_channel::bounded(EVENT_QUEUE);
        let (ready_tx, ready) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("yoink-session-events".to_string())
            .spawn(move || run(ready_tx, tx))
            .map_err(|e| InputError::Os(e.raw_os_error().map_or(ERROR_TIMEOUT.0, |c| c as u32)))?;
        // Two messages: the tid (sent before setup, so a stalled setup
        // can still be stopped) and then the setup result.
        // A thread that never reports its tid cannot be told to quit; it
        // is left detached (bounded: one hidden window).
        let Ok(Ok(tid)) = ready.recv_timeout(THREAD_TIMEOUT) else {
            return Err(InputError::Os(ERROR_TIMEOUT.0));
        };
        let this = Self {
            events,
            tid,
            exited: ready,
            handle: Some(handle),
            awake: Awake::default(),
        };
        // On failure `this` drops: WM_QUIT plus a bounded join.
        match this.exited.recv_timeout(THREAD_TIMEOUT) {
            Ok(Ok(_)) => Ok(this),
            Ok(Err(code)) => Err(InputError::Os(code)),
            Err(_) => Err(InputError::Os(ERROR_TIMEOUT.0)),
        }
    }
}

impl SessionEvents for WinSessionEvents {
    /// Queried live: an RDP takeover mid-run must refuse new `Enter`s
    /// and stop advertising INPUT, not only end the live session.
    fn remote_session(&self) -> bool {
        // SAFETY: `GetSystemMetrics` has no preconditions.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }

    fn events(&self) -> async_channel::Receiver<SessionEvent> {
        self.events.clone()
    }

    fn stay_on(&self, what: StayOn) {
        self.awake.set(what);
    }
}

impl Drop for WinSessionEvents {
    fn drop(&mut self) {
        // SAFETY: `tid` names our thread, kept unique by the open
        // `handle`; if its queue is already gone the post fails harmlessly.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        // The thread drops its sender only after teardown. One wedged
        // past the bound is detached, not joined: Drop never hangs.
        let exited = loop {
            match self.exited.recv_timeout(THREAD_TIMEOUT) {
                Ok(_) => {}
                Err(e) => break e == mpsc::RecvTimeoutError::Disconnected,
            }
        };
        if exited && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Thread body: queue, tid, window, WTS registration, pump, teardown.
/// `ready` is held to the end so its disconnect marks the exit.
fn run(ready: mpsc::Sender<Result<u32, u32>>, tx: async_channel::Sender<SessionEvent>) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is a live, writable MSG; the peek only forces the
    // thread message queue into existence before the tid goes out.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    SINK.with(|sink| {
        *sink.borrow_mut() = Some(Sink {
            mapper: EventMapper::default(),
            tx,
        })
    });

    let (hinst, hwnd, display) = match create_window() {
        Ok(created) => created,
        Err(code) => {
            let _ = ready.send(Err(code));
            return;
        }
    };
    let _ = ready.send(Ok(0));

    // GetMessageW returns 0 on WM_QUIT and -1 on error; both end the pump.
    // SAFETY: `msg` is a live, writable MSG; a `None` window retrieves
    // every message of this thread.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        // SAFETY: `msg` was just filled in by `GetMessageW`.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    if let Some(display) = display {
        // SAFETY: `display` came from `RegisterPowerSettingNotification`.
        let _ = unsafe { UnregisterPowerSettingNotification(display) };
    }
    // SAFETY: `hwnd` was registered above on this thread.
    let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
    destroy_window(hinst, hwnd);
    // Closes the engine's channel once every receiver clone is dropped.
    SINK.with(|sink| sink.borrow_mut().take());
}

/// Registers the class, creates the hidden window and registers it for
/// this session's notifications, plus (best effort) the console display
/// state. `Err` carries `GetLastError`.
fn create_window() -> Result<(HINSTANCE, HWND, Option<HPOWERNOTIFY>), u32> {
    // SAFETY: a null module name returns this executable's handle.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|_| last_error())?
        .into();
    let class = WNDCLASSW {
        lpfnWndProc: Some(session_wnd_proc),
        hInstance: hinst,
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised; the class name is static
    // and `session_wnd_proc` matches `WNDPROC`. A second instance finds
    // the class already registered, which is fine.
    if unsafe { RegisterClassW(&class) } == 0 && last_error() != ERROR_CLASS_ALREADY_EXISTS.0 {
        return Err(last_error());
    }
    // SAFETY: the class is registered; no parent makes it top-level (to
    // receive broadcasts), no WS_VISIBLE keeps it hidden and the tool
    // style keeps it off the taskbar. Destroyed on this thread below or
    // at the end of `run`.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            w!("yoink-session-events"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
    }
    .map_err(|_| last_error())?;
    // SAFETY: `hwnd` is a live window owned by this thread.
    if unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.is_err() {
        let code = last_error();
        destroy_window(hinst, hwnd);
        return Err(code);
    }
    // Best effort: without it Modern Standby sleep is missed, but lock
    // and classic suspend still arrive.
    // SAFETY: `hwnd` is a live window owned by this thread; the GUID is
    // a static constant.
    let display = unsafe {
        RegisterPowerSettingNotification(
            HANDLE(hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    }
    .ok();
    Ok((hinst, hwnd, display))
}

/// Destroys the window and unregisters the class. While another
/// instance's window still uses the class it lingers until that window
/// goes; a later `RegisterClassW` then finds it already registered.
fn destroy_window(hinst: HINSTANCE, hwnd: HWND) {
    // SAFETY: `hwnd` was created on this thread and is destroyed once.
    let _ = unsafe { DestroyWindow(hwnd) };
    // SAFETY: unregisters the class registered in `create_window`.
    let _ = unsafe { UnregisterClassW(CLASS, Some(hinst)) };
}

fn last_error() -> u32 {
    // SAFETY: `GetLastError` only reads thread-local state.
    unsafe { GetLastError() }.0
}

unsafe extern "system" fn session_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        // Only `Drop` ends this window: a stray WM_CLOSE (e.g. a
        // non-forced `taskkill`) must not silence lock/suspend events.
        if msg == WM_CLOSE {
            return LRESULT(0);
        }
        SINK.with(|sink| {
            if let Ok(mut sink) = sink.try_borrow_mut()
                && let Some(sink) = sink.as_mut()
                && let Some(event) =
                    if msg == WM_POWERBROADCAST && wparam.0 == PBT_POWERSETTINGCHANGE as usize {
                        // SAFETY: this message's `lparam`, live for the call.
                        unsafe { display_state(lparam) }.and_then(|v| sink.mapper.map_display(v))
                    } else {
                        sink.mapper.map(msg, wparam.0)
                    }
            {
                let _ = sink.tx.try_send(event);
            }
        });
        // Observe only: default processing answers WM_POWERBROADCAST
        // with TRUE and handles everything else.
        // SAFETY: forwards this message unchanged to the default proc.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }))
    .unwrap_or(LRESULT(0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    use windows::Win32::UI::WindowsAndMessaging::{WM_INPUT, WTS_SESSION_LOGON};

    #[test]
    fn maps_session_and_power_messages() {
        let table = [
            (
                WM_WTSSESSION_CHANGE,
                WTS_SESSION_LOCK,
                Some(SessionEvent::Locked),
            ),
            (
                WM_WTSSESSION_CHANGE,
                WTS_SESSION_UNLOCK,
                Some(SessionEvent::Unlocked),
            ),
            (
                WM_WTSSESSION_CHANGE,
                WTS_REMOTE_CONNECT,
                Some(SessionEvent::BecameRemote),
            ),
            (
                WM_WTSSESSION_CHANGE,
                WTS_CONSOLE_DISCONNECT,
                Some(SessionEvent::BecameRemote),
            ),
            (
                WM_WTSSESSION_CHANGE,
                WTS_REMOTE_DISCONNECT,
                Some(SessionEvent::BecameConsole),
            ),
            (
                WM_WTSSESSION_CHANGE,
                WTS_CONSOLE_CONNECT,
                Some(SessionEvent::BecameConsole),
            ),
            (
                WM_POWERBROADCAST,
                PBT_APMSUSPEND,
                Some(SessionEvent::Suspended),
            ),
            (
                WM_POWERBROADCAST,
                PBT_APMRESUMEAUTOMATIC,
                Some(SessionEvent::Resumed),
            ),
        ];
        for (msg, code, expected) in table {
            let mut mapper = EventMapper::default();
            assert_eq!(
                mapper.map(msg, code as usize),
                expected,
                "msg {msg:#x} code {code}"
            );
        }
    }

    #[test]
    fn ignores_unrelated_messages() {
        let mut mapper = EventMapper::default();
        for (msg, code) in [
            (WM_WTSSESSION_CHANGE, WTS_SESSION_LOGON),
            (WM_POWERBROADCAST, PBT_POWERSETTINGCHANGE),
            (WM_INPUT, WTS_SESSION_LOCK),
            (WM_CLOSE, 0),
        ] {
            assert_eq!(mapper.map(msg, code as usize), None);
        }
        // A wparam beyond u32 is no notification code.
        assert_eq!(mapper.map(WM_WTSSESSION_CHANGE, usize::MAX), None);
    }

    #[test]
    fn resume_pair_reports_once_per_suspend() {
        let mut mapper = EventMapper::default();
        let mut feed = |code| mapper.map(WM_POWERBROADCAST, code as usize);
        // A resume with no suspend seen still reports.
        assert_eq!(feed(PBT_APMRESUMESUSPEND), Some(SessionEvent::Resumed));
        assert_eq!(feed(PBT_APMSUSPEND), Some(SessionEvent::Suspended));
        assert_eq!(feed(PBT_APMRESUMEAUTOMATIC), Some(SessionEvent::Resumed));
        assert_eq!(feed(PBT_APMRESUMESUSPEND), None);
        assert_eq!(feed(PBT_APMRESUMEAUTOMATIC), None);
        // The next sleep re-arms it.
        assert_eq!(feed(PBT_APMSUSPEND), Some(SessionEvent::Suspended));
        assert_eq!(feed(PBT_APMRESUMESUSPEND), Some(SessionEvent::Resumed));
    }

    #[test]
    fn display_off_on_maps_to_suspend_resume() {
        let mut mapper = EventMapper::default();
        // The state sent at registration (on, nothing suspended) and
        // dimming are not events.
        assert_eq!(mapper.map_display(1), None);
        assert_eq!(mapper.map_display(2), None);
        assert_eq!(mapper.map_display(0), Some(SessionEvent::Suspended));
        assert_eq!(mapper.map_display(1), Some(SessionEvent::Resumed));
        assert_eq!(mapper.map_display(1), None);
        // A classic resume after display-off folds with the display-on.
        assert_eq!(mapper.map_display(0), Some(SessionEvent::Suspended));
        assert_eq!(
            mapper.map(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC as usize),
            Some(SessionEvent::Resumed)
        );
        assert_eq!(mapper.map_display(1), None);
    }

    /// A broadcast laid out like the real one: the header, then
    /// `DataLength` bytes starting at `Data`.
    fn broadcast(guid: windows::core::GUID, len: u32, value: u32) -> Vec<u8> {
        let data_at = std::mem::offset_of!(POWERBROADCAST_SETTING, Data);
        let mut buf = vec![0u8; data_at + 8];
        let header = POWERBROADCAST_SETTING {
            PowerSetting: guid,
            DataLength: len,
            Data: [0],
        };
        // SAFETY (test): copies the header's bytes before `Data`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                std::ptr::from_ref(&header).cast::<u8>(),
                buf.as_mut_ptr(),
                data_at,
            );
        }
        buf[data_at..data_at + 4].copy_from_slice(&value.to_le_bytes());
        buf
    }

    #[test]
    fn display_state_reads_only_the_console_display_setting() {
        let read = |buf: &[u8]| unsafe { display_state(LPARAM(buf.as_ptr() as isize)) };
        assert_eq!(read(&broadcast(GUID_CONSOLE_DISPLAY_STATE, 4, 1)), Some(1));
        assert_eq!(read(&broadcast(GUID_CONSOLE_DISPLAY_STATE, 4, 0)), Some(0));
        assert_eq!(read(&broadcast(GUID_CONSOLE_DISPLAY_STATE, 1, 1)), None);
        assert_eq!(read(&broadcast(windows::core::GUID::zeroed(), 4, 0)), None);
        assert_eq!(unsafe { display_state(LPARAM(0)) }, None);
    }

    /// Creates the real window and WTS registration, then tears both
    /// down: no events arrive and the channel closes with the thread.
    #[test]
    fn constructs_and_drops_cleanly() {
        let session = WinSessionEvents::new().expect("session events window");
        let events = session.events();
        assert!(events.try_recv().is_err());
        drop(session);
        assert!(events.is_closed());
    }
}
