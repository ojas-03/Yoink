//! [`CursorPresenter`] for Windows (phase-3 §1.6, ADR 0001 decision 3).
//!
//! While `Remote` a small topmost, layered, no-activate shim window sits
//! under the hardware cursor on its own thread; its class cursor is
//! fully transparent, so the cursor vanishes wherever the shim is. The
//! window belongs to this process, so it dies with it — a crash cannot
//! strand a hidden cursor, which is why `SetSystemCursor` is never used.
//!
//! The shim is not `WS_EX_TRANSPARENT`: a window that does not hit-test
//! never gets `WM_SETCURSOR`, so its class cursor would not apply.
//! Clicks cannot reach it anyway — the shim only shows while capture is
//! swallowing with a fresh engine heartbeat ([`shim_wanted`]), the same
//! condition under which the hooks eat every button. If the engine
//! stalls, the shim hides itself within the I1 window even though
//! nobody calls `show_at`.
//!
//! The lifecycle ([`ShimLifecycle`]) is generic over the OS calls so its
//! idempotence and fail-open rules are tested without a desktop.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, ERROR_TIMEOUT, GetLastError, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCursor, CreateWindowExW, DefWindowProcW, DestroyCursor, DestroyWindow, DispatchMessageW,
    GetCursorPos, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MSG, MsgWaitForMultipleObjects,
    PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostMessageW, QS_ALLINPUT, RegisterClassW, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SetCursorPos, SetLayeredWindowAttributes,
    SetWindowPos, ShowWindow, TranslateMessage, WM_APP, WM_MOUSEACTIVATE, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use yoink_layout::PxPoint;
use yoink_platform::{CursorPresenter, InputError};

use super::inject;
use super::picture::StandIn;
use super::state::{self, STATE, SharedState, WATCHDOG_MS};
use super::watchdog::swallow_permitted;

/// The shim's class name.
const SHIM_CLASS: PCWSTR = w!("Yoink.CursorShim");
/// Side of the square shim, centred on the cursor hotspot. Only the
/// hotspot decides which window's cursor applies.
const SHIM_SIZE: i32 = 32;
/// Opacity out of 255: invisible, yet unlike `0` still hit-tested, so
/// the class cursor applies over it.
const SHIM_ALPHA: u8 = 1;
/// Upper bound between two follow steps.
const FOLLOW_MS: u32 = 8;
/// Follow steps between re-asserting `HWND_TOPMOST` on a still cursor,
/// so another topmost window cannot settle above the shim (~250 ms).
const TOPMOST_EVERY: u32 = 32;
/// How long `hide` waits for the shim thread to come up.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Posted to the shim to make it re-follow at once (after `park`) or to
/// notice its stop flag.
const WM_SHIM_WAKE: u32 = WM_APP + 1;

/// Whether the shim should be on screen: capture swallows and the
/// engine heartbeat is fresh — the condition under which the hooks
/// themselves swallow (I1). Pure over the state block.
fn shim_wanted(state: &SharedState, now_ms: u64) -> bool {
    state.swallowing() && swallow_permitted(state.heartbeat_ms(), now_ms, WATCHDOG_MS)
}

/// The centre of a monitor's work area — the park spot, away from the
/// screen edges, hot corners and an auto-hide taskbar.
fn work_centre(left: i32, top: i32, right: i32, bottom: i32) -> PxPoint {
    PxPoint {
        x: left + (right - left) / 2,
        y: top + (bottom - top) / 2,
    }
}

/// The OS half of [`ShimLifecycle`].
trait ShimOs {
    /// A live shim; dropping it destroys the window (I10).
    type Shim;
    /// Brings a shim up.
    fn spawn(&mut self) -> Result<Self::Shim, InputError>;
    /// Moves the hardware cursor.
    fn set_cursor(&mut self, at: PxPoint) -> Result<(), InputError>;
    /// The same while the hooks keep what the own hand does. What lies there hears of
    /// it.
    fn move_cursor(&mut self, at: PxPoint) -> Result<(), InputError>;
    /// Tells the hook whether the hidden cursor is parked.
    fn set_parked(&mut self, parked: bool);
    /// Where the hardware cursor is, if Windows tells.
    fn cursor(&mut self) -> Option<PxPoint>;
    /// Where `park` moves the cursor.
    fn park_point(&mut self) -> Result<PxPoint, InputError>;
    /// Makes the shim catch up with the cursor now.
    fn wake(shim: &Self::Shim);
    /// Makes Windows re-evaluate the cursor shape now. Best effort.
    fn refresh_shape(&mut self);
    /// What keeps a lent cursor out of sight, with a picture of it.
    type StandIn;
    fn stand_in(&mut self) -> Result<Self::StandIn, InputError>;
    /// Whether the cursor is out of sight already.
    fn lend(stand_in: &Self::StandIn, at: Option<PxPoint>) -> bool;
    /// It is seen again; in a moment, when it is under a new shim.
    fn back(stand_in: &Self::StandIn, under_shim: bool);
}

/// The presenter's lifecycle: `hidden` exactly while a shim lives.
/// Every call is idempotent and valid from either state.
struct ShimLifecycle<O: ShimOs> {
    os: O,
    shim: Option<O::Shim>,
    /// There from the first time on that the cursor is lent.
    stand_in: Option<O::StandIn>,
}

impl<O: ShimOs> ShimLifecycle<O> {
    fn new(os: O) -> Self {
        Self {
            os,
            shim: None,
            stand_in: None,
        }
    }

    fn hidden(&self) -> bool {
        self.shim.is_some()
    }

    /// Brings the shim up unless it already is; a failed spawn leaves
    /// the cursor visible.
    fn hide(&mut self) -> Result<(), InputError> {
        if self.shim.is_none() {
            self.shim = Some(self.os.spawn()?);
        }
        Ok(())
    }

    /// Destroys the shim first — fail-open: even if the cursor cannot be
    /// moved (secure desktop) it is never left hidden — then places the
    /// cursor.
    fn show_at(&mut self, at: PxPoint) -> Result<(), InputError> {
        self.shim = None;
        if let Some(stand_in) = &self.stand_in {
            O::back(stand_in, false);
        }
        self.os.set_parked(false);
        self.os.set_cursor(at)?;
        // The shape is only re-evaluated on the next mouse event, so a
        // still cursor stayed invisible until moved (alpha finding).
        self.os.refresh_shape();
        Ok(())
    }

    /// Parks a hidden cursor; a visible one is left where the user put
    /// it.
    fn park(&mut self) -> Result<(), InputError> {
        let Some(shim) = &self.shim else {
            return Ok(());
        };
        let to = self.os.park_point()?;
        // Parked already, give or take what the hand did meanwhile. The
        // hook tells no short jump from a push of the hand.
        let there = self
            .os
            .cursor()
            .is_some_and(|at| state::apart(at, to) < state::JUMP_MIN_PX);
        if !there {
            self.os.set_cursor(to)?;
        }
        self.os.set_parked(true);
        O::wake(shim);
        Ok(())
    }

    /// Out of sight everywhere, with a picture at `at`. The shim must not lie over the
    /// window that the cursor works in, and goes as soon as it is not needed.
    fn lend(&mut self, at: Option<PxPoint>) -> Result<bool, InputError> {
        if self.stand_in.is_none() {
            self.stand_in = Some(self.os.stand_in()?);
        }
        let hidden = self.stand_in.as_ref().is_some_and(|it| O::lend(it, at));
        if hidden && self.shim.take().is_some() {
            self.os.set_parked(false);
        }
        Ok(hidden)
    }

    /// The other way round. A cursor that its user has on another PC is under the shim
    /// before it would be seen.
    fn take_back(&mut self, at: Option<PxPoint>) -> Result<(), InputError> {
        let there = match at {
            Some(at) => self.os.move_cursor(at),
            None => self.hide().and_then(|()| self.park()),
        };
        if let Some(stand_in) = &self.stand_in {
            O::back(stand_in, at.is_none());
        }
        there
    }
}

/// The real OS calls.
struct Win32;

impl ShimOs for Win32 {
    type Shim = ShimThread;

    fn spawn(&mut self) -> Result<ShimThread, InputError> {
        ShimThread::spawn().map_err(InputError::Os)
    }

    fn set_cursor(&mut self, at: PxPoint) -> Result<(), InputError> {
        if let Some(from) = self.cursor() {
            STATE.note_jump(from, at, state::now_ms());
        }
        // SAFETY: plain setter; coordinates are physical pixels under
        // per-monitor-V2 DPI awareness.
        unsafe { SetCursorPos(at.x, at.y) }.map_err(|e| InputError::Os(e.code().0 as u32))
    }

    fn move_cursor(&mut self, at: PxPoint) -> Result<(), InputError> {
        if let Some(from) = self.cursor() {
            STATE.note_jump(from, at, state::now_ms());
        }
        inject::move_cursor(at)
    }

    fn set_parked(&mut self, parked: bool) {
        STATE.set_parked(parked);
    }

    fn cursor(&mut self) -> Option<PxPoint> {
        let mut pt = POINT::default();
        // SAFETY: `pt` is a live, writable POINT. Fails on a secure
        // desktop.
        unsafe { GetCursorPos(&mut pt) }.ok()?;
        Some(PxPoint { x: pt.x, y: pt.y })
    }

    fn refresh_shape(&mut self) {
        refresh_shape();
    }

    fn park_point(&mut self) -> Result<PxPoint, InputError> {
        let mut pt = POINT::default();
        // SAFETY: `pt` is a live, writable POINT.
        unsafe { GetCursorPos(&mut pt) }.map_err(|e| InputError::Os(e.code().0 as u32))?;
        // SAFETY: `MonitorFromPoint` has no preconditions; NEAREST always
        // yields a monitor.
        let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a live MONITORINFO whose `cbSize` is set.
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            // SAFETY: `GetLastError` only reads thread-local state.
            return Err(InputError::Os(unsafe { GetLastError() }.0));
        }
        let rc = info.rcWork;
        Ok(work_centre(rc.left, rc.top, rc.right, rc.bottom))
    }

    fn wake(shim: &ShimThread) {
        shim.wake();
    }

    type StandIn = StandIn;

    fn stand_in(&mut self) -> Result<StandIn, InputError> {
        StandIn::spawn().map_err(InputError::Os)
    }

    fn lend(stand_in: &StandIn, at: Option<PxPoint>) -> bool {
        stand_in.lend(at)
    }

    fn back(stand_in: &StandIn, under_shim: bool) {
        stand_in.back(under_shim);
    }
}

/// Makes Windows pick the cursor's shape anew, which it only does on a
/// mouse event. Best effort.
fn refresh_shape() {
    // A tagged zero-length relative move: the hooks skip Yoink's own
    // injections and the raw sink drops zero deltas, so nothing but
    // the cursor shape notices it.
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_MOVE,
                dwExtraInfo: state::INJECT_MAGIC,
                ..Default::default()
            },
        },
    };
    // SAFETY: one fully initialised INPUT; the size is its own.
    let _ = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
}

/// The Win32 [`CursorPresenter`] (phase-3 §1.6): the shim window on its
/// own thread while hidden, nothing while shown. Dropping it destroys
/// the shim (I10).
pub struct WinCursorPresenter(ShimLifecycle<Win32>);

impl WinCursorPresenter {
    /// A presenter with the cursor shown.
    pub fn new() -> Self {
        Self(ShimLifecycle::new(Win32))
    }
}

impl Default for WinCursorPresenter {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WinCursorPresenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinCursorPresenter")
            .field("hidden", &self.0.hidden())
            .finish()
    }
}

impl CursorPresenter for WinCursorPresenter {
    fn hide(&mut self) -> Result<(), InputError> {
        self.0.hide()
    }

    fn show_at(&mut self, at: PxPoint) -> Result<(), InputError> {
        self.0.show_at(at)
    }

    fn park(&mut self) -> Result<(), InputError> {
        self.0.park()
    }

    fn lend(&mut self, at: Option<PxPoint>) -> Result<bool, InputError> {
        self.0.lend(at)
    }

    fn move_picture(&mut self, at: PxPoint) {
        if let Some(stand_in) = &self.0.stand_in {
            stand_in.move_to(at);
        }
    }

    fn take_back(&mut self, at: Option<PxPoint>) -> Result<(), InputError> {
        self.0.take_back(at)
    }
}

/// Owns the shim thread and its window. Dropping it stops the thread,
/// which destroys the window before it exits.
#[derive(Debug)]
struct ShimThread {
    /// The shim window, as an integer: `HWND` is not `Send`.
    hwnd: isize,
    /// Tells the thread to tear down.
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ShimThread {
    /// Starts the thread and waits until the (still hidden) window
    /// exists. `Err` carries `GetLastError`.
    fn spawn() -> Result<Self, u32> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("yoink-cursor-shim".to_string())
            .spawn(move || run(&tx, &flag))
            .map_err(|e| e.raw_os_error().map_or(ERROR_TIMEOUT.0, |c| c as u32))?;
        match rx.recv_timeout(SPAWN_TIMEOUT) {
            Ok(Ok(hwnd)) => Ok(Self {
                hwnd,
                stop,
                handle: Some(handle),
            }),
            Ok(Err(code)) => {
                let _ = handle.join();
                Err(code)
            }
            // Stalled mid-setup: the flag makes it destroy whatever it
            // still creates; detached so `hide` never hangs.
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                Err(ERROR_TIMEOUT.0)
            }
        }
    }

    /// Wakes the follow loop: it re-follows, or notices its stop flag.
    fn wake(&self) {
        // SAFETY: posting to a window this thread created; a window that
        // is already gone fails the post harmlessly.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as _)),
                WM_SHIM_WAKE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

impl Drop for ShimThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Registers the shim class once per process. Its transparent cursor
/// lives as long as the class — the process — so it is never freed.
fn ensure_class(hinst: HINSTANCE) -> Result<(), u32> {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.load(Ordering::SeqCst) {
        return Ok(());
    }
    // A 32x32 AND mask of 1s over an XOR mask of 0s: every pixel shows
    // the screen beneath.
    let and = [0xFFu8; 128];
    let xor = [0u8; 128];
    // SAFETY: both masks are 32x32 1-bpp buffers that outlive the call.
    let cursor = unsafe {
        CreateCursor(
            Some(hinst),
            0,
            0,
            32,
            32,
            and.as_ptr().cast(),
            xor.as_ptr().cast(),
        )
    }
    .map_err(|e| e.code().0 as u32)?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(shim_wnd_proc),
        hInstance: hinst,
        hCursor: cursor,
        lpszClassName: SHIM_CLASS,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised; the name is static and
    // `shim_wnd_proc` matches `WNDPROC`.
    if unsafe { RegisterClassW(&class) } == 0 {
        // SAFETY: `GetLastError` only reads thread-local state.
        let code = unsafe { GetLastError() };
        // SAFETY: the cursor was created above and no class owns it.
        let _ = unsafe { DestroyCursor(cursor) };
        // A racing registration won: its class is identical.
        if code != ERROR_CLASS_ALREADY_EXISTS {
            return Err(code.0);
        }
    }
    REGISTERED.store(true, Ordering::SeqCst);
    Ok(())
}

/// Creates the hidden shim window on the calling thread.
fn create_window() -> Result<HWND, u32> {
    let last_error = || {
        // SAFETY: `GetLastError` only reads thread-local state.
        unsafe { GetLastError() }.0
    };
    // SAFETY: a null module name returns this executable's handle.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|_| last_error())?
        .into();
    ensure_class(hinst)?;
    // SAFETY: the class is registered; created without WS_VISIBLE, so
    // nothing shows until the follow step decides it should. Destroyed
    // by `run` on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            SHIM_CLASS,
            w!("yoink-cursor-shim"),
            WS_POPUP,
            0,
            0,
            SHIM_SIZE,
            SHIM_SIZE,
            None,
            None,
            Some(hinst),
            None,
        )
    }
    .map_err(|_| last_error())?;
    // SAFETY: `hwnd` is live and layered.
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), SHIM_ALPHA, LWA_ALPHA) }.is_err() {
        let code = last_error();
        // SAFETY: created above on this thread, destroyed once.
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(code);
    }
    Ok(hwnd)
}

/// The shim thread: create, then follow until stopped.
fn run(ready: &mpsc::Sender<Result<isize, u32>>, stop: &AtomicBool) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is live and writable; the peek creates the queue.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    let hwnd = match create_window() {
        Ok(hwnd) => hwnd,
        Err(code) => {
            let _ = ready.send(Err(code));
            return;
        }
    };
    let _ = ready.send(Ok(hwnd.0 as isize));
    let mut follow = Follow::default();
    while !stop.load(Ordering::SeqCst) {
        follow.step(hwnd);
        // SAFETY: no handles; returns on any queued message or after
        // `FOLLOW_MS`.
        let _ = unsafe { MsgWaitForMultipleObjects(None, false, FOLLOW_MS, QS_ALLINPUT) };
        // SAFETY: `msg` is live and writable; it is dispatched only
        // after `PeekMessageW` filled it in.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }
    // SAFETY: created on this thread and destroyed exactly once (I10).
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// The follow loop's memory between steps.
#[derive(Debug, Default)]
struct Follow {
    visible: bool,
    at: Option<(i32, i32)>,
    steps: u32,
}

impl Follow {
    /// Shows the shim under the cursor while [`shim_wanted`], hides it
    /// otherwise.
    fn step(&mut self, hwnd: HWND) {
        if !shim_wanted(&STATE, state::now_ms()) {
            if self.visible {
                // SAFETY: `hwnd` is the live shim owned by this thread.
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
                self.visible = false;
            }
            return;
        }
        let mut pt = POINT::default();
        // SAFETY: `pt` is a live, writable POINT. Fails on a secure
        // desktop, where there is nothing to follow.
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return;
        }
        self.steps = self.steps.wrapping_add(1);
        let moved = self.at != Some((pt.x, pt.y));
        if !moved && self.visible && !self.steps.is_multiple_of(TOPMOST_EVERY) {
            return;
        }
        // SAFETY: `hwnd` is the live shim owned by this thread.
        let placed = unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                pt.x - SHIM_SIZE / 2,
                pt.y - SHIM_SIZE / 2,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
        if placed.is_err() {
            return;
        }
        self.at = Some((pt.x, pt.y));
        if !self.visible {
            self.visible = true;
            // A still cursor only picks up the shim's class cursor on the
            // next mouse event. Setting the position read above would send
            // one too, but the engine may have moved the cursor since: it
            // would jump back, and to the hook that is a push of the hand.
            refresh_shape();
        }
    }
}

unsafe extern "system" fn shim_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| match msg {
        // Never take focus from the app the user is in.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // Handled by the loop after the dispatch.
        WM_SHIM_WAKE => LRESULT(0),
        // SAFETY: default processing — including `WM_SETCURSOR`, which
        // applies the transparent class cursor.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }))
    .unwrap_or(LRESULT(0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::cell::RefCell;
    use std::rc::Rc;

    use yoink_platform::CaptureMode;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Spawn,
        Destroy,
        SetCursor(PxPoint),
        ParkPoint,
        Wake,
        Refresh,
        /// To the stand-in: hide it, with a picture here, or show it again.
        Lend(Option<PxPoint>),
        Back(bool),
    }

    const PARK: PxPoint = PxPoint { x: 960, y: 520 };

    /// Records every OS call; `fail_*` script errors.
    #[derive(Default, Clone)]
    struct FakeOs {
        log: Rc<RefCell<Vec<Call>>>,
        fail_spawn: Rc<RefCell<bool>>,
        fail_set: Rc<RefCell<bool>>,
        parked: Rc<RefCell<bool>>,
        cursor: Rc<RefCell<PxPoint>>,
        /// The stand-in has it out of sight.
        hidden: Rc<RefCell<bool>>,
    }

    impl FakeOs {
        fn take(&self) -> Vec<Call> {
            std::mem::take(&mut self.log.borrow_mut())
        }
    }

    /// The cursor is parked when the other PC is asked and again when it
    /// says yes. The hand moved it a little in between; a second jump at
    /// that moment looks like a push of the hand to the hook, and sent
    /// the cursor straight back home (measured on two PCs).
    #[test]
    fn a_parked_cursor_is_not_moved_again() {
        let os = FakeOs::default();
        let mut shim = ShimLifecycle::new(os.clone());
        shim.hide().unwrap();
        shim.park().unwrap();
        assert!(os.take().contains(&Call::SetCursor(PARK)));
        let beside = |dx| PxPoint {
            x: PARK.x + dx,
            ..PARK
        };
        *os.cursor.borrow_mut() = beside(89);
        shim.park().unwrap();
        assert!(!os.take().contains(&Call::SetCursor(PARK)));
        assert!(*os.parked.borrow());
        // A slow answer to a quick hand: too close to an edge by now.
        *os.cursor.borrow_mut() = beside(-300);
        shim.park().unwrap();
        assert!(os.take().contains(&Call::SetCursor(PARK)));
    }

    /// The hook may lead only while nobody else moves the cursor and no
    /// screen edge cuts its movements short.
    #[test]
    fn the_hook_leads_only_while_the_cursor_is_parked() {
        let os = FakeOs::default();
        let mut shim = ShimLifecycle::new(os.clone());
        shim.hide().unwrap();
        assert!(!*os.parked.borrow());
        shim.park().unwrap();
        assert!(*os.parked.borrow());
        // A visitor needs the cursor, or it comes home.
        shim.show_at(PxPoint { x: 5, y: 5 }).unwrap();
        assert!(!*os.parked.borrow());
        // Nothing to park while it is visible.
        shim.park().unwrap();
        assert!(!*os.parked.borrow());
    }

    struct FakeShim(Rc<RefCell<Vec<Call>>>);

    impl Drop for FakeShim {
        fn drop(&mut self) {
            self.0.borrow_mut().push(Call::Destroy);
        }
    }

    impl ShimOs for FakeOs {
        type Shim = FakeShim;

        fn spawn(&mut self) -> Result<FakeShim, InputError> {
            if *self.fail_spawn.borrow() {
                return Err(InputError::Os(5));
            }
            self.log.borrow_mut().push(Call::Spawn);
            Ok(FakeShim(Rc::clone(&self.log)))
        }

        fn set_cursor(&mut self, at: PxPoint) -> Result<(), InputError> {
            if *self.fail_set.borrow() {
                return Err(InputError::Os(5));
            }
            self.log.borrow_mut().push(Call::SetCursor(at));
            *self.cursor.borrow_mut() = at;
            Ok(())
        }

        fn move_cursor(&mut self, at: PxPoint) -> Result<(), InputError> {
            self.set_cursor(at)
        }

        fn set_parked(&mut self, parked: bool) {
            *self.parked.borrow_mut() = parked;
        }

        fn cursor(&mut self) -> Option<PxPoint> {
            Some(*self.cursor.borrow())
        }

        fn park_point(&mut self) -> Result<PxPoint, InputError> {
            self.log.borrow_mut().push(Call::ParkPoint);
            Ok(PARK)
        }

        fn wake(shim: &FakeShim) {
            shim.0.borrow_mut().push(Call::Wake);
        }

        fn refresh_shape(&mut self) {
            self.log.borrow_mut().push(Call::Refresh);
        }

        type StandIn = Self;

        fn stand_in(&mut self) -> Result<Self, InputError> {
            Ok(self.clone())
        }

        fn lend(stand_in: &Self, at: Option<PxPoint>) -> bool {
            stand_in.log.borrow_mut().push(Call::Lend(at));
            *stand_in.hidden.borrow()
        }

        fn back(stand_in: &Self, under_shim: bool) {
            stand_in.log.borrow_mut().push(Call::Back(under_shim));
        }
    }

    /// The shim goes when the cursor is out of sight without it, and is there again
    /// before the cursor would be seen.
    #[test]
    fn a_hidden_cursor_is_never_seen_when_it_is_lent() {
        let os = FakeOs::default();
        let mut p = ShimLifecycle::new(os.clone());
        p.hide().unwrap();
        p.park().unwrap();
        os.take();
        assert!(!p.lend(None).unwrap());
        assert_eq!(os.take(), [Call::Lend(None)]);
        assert!(p.hidden() && *os.parked.borrow());
        *os.hidden.borrow_mut() = true;
        assert!(p.lend(None).unwrap());
        assert_eq!(os.take(), [Call::Lend(None), Call::Destroy]);
        assert!(!*os.parked.borrow());
        *os.cursor.borrow_mut() = PxPoint { x: 5, y: 5 };
        p.take_back(None).unwrap();
        let shim = [Call::Spawn, Call::ParkPoint, Call::SetCursor(PARK)];
        let back = [Call::Wake, Call::Back(true)];
        assert_eq!(os.take(), [&shim[..], &back].concat());
        assert!(*os.parked.borrow());
    }

    /// The one that its user has here is back at its place before it is seen again.
    #[test]
    fn a_lent_cursor_comes_back_to_its_place() {
        let os = FakeOs::default();
        let mut p = ShimLifecycle::new(os.clone());
        let mine = PxPoint { x: 700, y: 400 };
        *os.hidden.borrow_mut() = true;
        assert!(p.lend(Some(mine)).unwrap());
        p.take_back(Some(mine)).unwrap();
        let wanted = [
            Call::Lend(Some(mine)),
            Call::SetCursor(mine),
            Call::Back(false),
        ];
        assert_eq!(os.take(), wanted);
        // The secure desktop: it cannot be moved, but nobody loses it.
        p.lend(Some(mine)).unwrap();
        os.take();
        *os.fail_set.borrow_mut() = true;
        p.take_back(Some(mine)).unwrap_err();
        assert!(os.take().contains(&Call::Back(false)));
    }

    #[test]
    fn shim_show_hide_lifecycle_pure_state() {
        let os = FakeOs::default();
        let mut p = ShimLifecycle::new(os.clone());
        let exit = PxPoint { x: 1919, y: 400 };

        // Shown: park leaves a visible cursor alone.
        p.park().unwrap();
        assert_eq!(os.take(), []);

        // hide is idempotent: one shim however often it is asked.
        p.hide().unwrap();
        p.hide().unwrap();
        assert!(p.hidden());
        assert_eq!(os.take(), [Call::Spawn]);

        // Hidden: park moves the cursor and the shim catches up.
        p.park().unwrap();
        assert_eq!(
            os.take(),
            [Call::ParkPoint, Call::SetCursor(PARK), Call::Wake]
        );

        // show_at tears the shim down before placing the cursor.
        p.show_at(exit).unwrap();
        assert!(!p.hidden());
        assert_eq!(
            os.take(),
            [Call::Destroy, Call::SetCursor(exit), Call::Refresh]
        );

        // Repeated show_at only places the cursor again.
        p.show_at(exit).unwrap();
        assert_eq!(os.take(), [Call::SetCursor(exit), Call::Refresh]);

        // A second session spawns a fresh shim.
        p.hide().unwrap();
        assert_eq!(os.take(), [Call::Spawn]);
    }

    #[test]
    fn failures_leave_the_cursor_visible() {
        let os = FakeOs::default();
        let mut p = ShimLifecycle::new(os.clone());

        // A failed spawn reports and stays shown; the next hide retries.
        *os.fail_spawn.borrow_mut() = true;
        assert_eq!(p.hide(), Err(InputError::Os(5)));
        assert!(!p.hidden());
        *os.fail_spawn.borrow_mut() = false;
        p.hide().unwrap();
        assert_eq!(os.take(), [Call::Spawn]);

        // The cursor cannot be moved (secure desktop): the shim still
        // goes — a hidden cursor is never stranded.
        *os.fail_set.borrow_mut() = true;
        assert_eq!(p.show_at(PxPoint { x: 1, y: 1 }), Err(InputError::Os(5)));
        assert!(!p.hidden());
        assert_eq!(os.take(), [Call::Destroy]);
    }

    #[test]
    fn dropping_the_presenter_destroys_the_shim() {
        let os = FakeOs::default();
        let mut p = ShimLifecycle::new(os.clone());
        p.hide().unwrap();
        os.take();
        drop(p);
        assert_eq!(os.take(), [Call::Destroy]);
    }

    #[test]
    fn shim_shows_only_while_swallow_is_live() {
        let state = SharedState::new();
        state.beat(1_000);
        // Observe: never shown.
        assert!(!shim_wanted(&state, 1_000));
        state.set_mode(CaptureMode::Swallow);
        assert!(shim_wanted(&state, 1_000 + WATCHDOG_MS - 1));
        // I1: a stalled engine hides the shim even while swallow is set.
        assert!(!shim_wanted(&state, 1_000 + WATCHDOG_MS));
        // The panic hotkey's in-callback clear hides it at once.
        state.beat(5_000);
        state.clear_swallow();
        assert!(!shim_wanted(&state, 5_000));
    }

    #[test]
    fn park_point_is_the_work_area_centre() {
        assert_eq!(work_centre(0, 0, 1920, 1040), PxPoint { x: 960, y: 520 });
        assert_eq!(
            work_centre(-1920, -200, 0, 880),
            PxPoint { x: -960, y: 340 }
        );
    }

    #[test]
    fn real_shim_thread_spawns_and_tears_down() {
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;

        // No interactive desktop (some CI sessions): nothing to test.
        let Ok(shim) = ShimThread::spawn() else {
            return;
        };
        let hwnd = HWND(shim.hwnd as _);
        // SAFETY: `IsWindow` accepts any handle value.
        assert!(unsafe { IsWindow(Some(hwnd)) }.as_bool());
        shim.wake();
        drop(shim);
        // SAFETY: as above.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        // The class is registered once; a second shim reuses it.
        let again = ShimThread::spawn().unwrap();
        drop(again);
    }
}
