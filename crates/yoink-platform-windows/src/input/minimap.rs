//! [`TopologyOverlay`] for Windows (phase-3b §P3b-B): a small map of
//! the room's layout shown while a peer controls this PC — device boxes
//! with their monitors inside, the links between them and a dot for the
//! injected cursor.
//!
//! Same rules as the session badge: a topmost, layered (semi-
//! transparent), click-through (`WS_EX_TRANSPARENT`) utility window on
//! its own `yoink-topology-overlay` thread with its own message pump,
//! so it paints whether or not the main window is hidden in the tray.
//! Every call is best-effort and non-blocking: the wanted scene,
//! cursor, placement and visibility live in one shared state the window
//! thread re-reads on each wake — the last write wins however posts
//! interleave. The lifecycle ([`OverlayLifecycle`]) is generic over the
//! OS half so its idempotence is tested without a desktop.
//!
//! The map draws only the room's shape — device and monitor positions —
//! never input: the cursor dot is a scene coordinate, not a pixel of
//! what is on screen.

use std::cell::RefCell;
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
    BeginPaint, CreateSolidBrush, DC_BRUSH, DC_PEN, DEFAULT_GUI_FONT, DeleteObject, Ellipse,
    EndPaint, FillRect, GetMonitorInfoW, GetStockObject, HDC, HGDIOBJ, InvalidateRect, LineTo,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MoveToEx, NULL_BRUSH, NULL_PEN,
    PAINTSTRUCT, Polygon, Rectangle, SelectObject, SetBkMode, SetDCBrushColor, SetDCPenColor,
    SetTextColor, TextOutW,
};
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

use yoink_platform::{GuestSprite, InputError, MapPlacement, MapRect, MapScene, TopologyOverlay};

/// The overlay's class name.
const OVERLAY_CLASS: PCWSTR = w!("Yoink.TopologyOverlay");
/// The guest-cursor sprite's class name (phase-3b §P3b-C).
const GUEST_CLASS: PCWSTR = w!("Yoink.GuestSprite");
/// Opacity out of 255: readable, yet the screen shows through.
const OVERLAY_ALPHA: u8 = 224;
/// Fill and ink colours (`0x00BBGGRR`).
const OVERLAY_FILL: COLORREF = COLORREF(0x0024_2020);
const LINK_INK: COLORREF = COLORREF(0x0070_6868);
const NODE_INK: COLORREF = COLORREF(0x0090_9090);
const MONITOR_FILL: COLORREF = COLORREF(0x0038_3434);
/// The cursor-holding device's box — a blue that stands off the grays.
const HELD_INK: COLORREF = COLORREF(0x00E0_9050);
/// The injected cursor's dot — a yellow that stands off everything.
const CURSOR_INK: COLORREF = COLORREF(0x0000_C8FF);
/// Geometry in 96-dpi pixels, scaled by the monitor's DPI.
const MAP_W: i32 = 220;
const MAP_H: i32 = 150;
/// Margin inside the window the scene keeps to all sides.
const PAD: i32 = 6;
/// Top-centre placement drops this far below the work area's top —
/// under the "controlled by" badge that already sits there.
const MAP_TOP: i32 = 56;
/// Left-middle placement keeps this far off the work area's left edge.
const EDGE_GAP: i32 = 16;
/// Half the cursor dot's diameter.
const DOT_R: i32 = 4;
/// Bound on startup and on the teardown wait in `Drop`.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);
/// Posted after the wanted state changes: re-read it and apply it.
const WM_OVERLAY_UPDATE: u32 = WM_APP + 2;
/// While shown, `HWND_TOPMOST` is re-asserted this often so another
/// topmost window cannot settle above the map for long.
const TOPMOST_TIMER: usize = 1;
const TOPMOST_MS: u32 = 1_000;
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

/// The map's top-left `(x, y)` for `placement` inside `work`: centred
/// `top` below the work area's top, or `edge` in from the left at the
/// vertical middle. `w`/`h` are the map's already-scaled size; the map
/// never leaves the work area.
fn map_rect(
    work: RECT,
    w: i32,
    h: i32,
    placement: MapPlacement,
    top: i32,
    edge: i32,
) -> (i32, i32) {
    match placement {
        MapPlacement::TopCentre => (
            work.left + (work.right - work.left - w) / 2,
            // A work area shorter than the map has no valid clamp range:
            // pin it to the top rather than panic.
            (work.top + top).clamp(work.top, (work.bottom - h).max(work.top)),
        ),
        MapPlacement::LeftMiddle => (
            work.left + edge,
            // Same short-work-area guard: centre when it fits, else top.
            work.top + ((work.bottom - work.top - h) / 2).max(0),
        ),
    }
}

/// The square the scene's `0..1` space maps onto inside `rc`, inset by
/// `pad` and centred: `(x, y, side)`. The scene keeps the room's aspect
/// itself; a square fit adds nothing on top of it.
fn fit_rect(rc: &RECT, pad: i32) -> (i32, i32, i32) {
    let w = (rc.right - rc.left - 2 * pad).max(1);
    let h = (rc.bottom - rc.top - 2 * pad).max(1);
    let side = w.min(h);
    (
        rc.left + pad + (w - side) / 2,
        rc.top + pad + (h - side) / 2,
        side,
    )
}

/// `v` in `0..1` onto the axis starting at `origin` with length `side`,
/// clamped against float drift at the edges.
fn axis(v: f32, origin: i32, side: i32) -> i32 {
    origin + (v.clamp(0.0, 1.0) * side as f32).round() as i32
}

/// The OS half of [`OverlayLifecycle`]. Dropping it destroys the
/// window.
trait OverlayOs {
    /// Puts the map on screen. `false` if the window is gone.
    fn show(&mut self) -> bool;
    /// Takes the map off screen.
    fn hide(&mut self);
    /// Replaces the drawn scene.
    fn set_scene(&mut self, scene: MapScene);
    /// Moves the cursor dot.
    fn set_cursor(&mut self, x: f32, y: f32);
    /// Repositions the map.
    fn set_placement(&mut self, placement: MapPlacement);
    /// Replaces the guest-sprite set (phase-3b §P3b-C).
    fn set_guests(&mut self, guests: Vec<GuestSprite>);
}

/// The overlay's lifecycle: `shown` is whether the map is on screen.
/// `show`/`hide` are idempotent and valid from either state; scene,
/// cursor and placement updates always pass through — the OS half
/// keeps them for the next show.
struct OverlayLifecycle<O: OverlayOs> {
    os: O,
    shown: bool,
}

impl<O: OverlayOs> OverlayLifecycle<O> {
    fn new(os: O) -> Self {
        Self { os, shown: false }
    }

    /// Shows the map; a repeat show is a no-op. A failed show is
    /// retried by the next call.
    fn show(&mut self) {
        if !self.shown {
            self.shown = self.os.show();
        }
    }

    /// Hides the map if it is shown.
    fn hide(&mut self) {
        if self.shown {
            self.os.hide();
            self.shown = false;
        }
    }

    fn set_scene(&mut self, scene: MapScene) {
        self.os.set_scene(scene);
    }

    fn set_cursor(&mut self, x: f32, y: f32) {
        self.os.set_cursor(x, y);
    }

    fn set_placement(&mut self, placement: MapPlacement) {
        self.os.set_placement(placement);
    }

    fn set_guests(&mut self, guests: Vec<GuestSprite>) {
        self.os.set_guests(guests);
    }
}

/// The Win32 [`TopologyOverlay`]: the map window on its own thread.
/// Dropping it destroys the window (bounded wait).
pub struct WinTopologyOverlay(OverlayLifecycle<OverlayThread>);

impl WinTopologyOverlay {
    /// Starts the overlay thread with the map hidden. `Err` when the
    /// thread or window cannot start; the map is cosmetic, so callers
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

    fn set_scene(&mut self, scene: MapScene) {
        self.0.set_scene(scene);
    }

    fn set_cursor(&mut self, x: f32, y: f32) {
        self.0.set_cursor(x, y);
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
    /// Whether the map should be on screen.
    shown: bool,
    /// The newest scene the engine sent.
    scene: MapScene,
    /// The cursor dot in scene space; `None` until the first position.
    cursor: Option<(f32, f32)>,
    /// Where on screen the map sits.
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
            // The next session's dot must not paint where the last one
            // rested before its first move arrives — nor its guests.
            w.cursor = None;
            w.guests.clear();
        });
    }

    fn set_scene(&mut self, scene: MapScene) {
        let _ = self.request(|w| w.scene = scene);
    }

    fn set_cursor(&mut self, x: f32, y: f32) {
        let _ = self.request(|w| w.cursor = Some((x, y)));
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
    /// What it draws — colour, label, position.
    sprite: GuestSprite,
}

/// What the window proc needs, owned by the overlay thread: the shared
/// wanted state plus the newest copy of it the window applied.
struct Painter {
    wanted: Wanted,
    /// What the window currently shows.
    applied: WantedState,
    /// The live guest-sprite windows, one per drawn guest.
    guests: Vec<GuestWin>,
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
        });
    });
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };
    // A failed send means `spawn` gave up waiting: tear down unseen.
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
    // The guest windows go with the map: created on this thread,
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

/// Applies the wanted state: shows and places the map (re-layout when
/// the placement moved), repaints the scene and cursor, or hides it —
/// then reconciles the guest-sprite windows, which live independently
/// of the map's shown state (they draw whenever sessions say so).
fn update(hwnd: HWND) {
    sync_guest_windows();
    let change = with_painter(|p| {
        let wanted = p
            .wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // Showing or a new placement moves the window; a scene or
        // cursor change only repaints it.
        let reposit = wanted.shown && (!p.applied.shown || wanted.placement != p.applied.placement);
        (wanted, reposit)
    });
    match change {
        Some((wanted, reposit)) if wanted.shown => {
            let laid_out = if reposit {
                relayout(hwnd, wanted.placement)
            } else {
                // SAFETY: `hwnd` is the live map owned by this thread.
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

/// Sizes the map at the primary monitor's DPI and shows it topmost at
/// `placement`. `false` when the work area is unavailable — the caller
/// keeps the state unapplied so the show retries.
fn relayout(hwnd: HWND, placement: MapPlacement) -> bool {
    // SAFETY: `hwnd` is live; 0 (failure) falls back to 96 dpi.
    let dpi = match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        dpi => dpi,
    };
    let Some(work) = primary_work_area() else {
        return false;
    };
    let (x, y) = map_rect(
        work,
        scale(MAP_W, dpi),
        scale(MAP_H, dpi),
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
            scale(MAP_W, dpi),
            scale(MAP_H, dpi),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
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

/// A scene rect as pixel corners on `fit`'s square, at least one pixel
/// wide and tall so a tiny monitor still shows.
fn px_rect(r: &MapRect, x: i32, y: i32, side: i32) -> (i32, i32, i32, i32) {
    let l = axis(r.x, x, side);
    let t = axis(r.y, y, side);
    (
        l,
        t,
        axis(r.x + r.w, x, side).max(l + 1),
        axis(r.y + r.h, y, side).max(t + 1),
    )
}

/// Paints the map: fill, links under the boxes, monitor fills, device
/// outlines — the held device's doubled in the accent — and the cursor
/// dot on top.
fn paint(hwnd: HWND) {
    // SAFETY: `hwnd` is live; 0 (failure) falls back to 96 dpi.
    let dpi = match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        dpi => dpi,
    };
    let Some((scene, cursor)) = with_painter(|p| (p.applied.scene.clone(), p.applied.cursor))
    else {
        return;
    };
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: a paint cycle on our own window in its WM_PAINT. Only the
    // background brush is created per paint and it is freed before
    // `EndPaint`; pens and the fill brush are the DC's stock objects,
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
        paint_scene(hdc, &rc, &scene, cursor, dpi);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Draws `scene` plus the cursor dot onto `hdc` inside `rc`. Stock pen
/// and brush are selected and restored; nothing here frees a stock
/// object.
fn paint_scene(hdc: HDC, rc: &RECT, scene: &MapScene, cursor: Option<(f32, f32)>, dpi: u32) {
    let pad = scale(PAD, dpi);
    let (x, y, side) = fit_rect(rc, pad);
    // SAFETY: `hdc` is the live paint DC `paint` owns for the call's
    // duration; every object selected into it is a stock object or is
    // restored before return, and none is ever freed here.
    unsafe {
        let old_pen = SelectObject(hdc, GetStockObject(DC_PEN));
        let old_brush = SelectObject(hdc, GetStockObject(DC_BRUSH));

        // Links under everything else.
        SetDCPenColor(hdc, LINK_INK);
        for link in &scene.links {
            let _ = MoveToEx(hdc, axis(link.x0, x, side), axis(link.y0, y, side), None);
            let _ = LineTo(hdc, axis(link.x1, x, side), axis(link.y1, y, side));
        }

        // Monitor fills, outlines off.
        SelectObject(hdc, GetStockObject(NULL_PEN));
        SetDCBrushColor(hdc, MONITOR_FILL);
        for device in &scene.devices {
            for monitor in &device.monitors {
                let (l, t, r, b) = px_rect(monitor, x, y, side);
                let _ = Rectangle(hdc, l, t, r, b);
            }
        }

        // Device outlines: the DC pen recoloured per box — the held
        // device gets the accent and a second, inset pass for weight.
        SelectObject(hdc, GetStockObject(NULL_BRUSH));
        SelectObject(hdc, GetStockObject(DC_PEN));
        for device in &scene.devices {
            SetDCPenColor(hdc, if device.held { HELD_INK } else { NODE_INK });
            let (l, t, r, b) = px_rect(&device.rect, x, y, side);
            let _ = Rectangle(hdc, l, t, r, b);
            if device.held && r - l > 2 && b - t > 2 {
                let _ = Rectangle(hdc, l + 1, t + 1, r - 1, b - 1);
            }
        }

        // The cursor dot on top.
        if let Some((cx, cy)) = cursor {
            SelectObject(hdc, GetStockObject(NULL_PEN));
            SetDCBrushColor(hdc, CURSOR_INK);
            let (px, py) = (axis(cx, x, side), axis(cy, y, side));
            let r = scale(DOT_R, dpi).max(2);
            let _ = Ellipse(hdc, px - r, py - r, px + r, py + r);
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
        // Same device: refresh the sprite the window draws.
        let found = with_painter(|p| {
            p.guests
                .iter_mut()
                .find(|g| g.sprite.device == sprite.device)
                .map(|g| {
                    let same = g.sprite == *sprite;
                    g.sprite = sprite.clone();
                    (g.hwnd, same)
                })
        })
        .flatten();
        match found {
            Some((hwnd, same)) => {
                // SAFETY: `hwnd` is a live window owned by this thread.
                unsafe {
                    let _ = SetWindowPos(
                        HWND(hwnd as _),
                        Some(HWND_TOPMOST),
                        sprite.x,
                        sprite.y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    if !same {
                        let _ = InvalidateRect(Some(HWND(hwnd as _)), None, true);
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
            // Monitors, DPI or the taskbar changed: re-place it.
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE if visible() => {
                let placement = with_painter(|p| p.applied.placement);
                if let Some(placement) = placement {
                    relayout(hwnd, placement);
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
    use yoink_platform::{MapDevice, MapLink};

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Show,
        Hide,
        Scene(usize, usize),
        Cursor(f32, f32),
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

        fn set_scene(&mut self, scene: MapScene) {
            self.log
                .borrow_mut()
                .push(Call::Scene(scene.devices.len(), scene.links.len()));
        }

        fn set_cursor(&mut self, x: f32, y: f32) {
            self.log.borrow_mut().push(Call::Cursor(x, y));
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

    fn scene() -> MapScene {
        MapScene {
            devices: vec![MapDevice {
                device: yoink_layout::DeviceId([7; 32]),
                rect: MapRect {
                    x: 0.1,
                    y: 0.2,
                    w: 0.4,
                    h: 0.3,
                },
                monitors: Vec::new(),
                held: true,
            }],
            links: vec![MapLink {
                x0: 0.5,
                y0: 0.5,
                x1: 0.9,
                y1: 0.5,
            }],
        }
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
    fn scene_cursor_and_placement_always_reach_the_window() {
        let os = FakeOs::default();
        let mut overlay = OverlayLifecycle::new(os.clone());

        // Also while hidden: the window keeps them for the next show.
        overlay.set_scene(scene());
        overlay.set_cursor(0.25, 0.75);
        overlay.set_placement(MapPlacement::LeftMiddle);
        assert_eq!(
            os.take(),
            [
                Call::Scene(1, 1),
                Call::Cursor(0.25, 0.75),
                Call::Placement(MapPlacement::LeftMiddle),
            ]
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
    fn map_sits_where_placement_says() {
        let work = RECT {
            left: 0,
            top: 40,
            right: 1920,
            bottom: 1080,
        };
        // Top centre: horizontally centred, `top` under the top edge.
        assert_eq!(
            map_rect(work, 220, 150, MapPlacement::TopCentre, 56, 16),
            (850, 96)
        );
        // Left middle: `edge` in from the left, vertically centred.
        assert_eq!(
            map_rect(work, 220, 150, MapPlacement::LeftMiddle, 56, 16),
            (16, 485)
        );
        // Never below the work area on a short screen.
        let low = RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 200,
        };
        assert_eq!(
            map_rect(low, 220, 150, MapPlacement::TopCentre, 56, 16).1,
            50
        );
        assert_eq!(scale(16, 96), 16);
        assert_eq!(scale(16, 144), 24);
    }

    #[test]
    fn scene_fits_the_largest_centred_square() {
        // A 3:2 window: the unit square lands height-fitted and centred.
        let rc = RECT {
            left: 0,
            top: 0,
            right: 220,
            bottom: 150,
        };
        assert_eq!(fit_rect(&rc, 6), (41, 6, 138));
        // A square window leaves the pad only.
        let sq = RECT {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        assert_eq!(fit_rect(&sq, 6), (6, 6, 88));
        // Scene coordinates land on the square's edges.
        assert_eq!(axis(0.0, 41, 138), 41);
        assert_eq!(axis(1.0, 41, 138), 179);
        // Float drift past an edge is clamped, never out of the window.
        assert_eq!(axis(1.000_000_1, 41, 138), 179);
        assert_eq!(axis(-0.5, 41, 138), 41);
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
        // A paint must not wedged the pump: scene and cursor posts are
        // last-write-wins and a hidden window just skips its update.
        OverlayOs::set_scene(&mut overlay, scene());
        OverlayOs::set_cursor(&mut overlay, 0.5, 0.5);
        assert!(OverlayOs::show(&mut overlay));
        assert!(eventually(visible));
        drop(overlay);
        // SAFETY: as above.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        // The class is registered once; a second overlay reuses it.
        drop(OverlayThread::spawn().unwrap());
    }
}
