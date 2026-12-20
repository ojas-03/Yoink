//! [`TopologyOverlay`] for Windows: the strip mini-map — a thin pill
//! of circles, one per room member device, shown while this PC shares
//! input either way (`Entering`, `Remote` or `ControlledBy`). The
//! circle whose device's screen holds the real cursor draws filled in
//! that device's palette colour; the rest are muted outlines.
//!
//! Same rules as the session badge: a topmost, layered (semi-
//! transparent), click-through (`WS_EX_TRANSPARENT`) utility window on
//! its own `yoink-topology-overlay` thread with its own message pump,
//! so it paints whether or not the main window is hidden in the tray.
//! Every call is best-effort and non-blocking: the wanted dots,
//! placement and visibility live in one shared state the window thread
//! re-reads on each wake — the last write wins however posts
//! interleave. The lifecycle ([`OverlayLifecycle`]) is generic over the
//! OS half so its idempotence is tested without a desktop.
//!
//! The strip draws only device identities and which screen holds the
//! cursor — never input itself.

use std::cell::RefCell;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, ERROR_TIMEOUT, GetLastError, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, CreateSolidBrush, DC_BRUSH, DC_PEN, DEFAULT_GUI_FONT, DEVMODEW,
    DISPLAY_DEVICEW, DeleteObject, ENUM_CURRENT_SETTINGS, Ellipse, EndPaint, EnumDisplayDevicesW,
    EnumDisplaySettingsW, FillRect, GetMonitorInfoW, GetStockObject, HDC, HGDIOBJ, InvalidateRect,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, NULL_BRUSH, NULL_PEN, PAINTSTRUCT,
    Polygon, SelectObject, SetBkMode, SetDCBrushColor, SetDCPenColor, SetTextColor, SetWindowRgn,
    TextOutW,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    HTTRANSPARENT, HWND_TOPMOST, IsWindowVisible, KillTimer, LWA_ALPHA, MA_NOACTIVATE, MSG,
    PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, RegisterClassW, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};
use windows::core::{PCWSTR, w};

use yoink_platform::{GuestSprite, InputError, MapPlacement, StripDot, TopologyOverlay};

/// The overlay's class name.
const OVERLAY_CLASS: PCWSTR = w!("Yoink.TopologyOverlay");
/// The guest-cursor sprite's class name (phase-3b §P3b-C).
const GUEST_CLASS: PCWSTR = w!("Yoink.GuestSprite");
/// Opacity out of 255: readable, yet the screen shows through.
const OVERLAY_ALPHA: u8 = 224;
/// Pill background (`0x00BBGGRR`).
const OVERLAY_FILL: COLORREF = COLORREF(0x0024_2020);
/// An unlit circle's muted outline.
const UNLIT_INK: COLORREF = COLORREF(0x0090_9090);
/// Strip geometry in 96-dpi pixels, scaled by the monitor's DPI.
const STRIP_H: i32 = 28;
/// One circle's diameter.
const CIRCLE_D: i32 = 14;
/// The gap between circles.
const STRIP_GAP: i32 = 8;
/// The inset from each pill end to the nearest circle.
const STRIP_PAD: i32 = 8;
/// Top-centre placement drops this far below the work area's top —
/// under the "controlled by" badge that already sits there.
const MAP_TOP: i32 = 56;
/// Left-middle placement keeps this far off the work area's left edge.
const EDGE_GAP: i32 = 16;
/// Bound on startup and on the teardown wait in `Drop`.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);
/// Posted after the wanted state changes: re-read it and apply it.
const WM_OVERLAY_UPDATE: u32 = WM_APP + 2;
/// While shown, `HWND_TOPMOST` is re-asserted this often so another
/// topmost window cannot settle above the strip for long.
const TOPMOST_TIMER: usize = 1;
const TOPMOST_MS: u32 = 1_000;
/// Steps the guest sprites toward their newest positions while any of
/// them is still chasing — a sprite eases instead of snapping, so the
/// per-datagram updates read as continuous motion.
const GUEST_SMOOTH_TIMER: usize = 2;
const GUEST_SMOOTH_MS: u32 = 8;
/// Tween steps below this would outpace any shipping display (250 Hz)
/// and just burn timer wakeups.
const GUEST_SMOOTH_FLOOR_MS: u32 = 4;

/// The highest refresh rate across the session's displays, via each
/// adapter's current mode (`EnumDisplaySettings`). 60 on any failure:
/// the clamp keeps the classic pacing.
fn max_refresh_hz() -> u32 {
    let mut hz = 60u32;
    for i in 0..32u32 {
        let mut dd = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `dd` is sized and cleared for the call.
        if !unsafe { EnumDisplayDevicesW(None, i, &mut dd, 0) }.as_bool() {
            break;
        }
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `dd.DeviceName` is a fixed array, NUL-terminated by
        // the API; `dm` is live and sized.
        if unsafe {
            EnumDisplaySettingsW(
                PCWSTR::from_raw(dd.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
            )
        }
        .as_bool()
        {
            hz = hz.max(dm.dmDisplayFrequency);
        }
    }
    hz
}

/// The guest-tween step for this session's displays: one step per
/// frame of the fastest panel, never quicker than the floor and never
/// slower than the classic 8 ms (125 Hz - already above 60 Hz pacing,
/// which is why low-refresh setups keep it).
fn smooth_step_ms() -> u32 {
    (1000 / max_refresh_hz().max(1)).clamp(GUEST_SMOOTH_FLOOR_MS, GUEST_SMOOTH_MS)
}
/// A guest sprite's size in 96-dpi px: a small arrow plus the device
/// name beside it (phase-3b §P3b-C).
const GUEST_W: i32 = 132;
const GUEST_H: i32 = 22;
/// Most label characters drawn; longer device names truncate.
const GUEST_LABEL_MAX: usize = 24;

/// `px` 96-dpi pixels at `dpi`, rounded.
fn scale(px: i32, dpi: u32) -> i32 {
    let dpi = i64::from(dpi.max(1));
    i32::try_from((i64::from(px) * dpi + 48) / 96).unwrap_or(px)
}

/// The strip's top-left `(x, y)` for `placement` inside `work`: centred
/// `top` below the work area's top, or `edge` in from the left at the
/// vertical middle. `w`/`h` are the strip's already-scaled size; the
/// strip never leaves the work area.
fn map_rect(
    work: RECT,
    w: i32,
    h: i32,
    placement: MapPlacement,
    top: i32,
    edge: i32,
) -> (i32, i32) {
    // A strip wider than the work area clamps to the left edge rather
    // than pushing its leading dots off-screen.
    let x_hi = (work.right - w).max(work.left);
    match placement {
        MapPlacement::TopCentre => (
            (work.left + (work.right - work.left - w) / 2).clamp(work.left, x_hi),
            // A work area shorter than the strip has no valid clamp
            // range: pin it to the top rather than panic.
            (work.top + top).clamp(work.top, (work.bottom - h).max(work.top)),
        ),
        MapPlacement::LeftMiddle => (
            (work.left + edge).clamp(work.left, x_hi),
            // Same short-work-area guard: centre when it fits, else top.
            work.top + ((work.bottom - work.top - h) / 2).max(0),
        ),
    }
}

/// The strip window's width for `dots` circles at `dpi`: end padding,
/// the circles, and the gaps between them.
fn strip_width(dots: usize, dpi: u32) -> i32 {
    let n = i32::try_from(dots).unwrap_or(1).max(1);
    scale(2 * STRIP_PAD + n * CIRCLE_D + (n - 1) * STRIP_GAP, dpi)
}

/// The OS half of [`OverlayLifecycle`]. Dropping it destroys the
/// window.
trait OverlayOs {
    /// Puts the strip on screen. `false` if the window is gone.
    fn show(&mut self) -> bool;
    /// Takes the strip off screen.
    fn hide(&mut self);
    /// Replaces the drawn dots.
    fn set_strip(&mut self, dots: Vec<StripDot>);
    /// Repositions the strip.
    fn set_placement(&mut self, placement: MapPlacement);
    /// Replaces the guest-sprite set (phase-3b §P3b-C).
    fn set_guests(&mut self, guests: Vec<GuestSprite>);
}

/// The overlay's lifecycle: `shown` is whether the strip is on screen.
/// `show`/`hide` are idempotent and valid from either state; dot and
/// placement updates always pass through — the OS half keeps them for
/// the next show.
struct OverlayLifecycle<O: OverlayOs> {
    os: O,
    shown: bool,
}

impl<O: OverlayOs> OverlayLifecycle<O> {
    fn new(os: O) -> Self {
        Self { os, shown: false }
    }

    /// Shows the strip; a repeat show is a no-op. A failed show is
    /// retried by the next call.
    fn show(&mut self) {
        if !self.shown {
            self.shown = self.os.show();
        }
    }

    /// Hides the strip if it is shown.
    fn hide(&mut self) {
        if self.shown {
            self.os.hide();
            self.shown = false;
        }
    }

    fn set_strip(&mut self, dots: Vec<StripDot>) {
        self.os.set_strip(dots);
    }

    fn set_placement(&mut self, placement: MapPlacement) {
        self.os.set_placement(placement);
    }

    fn set_guests(&mut self, guests: Vec<GuestSprite>) {
        self.os.set_guests(guests);
    }
}

/// The Win32 [`TopologyOverlay`]: the strip window on its own thread.
/// Dropping it destroys the window (bounded wait).
pub struct WinTopologyOverlay(OverlayLifecycle<OverlayThread>);

impl WinTopologyOverlay {
    /// Starts the overlay thread with the strip hidden. `Err` when the
    /// thread or window cannot start; the strip is cosmetic, so callers
    /// may carry on without one.
    pub fn new() -> Result<Self, InputError> {
        OverlayThread::spawn()
            .map(|thread| Self(OverlayLifecycle::new(thread)))
            .map_err(InputError::Os)
    }
}

impl std::fmt::Debug for WinTopologyOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinTopologyOverlay")
            .field("shown", &self.0.shown)
            .finish()
    }
}

impl TopologyOverlay for WinTopologyOverlay {
    fn show(&mut self) {
        self.0.show();
    }

    fn hide(&mut self) {
        self.0.hide();
    }

    fn set_strip(&mut self, dots: Vec<StripDot>) {
        self.0.set_strip(dots);
    }

    fn set_placement(&mut self, placement: MapPlacement) {
        self.0.set_placement(placement);
    }

    fn set_guests(&mut self, guests: Vec<GuestSprite>) {
        self.0.set_guests(guests);
    }
}

/// Everything the window needs to draw, last-write-wins. Written by the
/// caller's thread, read by the overlay thread on `WM_OVERLAY_UPDATE`.
#[derive(Clone, Default)]
struct WantedState {
    /// Whether the strip should be on screen.
    shown: bool,
    /// The newest dots the engine sent — also sets the window's width.
    dots: Vec<StripDot>,
    /// Where on screen the strip sits.
    placement: MapPlacement,
    /// The guest cursors to draw (phase-3b §P3b-C), empty for none.
    guests: Vec<GuestSprite>,
}

/// The shared [`WantedState`].
type Wanted = Arc<Mutex<WantedState>>;

/// Owns the overlay thread and its window. Dropping it ends the pump,
/// which destroys the window before the thread exits.
struct OverlayThread {
    /// The map window, as an integer: `HWND` is not `Send`.
    hwnd: isize,
    /// Win32 id of the overlay thread; kept unique by the open
    /// `handle`.
    tid: u32,
    wanted: Wanted,
    /// Disconnects once the thread has destroyed its window.
    exited: mpsc::Receiver<Result<(u32, isize), u32>>,
    handle: Option<JoinHandle<()>>,
}

impl OverlayThread {
    /// Starts the thread and waits (bounded) until the hidden window
    /// exists. `Err` carries `GetLastError`.
    fn spawn() -> Result<Self, u32> {
        let wanted: Wanted = Arc::default();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::clone(&wanted);
        let handle = thread::Builder::new()
            .name("yoink-topology-overlay".to_string())
            .spawn(move || run(tx, shared))
            .map_err(|e| e.raw_os_error().map_or(ERROR_TIMEOUT.0, |c| c as u32))?;
        match rx.recv_timeout(THREAD_TIMEOUT) {
            Ok(Ok((tid, hwnd))) => Ok(Self {
                hwnd,
                tid,
                wanted,
                exited: rx,
                handle: Some(handle),
            }),
            Ok(Err(code)) => {
                let _ = handle.join();
                Err(code)
            }
            // Stalled mid-setup: `rx` drops here, so the thread's ready
            // send fails and it tears down by itself; detached so the
            // caller never hangs.
            Err(_) => Err(ERROR_TIMEOUT.0),
        }
    }

    /// Writes `update` into the wanted state and wakes the thread.
    /// `false` when the window is gone; the write still stands, so a
    /// later call sees it.
    fn request(&self, update: impl FnOnce(&mut WantedState)) -> bool {
        update(&mut self.wanted.lock().unwrap_or_else(PoisonError::into_inner));
        // SAFETY: posting to the window the overlay thread owns; if it
        // is already gone the post fails harmlessly.
        unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as _)),
                WM_OVERLAY_UPDATE,
                WPARAM(0),
                LPARAM(0),
            )
        }
        .is_ok()
    }
}

impl OverlayOs for OverlayThread {
    fn show(&mut self) -> bool {
        self.request(|w| w.shown = true)
    }

    fn hide(&mut self) {
        let _ = self.request(|w| {
            w.shown = false;
            // The next session's strip must not paint the last one's
            // lit circle before its own dots arrive — nor its guests.
            w.dots.clear();
            w.guests.clear();
        });
    }

    fn set_strip(&mut self, dots: Vec<StripDot>) {
        let _ = self.request(|w| w.dots = dots);
    }

    fn set_placement(&mut self, placement: MapPlacement) {
        let _ = self.request(|w| w.placement = placement);
    }

    fn set_guests(&mut self, guests: Vec<GuestSprite>) {
        let _ = self.request(|w| w.guests = guests);
    }
}

impl Drop for OverlayThread {
    fn drop(&mut self) {
        // SAFETY: `tid` names our thread, kept unique by the open
        // `handle`; if its queue is already gone the post fails
        // harmlessly.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        // The thread drops its sender only after teardown. One wedged
        // past the bound is detached, not joined: Drop never hangs.
        let exited = matches!(
            self.exited.recv_timeout(THREAD_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        if exited && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// One live guest-sprite window (phase-3b §P3b-C): the `HWND` as an
/// integer (not `Send`) and the sprite it currently draws, so updates
/// for the same device move the window instead of churning it.
struct GuestWin {
    /// The window, as an integer.
    hwnd: isize,
    /// What it draws — colour, label, position. `sprite.x/y` is the
    /// newest target: the window eases toward it on
    /// [`GUEST_SMOOTH_TIMER`] instead of snapping every datagram.
    sprite: GuestSprite,
    /// The window's last applied position.
    x: i32,
    y: i32,
}

/// What the window proc needs, owned by the overlay thread: the shared
/// wanted state plus the newest copy of it the window applied.
struct Painter {
    wanted: Wanted,
    /// What the window currently shows.
    applied: WantedState,
    /// The live guest-sprite windows, one per drawn guest.
    guests: Vec<GuestWin>,
    /// Guest-tween step: the fastest display's frame period, clamped
    /// to [`GUEST_SMOOTH_MS`] so 60 Hz setups keep today's pacing.
    smooth_ms: u32,
}

thread_local! {
    /// The overlay thread's [`Painter`]; the window proc runs on the
    /// thread that created the window, so no other thread touches it.
    static PAINTER: RefCell<Option<Painter>> = const { RefCell::new(None) };
}

/// Runs `f` on this thread's painter. `None` when there is none or it
/// is borrowed: a message re-entered from an OS call made while
/// borrowed is skipped rather than panicking. Borrows never span OS
/// calls that send messages.
fn with_painter<R>(f: impl FnOnce(&mut Painter) -> R) -> Option<R> {
    PAINTER
        .try_with(|slot| {
            slot.try_borrow_mut()
                .ok()
                .and_then(|mut slot| slot.as_mut().map(f))
        })
        .ok()
        .flatten()
}

/// Registers one window class, tolerating a racing registration.
fn register_class(
    hinst: HINSTANCE,
    name: PCWSTR,
    proc: windows::Win32::UI::WindowsAndMessaging::WNDPROC,
) -> Result<(), u32> {
    let class = WNDCLASSW {
        lpfnWndProc: proc,
        hInstance: hinst,
        lpszClassName: name,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised; the name is static and the
    // proc matches `WNDPROC`.
    if unsafe { RegisterClassW(&class) } == 0 {
        let code = last_error();
        // A racing registration won: its class is identical.
        if code != ERROR_CLASS_ALREADY_EXISTS.0 {
            return Err(code);
        }
    }
    Ok(())
}

/// Registers both classes once per process.
fn ensure_class(hinst: HINSTANCE) -> Result<(), u32> {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.load(Ordering::SeqCst) {
        return Ok(());
    }
    register_class(hinst, OVERLAY_CLASS, Some(overlay_wnd_proc))?;
    register_class(hinst, GUEST_CLASS, Some(guest_wnd_proc))?;
    REGISTERED.store(true, Ordering::SeqCst);
    Ok(())
}

/// Creates the hidden map window on the calling thread.
fn create_window() -> Result<HWND, u32> {
    // SAFETY: a null module name returns this executable's handle.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|_| last_error())?
        .into();
    ensure_class(hinst)?;
    // SAFETY: the class is registered; created at the primary monitor's
    // origin without WS_VISIBLE, so nothing shows until `relayout`.
    // Destroyed by `run` on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            OVERLAY_CLASS,
            w!("Yoink"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinst),
            None,
        )
    }
    .map_err(|_| last_error())?;
    // SAFETY: `hwnd` is live and layered.
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), OVERLAY_ALPHA, LWA_ALPHA) }.is_err() {
        let code = last_error();
        // SAFETY: created above on this thread, destroyed once.
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(code);
    }
    Ok(hwnd)
}

/// The overlay thread: create, report, pump until `WM_QUIT`, tear down.
/// `ready` is held to the end so its disconnect marks the exit.
fn run(ready: mpsc::Sender<Result<(u32, isize), u32>>, wanted: Wanted) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is live and writable; the peek creates the queue
    // before the tid goes out.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    let hwnd = match create_window() {
        Ok(hwnd) => hwnd,
        Err(code) => {
            let _ = ready.send(Err(code));
            return;
        }
    };
    let _ = PAINTER.try_with(|slot| {
        *slot.borrow_mut() = Some(Painter {
            wanted,
            applied: WantedState::default(),
            guests: Vec::new(),
            smooth_ms: smooth_step_ms(),
        });
    });
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };
    // A failed send means `spawn` gave up waiting: tear down unseen.
    // SAFETY: raises the system timer resolution for the loop's life
    // so the guest-tween interval is honoured; paired below.
    let _ = unsafe { timeBeginPeriod(1) };
    if ready.send(Ok((tid, hwnd.0 as isize))).is_ok() {
        // GetMessageW returns 0 on WM_QUIT and -1 on error; both end it.
        // SAFETY: `msg` is live and writable; a `None` window retrieves
        // every message of this thread.
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            // SAFETY: `msg` was just filled in by `GetMessageW`.
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }
    // SAFETY: balances the `timeBeginPeriod` above.
    let _ = unsafe { timeEndPeriod(1) };
    // The guest windows go with the strip: created on this thread,
    // destroyed once each here.
    let guest_hwnds = with_painter(|p| p.guests.drain(..).map(|g| g.hwnd).collect::<Vec<_>>())
        .unwrap_or_default();
    for g in guest_hwnds {
        // SAFETY: each `HWND` is a live window owned by this thread.
        let _ = unsafe { DestroyWindow(HWND(g as _)) };
    }
    // SAFETY: created on this thread and destroyed exactly once; the
    // timer dies with the window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Applies the wanted state: shows and places the strip (re-layout
/// when the placement moved or the dot count changed the width),
/// repaints it, or hides it — then reconciles the guest-sprite windows,
/// which live independently of the strip's shown state (they draw
/// whenever sessions say so).
fn update(hwnd: HWND) {
    sync_guest_windows();
    let unsettled = with_painter(|p| {
        p.guests
            .iter()
            .any(|g| g.x != g.sprite.x || g.y != g.sprite.y)
    })
    .unwrap_or_default();
    if unsettled {
        let step = with_painter(|p| p.smooth_ms).unwrap_or(GUEST_SMOOTH_MS);
        // SAFETY: `hwnd` is live; a repeated id replaces the timer.
        let _ = unsafe { SetTimer(Some(hwnd), GUEST_SMOOTH_TIMER, step, None) };
    }
    let change = with_painter(|p| {
        let wanted = p
            .wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // Showing, a new placement or a different dot count moves or
        // resizes the window; any other dot change only repaints it.
        let reposit = wanted.shown
            && (!p.applied.shown
                || wanted.placement != p.applied.placement
                || wanted.dots.len() != p.applied.dots.len());
        (wanted, reposit)
    });
    match change {
        Some((wanted, reposit)) if wanted.shown => {
            let laid_out = if reposit {
                relayout(hwnd, wanted.placement, wanted.dots.len())
            } else {
                // SAFETY: `hwnd` is the live strip owned by this thread.
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
                true
            };
            // `applied` records what is actually on screen: a failed
            // relayout stays unapplied so the next update retries the
            // show instead of invalidating a hidden window.
            if laid_out {
                with_painter(|p| p.applied = wanted);
            }
            // SAFETY: `hwnd` is live; a repeated id replaces the timer.
            let _ = unsafe { SetTimer(Some(hwnd), TOPMOST_TIMER, TOPMOST_MS, None) };
        }
        Some((wanted, _)) => {
            with_painter(|p| p.applied = wanted);
            // SAFETY: as above; killing a timer that is not set fails
            // harmlessly.
            unsafe {
                let _ = KillTimer(Some(hwnd), TOPMOST_TIMER);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        None => {}
    }
}

/// Sizes the strip at the primary monitor's DPI — as wide as `dots`
/// circles need — clips it to its pill shape and shows it topmost at
/// `placement`. `false` when the work area is unavailable — the caller
/// keeps the state unapplied so the show retries.
fn relayout(hwnd: HWND, placement: MapPlacement, dots: usize) -> bool {
    // SAFETY: `hwnd` is live; 0 (failure) falls back to 96 dpi.
    let dpi = match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        dpi => dpi,
    };
    let Some(work) = primary_work_area() else {
        return false;
    };
    let (w, h) = (strip_width(dots, dpi), scale(STRIP_H, dpi));
    let (x, y) = map_rect(
        work,
        w,
        h,
        placement,
        scale(MAP_TOP, dpi),
        scale(EDGE_GAP, dpi),
    );
    // SAFETY: `hwnd` is live and owned by this thread.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        // Clip the window to the pill: a half-height rounding turns the
        // ends into semicircles. `SetWindowRgn` takes ownership of the
        // region, so it is never deleted here.
        let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, h, h);
        if !rgn.is_invalid() {
            let _ = SetWindowRgn(hwnd, Some(rgn), true);
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
    true
}

/// The primary monitor's work area (the screen minus the taskbar).
fn primary_work_area() -> Option<RECT> {
    // SAFETY: no preconditions; PRIMARY always yields a monitor.
    let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a live MONITORINFO whose `cbSize` is set.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

/// Paints the strip: the pill fill (the window region already clips to
/// it), then one circle per dot — filled with the device's palette
/// colour while lit, a muted outline otherwise.
fn paint(hwnd: HWND) {
    // SAFETY: `hwnd` is live; 0 (failure) falls back to 96 dpi.
    let dpi = match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        dpi => dpi,
    };
    let Some(dots) = with_painter(|p| p.applied.dots.clone()) else {
        return;
    };
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: a paint cycle on our own window in its WM_PAINT. Only the
    // background brush is created per paint and it is freed before
    // `EndPaint`; pen and fill brush are the DC's stock objects,
    // recoloured via SetDCPenColor/SetDCBrushColor and deselected again.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let bg = CreateSolidBrush(OVERLAY_FILL);
        if !bg.is_invalid() {
            FillRect(hdc, &rc, bg);
            let _ = DeleteObject(HGDIOBJ::from(bg));
        }
        paint_strip(hdc, &rc, &dots, dpi);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Draws `dots` as a row of circles on `hdc` inside `rc`. Stock pen
/// and brush are selected and restored; nothing here frees a stock
/// object.
fn paint_strip(hdc: HDC, rc: &RECT, dots: &[StripDot], dpi: u32) {
    let d = scale(CIRCLE_D, dpi).max(2);
    let gap = scale(STRIP_GAP, dpi).max(0);
    let n = i32::try_from(dots.len()).unwrap_or(1).max(1);
    // Centre the dot row inside the actual window: per-component DPI
    // rounding can otherwise push the last circle past the clip region.
    let pad = ((rc.right - rc.left) - n * d - (n - 1) * gap).max(0) / 2;
    let step = d + gap;
    let mut cx = rc.left + pad + d / 2;
    let cy = (rc.top + rc.bottom) / 2;
    // SAFETY: `hdc` is the live paint DC `paint` owns for the call's
    // duration; every object selected into it is a stock object or is
    // restored before return, and none is ever freed here.
    unsafe {
        let old_pen = SelectObject(hdc, GetStockObject(DC_PEN));
        let old_brush = SelectObject(hdc, GetStockObject(DC_BRUSH));
        for dot in dots {
            if dot.lit {
                // Lit: filled with the device's palette colour.
                SelectObject(hdc, GetStockObject(NULL_PEN));
                SelectObject(hdc, GetStockObject(DC_BRUSH));
                SetDCBrushColor(hdc, palette_color(dot.color));
            } else {
                // Unlit: a muted outline only.
                SelectObject(hdc, GetStockObject(DC_PEN));
                SetDCPenColor(hdc, UNLIT_INK);
                SelectObject(hdc, GetStockObject(NULL_BRUSH));
            }
            let _ = Ellipse(hdc, cx - d / 2, cy - d / 2, cx + d / 2, cy + d / 2);
            cx += step;
        }
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
    }
}

fn last_error() -> u32 {
    // SAFETY: `GetLastError` only reads thread-local state.
    unsafe { GetLastError() }.0
}

/// `0xRRGGBB` (the palette) to a `COLORREF` (`0x00BBGGRR`).
fn palette_color(rrggbb: u32) -> COLORREF {
    COLORREF(((rrggbb & 0xFF) << 16) | (rrggbb & 0xFF00) | ((rrggbb >> 16) & 0xFF))
}

/// Reconciles the live guest windows against `wanted.guests`
/// (phase-3b §P3b-C): one small layered window per guest device —
/// a device with a window is moved and repainted, a device without
/// gets one, a window whose device is gone is destroyed. Runs on the
/// overlay thread, so every `HWND` it makes it also destroys.
fn sync_guest_windows() {
    let wanted = with_painter(|p| {
        p.wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .guests
            .clone()
    })
    .unwrap_or_default();

    // Drop windows whose device left the set.
    let dead = with_painter(|p| {
        let (keep, gone): (Vec<_>, Vec<_>) = p
            .guests
            .drain(..)
            .partition(|g| wanted.iter().any(|w| w.device == g.sprite.device));
        p.guests = keep;
        gone.into_iter().map(|g| g.hwnd).collect::<Vec<_>>()
    })
    .unwrap_or_default();
    for hwnd in dead {
        // SAFETY: `hwnd` is a live window owned by this thread.
        let _ = unsafe { DestroyWindow(HWND(hwnd as _)) };
    }

    for sprite in &wanted {
        // Same device: refresh the sprite the window draws. The window
        // does NOT jump here — `sprite.x/y` becomes the easing target
        // and the smooth timer glides the window there.
        let found = with_painter(|p| {
            p.guests
                .iter_mut()
                .find(|g| g.sprite.device == sprite.device)
                .map(|g| {
                    // Position rides the easing target; repaint only
                    // when the drawn content (name/colour/kind) changed.
                    let same_ink = g.sprite.name == sprite.name
                        && g.sprite.color == sprite.color
                        && g.sprite.floor == sprite.floor;
                    g.sprite = sprite.clone();
                    // The floor holder's label rides the REAL cursor —
                    // easing it would trail visibly behind; it snaps,
                    // and its window moves here rather than through
                    // `smooth_guests` (snapped sprites are never
                    // unsettled, so the timer never reaches them).
                    if g.sprite.floor {
                        g.x = g.sprite.x;
                        g.y = g.sprite.y;
                    }
                    (g.hwnd, same_ink, g.sprite.floor)
                })
        })
        .flatten();
        match found {
            Some((hwnd, same_ink, floor)) => {
                // SAFETY: `hwnd` is a live window owned by this thread.
                // Positions glide on the smooth timer, but the window
                // must be (re)asserted shown — a sprite born settled
                // never passes through `smooth_guests`.
                unsafe {
                    let _ = SetWindowPos(
                        HWND(hwnd as _),
                        Some(HWND_TOPMOST),
                        sprite.x,
                        sprite.y,
                        0,
                        0,
                        (if floor {
                            Default::default()
                        } else {
                            SWP_NOMOVE
                        }) | SWP_NOSIZE
                            | SWP_NOACTIVATE
                            | SWP_SHOWWINDOW,
                    );
                    if !same_ink {
                        // No erase — the sprite paints opaque.
                        let _ = InvalidateRect(Some(HWND(hwnd as _)), None, false);
                    }
                }
            }
            None => {
                if let Some(g) = create_guest_window(sprite) {
                    let _ = with_painter(|p| p.guests.push(g));
                }
            }
        }
    }
}

/// One [`GUEST_SMOOTH_TIMER`] pass: every unsettled sprite steps a
/// third of its remaining distance (snapping the last couple of px),
/// then the timer dies once nothing is chasing.
fn smooth_guests(hwnd: HWND) {
    let steps = with_painter(|p| {
        p.guests
            .iter_mut()
            .filter_map(|g| {
                let dx = g.sprite.x - g.x;
                let dy = g.sprite.y - g.y;
                if dx == 0 && dy == 0 {
                    return None;
                }
                let step = |d: i32| if d.abs() <= 2 { d } else { d / 3 };
                g.x += step(dx);
                g.y += step(dy);
                Some((g.hwnd, g.x, g.y))
            })
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    for (guest, x, y) in steps {
        // SAFETY: `guest` is a live window owned by this thread.
        let _ = unsafe {
            SetWindowPos(
                HWND(guest as _),
                Some(HWND_TOPMOST),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
    }
    let settled = with_painter(|p| {
        p.guests
            .iter()
            .all(|g| g.x == g.sprite.x && g.y == g.sprite.y)
    })
    .unwrap_or(true);
    if settled {
        // SAFETY: killing a live timer on our own window.
        let _ = unsafe { KillTimer(Some(hwnd), GUEST_SMOOTH_TIMER) };
    }
}

/// Creates one shown guest-sprite window for `sprite` on the calling
/// (overlay) thread. `None` on any failure — cosmetic, never fatal.
fn create_guest_window(sprite: &GuestSprite) -> Option<GuestWin> {
    // SAFETY: a null module name returns this executable's handle.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }.ok()?.into();
    ensure_class(hinst).ok()?;
    // SAFETY: the class is registered; created at the sprite's screen
    // position, shown by the WS_EX flags — a popup needs no ShowWindow.
    // Destroyed by `run`/the next `sync_guest_windows` on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            GUEST_CLASS,
            w!("Yoink"),
            WS_POPUP,
            sprite.x,
            sprite.y,
            GUEST_W,
            GUEST_H,
            None,
            None,
            Some(hinst),
            None,
        )
    }
    .ok()?;
    // SAFETY: `hwnd` is live and layered; sprites draw fully opaque.
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }.is_err() {
        // SAFETY: created above on this thread, destroyed once.
        let _ = unsafe { DestroyWindow(hwnd) };
        return None;
    }
    Some(GuestWin {
        hwnd: hwnd.0 as isize,
        sprite: sprite.clone(),
        x: sprite.x,
        y: sprite.y,
    })
}

/// Paints a guest sprite (phase-3b §P3b-C): the palette arrow at the
/// window's origin — the cursor point itself — and the device name to
/// its right on the same colour. Small and opaque; clicks pass through.
fn paint_guest(hwnd: HWND) {
    let Some(sprite) = with_painter(|p| {
        p.guests
            .iter()
            .find(|g| g.hwnd == hwnd.0 as isize)
            .map(|g| g.sprite.clone())
    })
    .flatten() else {
        return;
    };
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: a paint cycle on our own window in its WM_PAINT. Brushes
    // created here are deleted before `EndPaint`; the font is a stock
    // object, only selected and restored.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let ink = palette_color(sprite.color);

        // Arrow: the classic cursor wedge, tip at the window origin.
        // The floor holder drives the REAL cursor — a second arrow on
        // top would double-draw, so its sprite is the name label only.
        if !sprite.floor {
            let arrow = [
                POINT { x: 1, y: 1 },
                POINT { x: 1, y: 15 },
                POINT { x: 5, y: 11 },
                POINT { x: 8, y: 18 },
                POINT { x: 10, y: 17 },
                POINT { x: 7, y: 10 },
                POINT { x: 12, y: 10 },
            ];
            let brush = CreateSolidBrush(ink);
            if !brush.is_invalid() {
                let old = SelectObject(hdc, HGDIOBJ::from(brush));
                SelectObject(hdc, GetStockObject(NULL_PEN));
                let _ = Polygon(hdc, &arrow);
                SelectObject(hdc, old);
                let _ = DeleteObject(HGDIOBJ::from(brush));
            }
        }

        // The device name, vertically centred beside the arrow.
        let label: Vec<u16> = {
            let s: String = sprite.name.chars().take(GUEST_LABEL_MAX).collect();
            s.encode_utf16().collect()
        };
        let old_font = SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT));
        let _ = SetBkMode(hdc, windows::Win32::Graphics::Gdi::TRANSPARENT);
        SetTextColor(hdc, ink);
        let _ = TextOutW(hdc, 15, 3, &label);
        SelectObject(hdc, old_font);

        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn guest_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        match msg {
            WM_PAINT => paint_guest(hwnd),
            WM_ERASEBKGND => return LRESULT(1),
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
            WM_CLOSE => {}
            // SAFETY: forwards this message unchanged to the default proc.
            _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
        LRESULT(0)
    }))
    // A panic is contained (I5); the message still gets default handling.
    // SAFETY: forwards this message unchanged to the default proc.
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `hwnd` is this proc's own live window.
        let visible = || unsafe { IsWindowVisible(hwnd) }.as_bool();
        match msg {
            WM_OVERLAY_UPDATE => update(hwnd),
            WM_PAINT => paint(hwnd),
            // `paint` fills the whole window; erasing first only
            // flickers.
            WM_ERASEBKGND => return LRESULT(1),
            WM_TIMER if wparam.0 == TOPMOST_TIMER => {
                // SAFETY: `hwnd` is live; only the z-order changes.
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )
                };
            }
            WM_TIMER if wparam.0 == GUEST_SMOOTH_TIMER => smooth_guests(hwnd),
            // Monitors, DPI or the taskbar changed: re-place it.
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE if visible() => {
                let relayout_to = with_painter(|p| (p.applied.placement, p.applied.dots.len()));
                if let Some((placement, dots)) = relayout_to {
                    relayout(hwnd, placement, dots);
                }
            }
            // Never take focus from the app the user is in.
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            // Clicks fall through to whatever is below (with
            // WS_EX_TRANSPARENT, belt and braces).
            WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
            // Only `Drop` ends the overlay.
            WM_CLOSE => {}
            // SAFETY: forwards this message unchanged to the default proc.
            _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
        LRESULT(0)
    }))
    // A panic is contained (I5); the message still gets default handling.
    // SAFETY: forwards this message unchanged to the default proc.
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Instant;

    use super::*;
    use yoink_platform::StripDot;

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Show,
        Hide,
        Strip(usize),
        Placement(MapPlacement),
        Guests(usize),
        Destroy,
    }

    /// Records every OS call; `fail_show` scripts a dead window.
    #[derive(Default, Clone)]
    struct FakeOs {
        log: Rc<RefCell<Vec<Call>>>,
        fail_show: Rc<RefCell<bool>>,
    }

    impl FakeOs {
        fn take(&self) -> Vec<Call> {
            std::mem::take(&mut self.log.borrow_mut())
        }
    }

    impl OverlayOs for FakeOs {
        fn show(&mut self) -> bool {
            if *self.fail_show.borrow() {
                return false;
            }
            self.log.borrow_mut().push(Call::Show);
            true
        }

        fn hide(&mut self) {
            self.log.borrow_mut().push(Call::Hide);
        }

        fn set_strip(&mut self, dots: Vec<StripDot>) {
            self.log.borrow_mut().push(Call::Strip(dots.len()));
        }

        fn set_placement(&mut self, placement: MapPlacement) {
            self.log.borrow_mut().push(Call::Placement(placement));
        }

        fn set_guests(&mut self, guests: Vec<GuestSprite>) {
            self.log.borrow_mut().push(Call::Guests(guests.len()));
        }
    }

    impl Drop for FakeOs {
        fn drop(&mut self) {
            // Only the lifecycle's own copy logs (the test keeps
            // another).
            if Rc::strong_count(&self.log) == 2 {
                self.log.borrow_mut().push(Call::Destroy);
            }
        }
    }

    fn dots() -> Vec<StripDot> {
        vec![
            StripDot {
                device: yoink_layout::DeviceId([7; 32]),
                color: 0x00C2FF,
                lit: false,
            },
            StripDot {
                device: yoink_layout::DeviceId([9; 32]),
                color: 0xFF5F57,
                lit: true,
            },
        ]
    }

    #[test]
    fn overlay_show_hide_is_idempotent() {
        let os = FakeOs::default();
        let mut overlay = OverlayLifecycle::new(os.clone());

        // Hiding a hidden map does nothing.
        overlay.hide();
        assert_eq!(os.take(), []);

        // One show however often it is asked.
        overlay.show();
        overlay.show();
        assert_eq!(os.take(), [Call::Show]);

        overlay.hide();
        overlay.hide();
        assert_eq!(os.take(), [Call::Hide]);

        // A later session shows it again.
        overlay.show();
        assert_eq!(os.take(), [Call::Show]);
    }

    #[test]
    fn strip_and_placement_always_reach_the_window() {
        let os = FakeOs::default();
        let mut overlay = OverlayLifecycle::new(os.clone());

        // Also while hidden: the window keeps them for the next show.
        overlay.set_strip(dots());
        overlay.set_placement(MapPlacement::LeftMiddle);
        assert_eq!(
            os.take(),
            [Call::Strip(2), Call::Placement(MapPlacement::LeftMiddle)]
        );
    }

    #[test]
    fn failed_show_is_retried_and_never_hidden_twice() {
        let os = FakeOs::default();
        let mut overlay = OverlayLifecycle::new(os.clone());
        *os.fail_show.borrow_mut() = true;
        overlay.show();
        // Nothing reached the screen, so there is nothing to hide.
        overlay.hide();
        assert_eq!(os.take(), []);
        *os.fail_show.borrow_mut() = false;
        overlay.show();
        assert_eq!(os.take(), [Call::Show]);
    }

    #[test]
    fn dropping_the_overlay_destroys_the_window() {
        let os = FakeOs::default();
        let mut overlay = OverlayLifecycle::new(os.clone());
        overlay.show();
        os.take();
        drop(overlay);
        assert_eq!(os.take(), [Call::Destroy]);
    }

    #[test]
    fn strip_sits_where_placement_says() {
        let work = RECT {
            left: 0,
            top: 40,
            right: 1920,
            bottom: 1080,
        };
        // Top centre: horizontally centred, `top` under the top edge.
        assert_eq!(
            map_rect(work, 52, 28, MapPlacement::TopCentre, 56, 16),
            (934, 96)
        );
        // Left middle: `edge` in from the left, vertically centred.
        assert_eq!(
            map_rect(work, 52, 28, MapPlacement::LeftMiddle, 56, 16),
            (16, 546)
        );
        // Never below the work area on a short screen.
        let low = RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 200,
        };
        assert_eq!(map_rect(low, 52, 28, MapPlacement::TopCentre, 56, 16).1, 56);
        assert_eq!(scale(16, 96), 16);
        assert_eq!(scale(16, 144), 24);
    }

    #[test]
    fn strip_width_grows_with_the_dot_count() {
        // 96 dpi: 2*8 pad + n*14 circles + (n-1)*8 gaps.
        assert_eq!(strip_width(1, 96), 2 * 8 + 14);
        assert_eq!(strip_width(2, 96), 2 * 8 + 2 * 14 + 8);
        assert_eq!(strip_width(3, 96), 2 * 8 + 3 * 14 + 2 * 8);
        // Zero dots still yields a drawable pill; DPI scales the lot.
        assert_eq!(strip_width(0, 96), strip_width(1, 96));
        assert_eq!(strip_width(2, 192), strip_width(2, 96) * 2);
    }

    /// Polls `cond` for up to two seconds.
    fn eventually(cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        cond()
    }

    #[test]
    fn real_overlay_thread_spawns_shows_and_tears_down() {
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;

        // No interactive desktop (some CI sessions): nothing to test.
        let Ok(mut overlay) = OverlayThread::spawn() else {
            return;
        };
        let hwnd = HWND(overlay.hwnd as _);
        // SAFETY: `IsWindow`/`IsWindowVisible` accept any handle value.
        let visible = || unsafe { IsWindowVisible(hwnd) }.as_bool();
        assert!(unsafe { IsWindow(Some(hwnd)) }.as_bool());
        assert!(!visible());
        assert!(OverlayOs::show(&mut overlay));
        assert!(eventually(visible));
        OverlayOs::hide(&mut overlay);
        assert!(eventually(|| !visible()));
        // A paint must not wedged the pump: strip posts are
        // last-write-wins and a hidden window just skips its update.
        OverlayOs::set_strip(&mut overlay, dots());
        assert!(OverlayOs::show(&mut overlay));
        assert!(eventually(visible));
        drop(overlay);
        // SAFETY: as above.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        // The class is registered once; a second overlay reuses it.
        drop(OverlayThread::spawn().unwrap());
    }
}
