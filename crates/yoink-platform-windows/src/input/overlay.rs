//! [`TopologyOverlay`] for Windows: the room map and the cursors of
//! visiting PCs.
//!
//! All of them are topmost, click-through (`WS_EX_TRANSPARENT`) layered
//! windows on one `yoink-topology-overlay` thread with its own message
//! pump, so they show whether or not the main window is in the tray.
//! Every call is best-effort and non-blocking: what is wanted lives in
//! one shared state the thread re-reads on each wake, the last write
//! wins. Moving a cursor only moves its window; it is drawn again only
//! when it looks different.
//!
//! The overlay shows device names, screens and cursor positions, never
//! input.

use std::cell::RefCell;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, ERROR_TIMEOUT, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSORINFO, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorInfo,
    GetMessageW, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, KillTimer, LoadCursorW, MA_NOACTIVATE,
    MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, RegisterClassW, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetTimer, SetWindowPos, ShowWindow,
    TranslateMessage, WM_APP, WM_CLOSE, WM_DISPLAYCHANGE, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_QUIT,
    WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use yoink_platform::{GuestSprite, InputError, MapPlacement, RoomMap, TopologyOverlay};

use super::canvas::{Area, Canvas, TextMask, circle, polygon, round_rect, text_mask};
use crate::look::{self, mix};

/// The window class of the map and the cursors.
const CLASS: PCWSTR = w!("Yoink.Overlay");
/// Bound on startup and on the teardown wait in `Drop`.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);
/// Posted after the wanted state changes: re-read it and apply it.
const WM_OVERLAY_UPDATE: u32 = WM_APP + 2;
/// While the map is shown, `HWND_TOPMOST` is re-asserted this often so
/// another topmost window cannot settle above it for long.
const TOPMOST_TIMER: usize = 1;
const TOPMOST_MS: u32 = 1_000;

/// The map's distance from the edge of the screen it sits at. This and
/// all sizes below are for 96 dpi.
const MAP_GAP: f32 = 12.0;
/// The map's height with screens in it, and with visitors only.
const MAP_H: f32 = 46.0;
const DOTS_H: f32 = 26.0;
/// Space between the map's edge and its content, and between its parts.
const MAP_PAD: f32 = 9.0;
const MAP_SPACE: f32 = 7.0;
/// The most room one PC's screens get.
const SCREEN_W: f32 = 58.0;
const SCREEN_H: f32 = 28.0;
/// A visitor's dot, and the one that is our own cursor.
const VISITOR_R: f32 = 5.0;
const CURSOR_R: f32 = 3.2;

/// The panel, and the tint of our own screen.
const WHITE: u32 = 0xFFFFFF;

/// The outline of Windows' own arrow, its tip at the origin.
const ARROW: [(f32, f32); 7] = [
    (0.0, 0.0),
    (0.0, 17.0),
    (3.9, 13.4),
    (6.6, 19.4),
    (9.3, 18.2),
    (6.7, 12.3),
    (12.0, 12.3),
];
/// Room around the arrow for its border and shadow.
const SPRITE_PAD: f32 = 7.0;
/// Where a cursor's name tag starts, seen from the arrow's tip, and how
/// far from the tip it ends when it has to go to the left or above.
const TAG_AT: (f32, f32) = (12.0, 18.0);
const TAG_GAP: f32 = 3.0;
const TAG_H: f32 = 21.0;
/// Most name characters drawn; longer names are cut short.
const NAME_MAX: usize = 24;

/// What should be on screen, last write wins. Written by the caller's
/// thread, read by the overlay thread on `WM_OVERLAY_UPDATE`.
#[derive(Clone, Default)]
struct Wanted {
    map: Option<RoomMap>,
    placement: MapPlacement,
    guests: Vec<GuestSprite>,
}

/// The Win32 [`TopologyOverlay`]. Dropping it ends the overlay thread,
/// which destroys its windows first (bounded wait).
pub struct WinTopologyOverlay {
    /// The map window, as an integer: `HWND` is not `Send`.
    hwnd: isize,
    /// Win32 id of the overlay thread; kept unique by the open
    /// `handle`.
    tid: u32,
    wanted: Arc<Mutex<Wanted>>,
    /// Shared with the painter: an update message is already queued.
    posted: Arc<AtomicBool>,
    /// Disconnects once the thread has destroyed its windows.
    exited: mpsc::Receiver<Result<(u32, isize), u32>>,
    handle: Option<JoinHandle<()>>,
}

impl WinTopologyOverlay {
    /// Starts the overlay thread with nothing shown. `Err` when the
    /// thread or its window cannot start; the overlay is cosmetic, so
    /// callers may carry on without one.
    pub fn new() -> Result<Self, InputError> {
        let wanted: Arc<Mutex<Wanted>> = Arc::default();
        let posted = Arc::new(AtomicBool::new(false));
        let (tx, exited) = mpsc::channel();
        let (theirs, flag) = (Arc::clone(&wanted), Arc::clone(&posted));
        let handle = thread::Builder::new()
            .name("yoink-topology-overlay".to_string())
            .spawn(move || run(tx, theirs, flag))
            .map_err(|e| InputError::Os(e.raw_os_error().map_or(ERROR_TIMEOUT.0, |c| c as u32)))?;
        // A thread stalled mid-setup finds `exited` gone and tears down
        // by itself.
        let (tid, hwnd) = exited
            .recv_timeout(THREAD_TIMEOUT)
            .unwrap_or(Err(ERROR_TIMEOUT.0))
            .map_err(InputError::Os)?;
        Ok(Self {
            hwnd,
            tid,
            wanted,
            posted,
            exited,
            handle: Some(handle),
        })
    }

    /// Writes `update` into the wanted state and wakes the thread, once
    /// per burst: while an update is queued the thread will read this
    /// write anyway.
    fn request(&self, update: impl FnOnce(&mut Wanted)) {
        update(&mut self.wanted.lock().unwrap_or_else(PoisonError::into_inner));
        if self.posted.swap(true, Ordering::SeqCst) {
            return;
        }
        let hwnd = Some(HWND(self.hwnd as _));
        // SAFETY: posting to the window the overlay thread owns; if it
        // is already gone the post fails harmlessly.
        if unsafe { PostMessageW(hwnd, WM_OVERLAY_UPDATE, WPARAM(0), LPARAM(0)) }.is_err() {
            self.posted.store(false, Ordering::SeqCst);
        }
    }
}

impl std::fmt::Debug for WinTopologyOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinTopologyOverlay").finish_non_exhaustive()
    }
}

impl TopologyOverlay for WinTopologyOverlay {
    fn set_map(&mut self, map: Option<RoomMap>) {
        self.request(|w| w.map = map);
    }

    fn set_placement(&mut self, placement: MapPlacement) {
        self.request(|w| w.placement = placement);
    }

    fn set_guests(&mut self, guests: Vec<GuestSprite>) {
        self.request(|w| w.guests = guests);
    }
}

impl Drop for WinTopologyOverlay {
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

/// One visitor's cursor on screen.
struct GuestWin {
    hwnd: isize,
    /// What it shows.
    sprite: GuestSprite,
    look: Look,
    /// The name tag's width.
    tag_w: f32,
}

/// What a cursor's drawing depends on besides its name and colour.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    dpi: u32,
    /// The arrow is drawn. Not where the visitor moves the real cursor
    /// and that is no arrow at the moment, say over text.
    arrow: bool,
    /// The name tag is left of the tip, or above it: there is no room at
    /// its usual place, right and below.
    left: bool,
    above: bool,
}

impl Look {
    fn scale(self) -> f32 {
        self.dpi as f32 / 96.0
    }

    /// Where the arrow's tip is in the drawing.
    fn tip(self, tag_w: f32) -> (f32, f32) {
        let s = self.scale();
        let pad = (SPRITE_PAD * s).round();
        let beside = |there: bool, size: f32| {
            if there {
                (size + TAG_GAP * s).round()
            } else {
                0.0
            }
        };
        (
            pad + beside(self.left, tag_w),
            pad + beside(self.above, TAG_H * s),
        )
    }

    /// Where the name tag is in the drawing.
    fn tag(self, tag_w: f32) -> Area {
        let s = self.scale();
        let (x, y) = self.tip(tag_w);
        let h = TAG_H * s;
        let x = if self.left {
            x - TAG_GAP * s - tag_w
        } else {
            x + TAG_AT.0 * s
        };
        let y = if self.above {
            y - TAG_GAP * s - h
        } else {
            y + TAG_AT.1 * s
        };
        (x, y, tag_w, h)
    }
}

/// Whether the name tag of a cursor at `at` has to go to its left, and
/// above it, to stay on `screen`.
fn tag_side(at: POINT, tag_w: f32, scale: f32, screen: &RECT) -> (bool, bool) {
    let right = at.x as f32 + TAG_AT.0 * scale + tag_w;
    let bottom = at.y as f32 + (TAG_AT.1 + TAG_H) * scale;
    (right > screen.right as f32, bottom > screen.bottom as f32)
}

/// Whether the tags of the two read the same.
fn says_the_same(a: &GuestSprite, b: &GuestSprite) -> bool {
    a.name == b.name && a.load == b.load
}

/// What the tag of a cursor says: whose it is, and what it carries.
fn tag_text(sprite: &GuestSprite) -> String {
    let mut text: String = sprite.name.chars().take(NAME_MAX).collect();
    if sprite.name.chars().count() > NAME_MAX {
        text.push('…');
    }
    if let Some(load) = &sprite.load {
        let between = if text.is_empty() { "" } else { " · " };
        text = format!("{text}{between}{load}");
    }
    text
}

/// The text of a tag as it is drawn, and the width of the tag.
fn name_tag(sprite: &GuestSprite, scale: f32) -> (TextMask, f32) {
    let label = text_mask(&tag_text(sprite), (12.0 * scale).round() as i32);
    let width = label.w as f32 + 18.0 * scale;
    (label, width)
}

/// The overlay thread's state.
struct Painter {
    wanted: Arc<Mutex<Wanted>>,
    /// What the map shows, where and at which scale.
    shown: Option<(RoomMap, MapPlacement, u32)>,
    /// The map without our cursor: that is all most updates change.
    base: Option<(RoomMap, u32, Canvas)>,
    guests: Vec<GuestWin>,
    /// Set while a `WM_OVERLAY_UPDATE` is queued.
    posted: Arc<AtomicBool>,
}

thread_local! {
    /// The window procs run on the thread that created the windows, so
    /// no other thread touches it.
    static PAINTER: RefCell<Option<Painter>> = const { RefCell::new(None) };
}

/// Runs `f` on this thread's painter. `None` when there is none or it is
/// borrowed: a message re-entered from an OS call is skipped rather than
/// panicking.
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

/// Creates a hidden overlay window on the calling thread. `Err` carries
/// `GetLastError`.
fn create_window() -> Result<HWND, u32> {
    // SAFETY: a null module name returns this executable's handle.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|_| last_error())?
        .into();
    let class = WNDCLASSW {
        lpfnWndProc: Some(overlay_wnd_proc),
        hInstance: hinst,
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised, its name static, and the
    // proc matches `WNDPROC`. Registered already is as good.
    if unsafe { RegisterClassW(&class) } == 0 && last_error() != ERROR_CLASS_ALREADY_EXISTS.0 {
        return Err(last_error());
    }
    // SAFETY: the class is registered. Without WS_VISIBLE nothing shows;
    // the thread that calls this destroys the window.
    unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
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
    .map_err(|_| last_error())
}

/// The overlay thread: create, report, pump until `WM_QUIT`, tear down.
/// `ready` is held to the end so its disconnect marks the exit.
fn run(
    ready: mpsc::Sender<Result<(u32, isize), u32>>,
    wanted: Arc<Mutex<Wanted>>,
    posted: Arc<AtomicBool>,
) {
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
            shown: None,
            base: None,
            guests: Vec::new(),
            posted,
        });
    });
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };
    // A failed send means `new` gave up waiting: tear down unseen.
    if ready.send(Ok((tid, hwnd.0 as isize))).is_ok() {
        // SAFETY: `msg` is live and writable; 0 is WM_QUIT, -1 an error.
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            // SAFETY: `msg` was just filled in by `GetMessageW`.
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }
    let guests = with_painter(|p| p.guests.drain(..).map(|g| g.hwnd).collect::<Vec<_>>());
    for guest in guests.unwrap_or_default() {
        destroy(guest);
    }
    destroy(hwnd.0 as isize);
}

fn destroy(hwnd: isize) {
    // SAFETY: only called on the overlay thread, once per window it
    // created.
    let _ = unsafe { DestroyWindow(HWND(hwnd as _)) };
}

/// Applies the wanted state.
fn update(hwnd: HWND) {
    with_painter(|p| {
        let wanted = p
            .wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        p.sync_guests(wanted.guests);
        p.sync_map(hwnd, wanted.map, wanted.placement);
    });
}

impl Painter {
    /// Shows, redraws or hides the map.
    fn sync_map(&mut self, hwnd: HWND, map: Option<RoomMap>, placement: MapPlacement) {
        let Some(map) = map else {
            if self.shown.take().is_some() {
                // SAFETY: our own live window; a timer that is not set
                // fails harmlessly.
                unsafe {
                    let _ = KillTimer(Some(hwnd), TOPMOST_TIMER);
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            return;
        };
        // SAFETY: no preconditions; PRIMARY always yields a monitor.
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let Some(work) = work_area(monitor) else {
            return;
        };
        let dpi = monitor_dpi(monitor);
        let wanted = (map, placement, dpi);
        if self.shown.as_ref() == Some(&wanted) {
            return;
        }
        let (map, ..) = &wanted;
        let still = map.without_cursor();
        let base = match self.base.take() {
            Some((of, at, canvas)) if of == still && at == dpi => (of, at, canvas),
            _ => {
                let canvas = draw_map(&still, dpi);
                (still, dpi, canvas)
            }
        };
        let mut canvas = base.2.clone();
        self.base = Some(base);
        draw_cursor(&mut canvas, map, dpi);
        let (x, y) = place(work, map_size(map, dpi), placement, dpi);
        if canvas.show(hwnd, x, y) {
            if self.shown.is_none() {
                raise(hwnd);
                // SAFETY: our own live window; a repeated id replaces
                // the timer.
                unsafe { SetTimer(Some(hwnd), TOPMOST_TIMER, TOPMOST_MS, None) };
            }
            self.shown = Some(wanted);
        }
    }

    /// Gives every guest a window at its position and takes away the
    /// windows of those who left.
    fn sync_guests(&mut self, wanted: Vec<GuestSprite>) {
        self.guests.retain(|guest| {
            let stays = wanted.iter().any(|w| w.device == guest.sprite.device);
            if !stays {
                destroy(guest.hwnd);
            }
            stays
        });
        for sprite in wanted {
            let at = POINT {
                x: sprite.x,
                y: sprite.y,
            };
            // SAFETY: no preconditions; NEAREST always yields a monitor.
            let monitor = unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) };
            let dpi = monitor_dpi(monitor);
            let scale = dpi as f32 / 96.0;
            let known = self
                .guests
                .iter_mut()
                .find(|guest| guest.sprite.device == sprite.device);
            // Measuring text takes a while, and a moving cursor keeps its
            // name.
            let tag_w = known
                .as_ref()
                .filter(|guest| guest.look.dpi == dpi && says_the_same(&guest.sprite, &sprite))
                .map_or_else(|| name_tag(&sprite, scale).1, |guest| guest.tag_w);
            let (left, above) = screen_area(monitor)
                .map_or((false, false), |screen| tag_side(at, tag_w, scale, &screen));
            let look = Look {
                dpi,
                arrow: !sprite.name.is_empty() && (!sprite.floor || real_cursor_is_arrow()),
                left,
                above,
            };
            let tip = look.tip(tag_w);
            let (x, y) = (sprite.x - tip.0 as i32, sprite.y - tip.1 as i32);
            match known {
                Some(guest) => {
                    let same = guest.look == look
                        && says_the_same(&guest.sprite, &sprite)
                        && guest.sprite.color == sprite.color;
                    let hwnd = HWND(guest.hwnd as _);
                    if same {
                        // SAFETY: our own live window.
                        let _ = unsafe {
                            SetWindowPos(
                                hwnd,
                                Some(HWND_TOPMOST),
                                x,
                                y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                            )
                        };
                    } else {
                        draw_guest(&sprite, look).show(hwnd, x, y);
                    }
                    guest.sprite = sprite;
                    guest.look = look;
                    guest.tag_w = tag_w;
                }
                None => {
                    if let Ok(hwnd) = create_window() {
                        draw_guest(&sprite, look).show(hwnd, x, y);
                        raise(hwnd);
                        self.guests.push(GuestWin {
                            hwnd: hwnd.0 as isize,
                            sprite,
                            look,
                            tag_w,
                        });
                    }
                }
            }
        }
    }
}

/// Shows `hwnd` above everything, where it is.
fn raise(hwnd: HWND) {
    // SAFETY: our own live window; only z-order and visibility change.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
}

/// Whether the cursor Windows shows right now is the plain arrow.
fn real_cursor_is_arrow() -> bool {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is live with its size set; the arrow is a shared
    // system cursor that is never freed.
    unsafe {
        GetCursorInfo(&mut info).is_ok()
            && LoadCursorW(None, IDC_ARROW).is_ok_and(|arrow| arrow == info.hCursor)
    }
}

/// A monitor's work area (the screen minus the taskbar).
fn work_area(monitor: HMONITOR) -> Option<RECT> {
    monitor_info(monitor).map(|info| info.rcWork)
}

/// The whole of a monitor.
fn screen_area(monitor: HMONITOR) -> Option<RECT> {
    monitor_info(monitor).map(|info| info.rcMonitor)
}

fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a live MONITORINFO whose `cbSize` is set.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info)
}

fn monitor_dpi(monitor: HMONITOR) -> u32 {
    let (mut x, mut y) = (0, 0);
    // SAFETY: both out-pointers are to live locals.
    match unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) } {
        Ok(()) if x > 0 => x,
        _ => 96,
    }
}

fn last_error() -> u32 {
    // SAFETY: `GetLastError` only reads thread-local state.
    unsafe { GetLastError() }.0
}

/// The map's size in pixels.
fn map_size(map: &RoomMap, dpi: u32) -> (i32, i32) {
    let scale = dpi as f32 / 96.0;
    let (w, h) = if map.screens.is_empty() {
        (dots_width(map) + 2.0 * MAP_PAD, DOTS_H)
    } else {
        let boxes = screen_boxes(map);
        let right = boxes.last().map_or(0.0, |(x, _, w, _)| x + w);
        (right + MAP_PAD, MAP_H)
    };
    ((w * scale).ceil() as i32, (h * scale).ceil() as i32)
}

/// How wide the visitors' dots are together.
fn dots_width(map: &RoomMap) -> f32 {
    let n = map.visitors.len() as f32;
    n * 2.0 * VISITOR_R + (n - 1.0).max(0.0) * MAP_SPACE
}

/// Where each PC's screens go, at 96 dpi: visitors' dots first, then the
/// PCs from left to right.
fn screen_boxes(map: &RoomMap) -> Vec<Area> {
    let mut x = MAP_PAD;
    if !map.visitors.is_empty() {
        x += dots_width(map) + 2.0 * MAP_SPACE;
    }
    let mut boxes = Vec::with_capacity(map.screens.len());
    for screen in &map.screens {
        let aspect = screen.aspect.clamp(0.2, 8.0);
        let h = SCREEN_H.min(SCREEN_W / aspect);
        let w = h * aspect;
        boxes.push((x, (MAP_H - h) / 2.0, w, h));
        x += w + MAP_SPACE;
    }
    boxes
}

/// The map's top-left corner: at the top centre or the left middle of
/// the work area, and always inside it.
fn place(work: RECT, size: (i32, i32), placement: MapPlacement, dpi: u32) -> (i32, i32) {
    let gap = (MAP_GAP * dpi as f32 / 96.0) as i32;
    let (free_x, free_y) = (
        (work.right - work.left - size.0).max(0),
        (work.bottom - work.top - size.1).max(0),
    );
    let (x, y) = match placement {
        MapPlacement::TopCentre => (free_x / 2, gap.min(free_y)),
        MapPlacement::LeftMiddle => (gap.min(free_x), free_y / 2),
    };
    (work.left + x, work.top + y)
}

/// Draws everything of the map but our own cursor.
fn draw_map(map: &RoomMap, dpi: u32) -> Canvas {
    let s = dpi as f32 / 96.0;
    let (w, h) = map_size(map, dpi);
    let mut canvas = Canvas::new(w, h);
    let (w, h) = (w as f32, h as f32);
    let radius = if map.screens.is_empty() {
        h / 2.0
    } else {
        11.0 * s
    };
    let all = (0.0, 0.0, w, h);
    canvas.fill(all, WHITE, 0.22, 1.0, round_rect(all, radius));
    let inner = (s, s, w - 2.0 * s, h - 2.0 * s);
    let edge = round_rect(inner, radius - s);
    // Opaque enough to read over anything, and no lighter rim inside.
    let look = look::Look::dark();
    canvas.fill(inner, look.ground, 0.92, 1.0, edge);

    let mut x = (MAP_PAD + VISITOR_R) * s;
    for visitor in &map.visitors {
        let r = VISITOR_R * s;
        let area = (x - r, h / 2.0 - r, 2.0 * r, 2.0 * r);
        canvas.fill(area, visitor.color, 1.0, 1.0, circle(x, h / 2.0, r));
        x += (2.0 * VISITOR_R + MAP_SPACE) * s;
    }
    if !map.visitors.is_empty() && !map.screens.is_empty() {
        let line = (x - VISITOR_R * s, 13.0 * s, s, h - 26.0 * s);
        canvas.fill(line, WHITE, 0.2, 1.0, round_rect(line, 0.0));
    }

    for (screen, (bx, by, bw, bh)) in map.screens.iter().zip(screen_boxes(map)) {
        let busy = screen.has_cursor;
        for m in &screen.monitors {
            // A hair apart, so that two monitors look like two.
            let area = (
                (bx + m.x * bw) * s + 0.5,
                (by + m.y * bh) * s + 0.5,
                (m.w * bw * s - 1.0).max(2.0),
                (m.h * bh * s - 1.0).max(2.0),
            );
            let (rim, strength) = match (screen.own, busy) {
                (true, _) => (look.accent, 1.0),
                (false, true) => (WHITE, 0.95),
                (false, false) => (WHITE, 0.38),
            };
            canvas.fill(area, rim, strength, 1.0, round_rect(area, 4.0 * s));
            let t = 1.3 * s;
            let inner = (area.0 + t, area.1 + t, area.2 - 2.0 * t, area.3 - 2.0 * t);
            let fill = if screen.own {
                mix(look.ground, look.accent, 0.3)
            } else if busy {
                look.held
            } else {
                look.raised
            };
            canvas.fill(inner, fill, 1.0, 1.0, round_rect(inner, 2.8 * s));
        }
        if screen.own {
            let label = text_mask("You", (10.0 * s).round() as i32);
            let x = ((bx + bw / 2.0) * s) as i32 - label.w / 2;
            let y = ((by + bh / 2.0) * s) as i32 - label.h / 2;
            canvas.text(&label, x, y, WHITE);
        }
    }
    canvas
}

/// Draws our own cursor's dot into the map.
fn draw_cursor(canvas: &mut Canvas, map: &RoomMap, dpi: u32) {
    let s = dpi as f32 / 96.0;
    let boxes = screen_boxes(map);
    let there = map.screens.iter().zip(boxes).find(|(s, _)| s.has_cursor);
    let (Some((x, y)), Some((_, (bx, by, bw, bh)))) = (map.cursor, there) else {
        return;
    };
    // Whole inside the box, also in its corners.
    let r = CURSOR_R + 1.0;
    let cx = (bx + (x * bw).clamp(r, (bw - r).max(r))) * s;
    let cy = (by + (y * bh).clamp(r, (bh - r).max(r))) * s;
    for (radius, rgb) in [(r * s, WHITE), (CURSOR_R * s, map.color)] {
        let area = (cx - radius, cy - radius, 2.0 * radius, 2.0 * radius);
        canvas.fill(area, rgb, 1.0, 1.0, circle(cx, cy, radius));
    }
}

/// Draws a visitor's cursor: a white arrow with a border in its colour
/// and a tab with its name, at its lower right where there is room.
fn draw_guest(sprite: &GuestSprite, look: Look) -> Canvas {
    let s = look.scale();
    let (label, tag_w) = name_tag(sprite, s);
    let pad = (SPRITE_PAD * s).round();
    let (tip, tag) = (look.tip(tag_w), look.tag(tag_w));
    let mut canvas = Canvas::new(
        ((tag.0 + tag.2).max(tip.0 + 16.0 * s) + pad) as i32 + 1,
        ((tag.1 + tag.3).max(tip.1 + 26.0 * s) + pad) as i32 + 1,
    );

    if look.arrow {
        let points = ARROW.map(|(x, y)| (tip.0 + x * s, tip.1 + y * s));
        let shape = polygon(&points);
        let area = (tip.0 - pad, tip.1 - pad, pad + 16.0 * s, pad + 26.0 * s);
        canvas.fill(area, 0, 0.35, 5.0 * s, |x, y| {
            shape(x, y - 1.2 * s) - 1.5 * s
        });
        canvas.fill(area, sprite.color, 1.0, 1.0, |x, y| shape(x, y) - 2.0 * s);
        canvas.fill(area, WHITE, 1.0, 1.0, &shape);
    }

    let below = (tag.0, tag.1 + 1.5 * s, tag.2, tag.3);
    canvas.fill(below, 0, 0.35, 5.0 * s, round_rect(below, 8.0 * s));
    let shape = tab(tag, 8.0 * s, 2.5 * s, look);
    canvas.fill(tag, sprite.color, 1.0, 1.0, shape);
    let x = (tag.0 + 9.0 * s).round() as i32;
    let y = (tag.1 + (tag.3 - label.h as f32) / 2.0).round() as i32;
    canvas.text(&label, x, y, ink_on(sprite.color));
    canvas
}

/// A rounded rectangle whose corner at the cursor is nearly square.
fn tab(area: Area, radius: f32, corner: f32, look: Look) -> impl Fn(f32, f32) -> f32 {
    let (x, y, w, h) = area;
    let (round, sharp) = (round_rect(area, radius), round_rect(area, corner));
    move |px, py| {
        if (px < x + w / 2.0) != look.left && (py < y + h / 2.0) != look.above {
            sharp(px, py)
        } else {
            round(px, py)
        }
    }
}

/// Black or white, whichever reads better on `rgb`.
fn ink_on(rgb: u32) -> u32 {
    let part = |shift: u32| (rgb >> shift & 0xFF) as f32;
    let light = 0.299 * part(16) + 0.587 * part(8) + 0.114 * part(0);
    if light > 150.0 { 0x14161B } else { WHITE }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        match msg {
            WM_OVERLAY_UPDATE => {
                // Clear first: a request landing after this posts again,
                // and `update` reads the newest state either way.
                with_painter(|p| p.posted.store(false, Ordering::SeqCst));
                update(hwnd);
            }
            WM_TIMER if wparam.0 == TOPMOST_TIMER => raise(hwnd),
            // Monitors, scaling or the taskbar changed. Not `update` at
            // once: every overlay window hears this.
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                with_painter(|p| p.shown = p.shown.take().map(|(map, at, _)| (map, at, 0)));
                // SAFETY: a post to our own live window.
                let _ =
                    unsafe { PostMessageW(Some(hwnd), WM_OVERLAY_UPDATE, WPARAM(0), LPARAM(0)) };
            }
            // Never take focus from the app the user is in, and let
            // clicks through (with WS_EX_TRANSPARENT, belt and braces).
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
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

    use std::time::Instant;

    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, IsWindowVisible};
    use yoink_platform::{MapRect, MapScreen, MapVisitor};

    use super::*;

    fn device(n: u8) -> yoink_layout::DeviceId {
        yoink_layout::DeviceId([n; 32])
    }

    fn screen(n: u8, own: bool, has_cursor: bool) -> MapScreen {
        MapScreen {
            device: device(n),
            aspect: 1.6,
            monitors: vec![MapRect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            }],
            own,
            has_cursor,
        }
    }

    fn map(cursor: (f32, f32)) -> RoomMap {
        RoomMap {
            visitors: vec![MapVisitor {
                device: device(9),
                color: 0xFF5F57,
            }],
            screens: vec![screen(1, true, false), screen(2, false, true)],
            cursor: Some(cursor),
            color: 0x28C840,
        }
    }

    fn sprite(x: i32, floor: bool) -> GuestSprite {
        GuestSprite {
            device: device(9),
            name: "DELTAX".to_owned(),
            load: None,
            color: 0x2F7BFF,
            x,
            y: 300,
            floor,
        }
    }

    fn named(name: &str) -> GuestSprite {
        GuestSprite {
            name: name.to_owned(),
            ..sprite(0, true)
        }
    }

    /// The tag says whose cursor it is and what it carries. A long name does
    /// not hide that.
    #[test]
    fn a_tag_tells_what_the_cursor_carries() {
        let carries = |name: &str| GuestSprite {
            load: Some(yoink_platform::CursorLoad::Files {
                files: 3,
                bytes: 12 << 20,
            }),
            ..named(name)
        };
        assert_eq!(tag_text(&named("DELTAX")), "DELTAX");
        assert_eq!(tag_text(&carries("DELTAX")), "DELTAX · 3 files, 12.0 MB");
        assert_eq!(tag_text(&carries("")), "3 files, 12.0 MB");
        let long = tag_text(&carries(&"x".repeat(60)));
        assert_eq!(
            long,
            format!("{}… · 3 files, 12.0 MB", "x".repeat(NAME_MAX))
        );
        let width = |sprite: &GuestSprite| name_tag(sprite, 1.0).1;
        assert!(width(&carries("DELTAX")) > width(&named("DELTAX")) + 50.0);
    }

    /// The dot moves through the box of the PC the cursor is on, in the
    /// cursor's colour, and never leaves it.
    #[test]
    fn the_dot_follows_the_cursor_inside_its_box() {
        let (bx, by, bw, bh) = screen_boxes(&map((0.0, 0.0)))[1];
        for (x, y) in [(0.0, 0.0), (0.5, 0.5), (1.0, 1.0)] {
            let map = map((x, y));
            let mut canvas = draw_map(&map.without_cursor(), 96);
            let before = canvas.clone();
            draw_cursor(&mut canvas, &map, 96);
            let (w, h) = canvas.size();
            let changed: Vec<(i32, i32)> = (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .filter(|(x, y)| canvas.at(*x, *y) != before.at(*x, *y))
                .collect();
            assert!(!changed.is_empty());
            for (px, py) in &changed {
                let (px, py) = (*px as f32 + 0.5, *py as f32 + 0.5);
                assert!(px > bx - 1.0 && px < bx + bw + 1.0, "{px} {py}");
                assert!(py > by - 1.0 && py < by + bh + 1.0, "{px} {py}");
            }
            let near = CURSOR_R + 1.0;
            let cx = bx + (x * bw).clamp(near, bw - near);
            let cy = by + (y * bh).clamp(near, bh - near);
            assert_eq!(canvas.at(cx as i32, cy as i32), 0xFF28_C840);
        }
    }

    /// Visitors only: a small row of dots, no screens.
    #[test]
    fn visitors_alone_take_little_room() {
        let mut dots = map((0.5, 0.5));
        let full = map_size(&dots, 96);
        dots.screens.clear();
        dots.cursor = None;
        assert_eq!(map_size(&dots, 96), (28, 26));
        assert!(full.0 > 100);
        let canvas = draw_map(&dots, 96);
        assert_eq!(canvas.at(14, 13), 0xFFFF_5F57);
        assert_eq!(canvas.at(0, 0) >> 24, 0, "transparent corner");
    }

    /// A white arrow with its tip at the cursor position, a coloured
    /// border and a tab at its lower right.
    #[test]
    fn a_visitors_cursor_is_white_with_a_coloured_border_and_tab() {
        let arrow = Look {
            dpi: 96,
            arrow: true,
            left: false,
            above: false,
        };
        let canvas = draw_guest(&sprite(0, false), arrow);
        let pad = SPRITE_PAD as i32;
        assert_eq!(canvas.at(pad + 3, pad + 8), 0xFFFF_FFFF);
        assert_eq!(canvas.at(pad - 1, pad + 8), 0xFF2F_7BFF);
        assert_eq!(canvas.at(pad + 17, pad + 28), 0xFF2F_7BFF);
        let tab_only = draw_guest(
            &sprite(0, true),
            Look {
                arrow: false,
                ..arrow
            },
        );
        assert_eq!(tab_only.at(pad + 3, pad + 8) >> 24, 0);
        assert_eq!(tab_only.at(pad + 17, pad + 28), 0xFF2F_7BFF);
        assert_eq!((ink_on(0xFEBC2E), ink_on(0x2F7BFF)), (0x14161B, WHITE));

        // With the tab on another side the arrow stays as it is.
        let tag_w = name_tag(&sprite(0, false), 1.0).1;
        for (left, above) in [(true, false), (false, true), (true, true)] {
            let look = Look {
                left,
                above,
                ..arrow
            };
            let canvas = draw_guest(&sprite(0, false), look);
            let (tip, tag) = (look.tip(tag_w), look.tag(tag_w));
            let at = |x: f32, y: f32| canvas.at(x as i32, y as i32);
            assert_eq!(at(tip.0 + 3.0, tip.1 + 8.0), 0xFFFF_FFFF);
            assert_eq!(at(tip.0 - 1.0, tip.1 + 8.0), 0xFF2F_7BFF);
            assert_eq!(at(tag.0 + 4.0, tag.1 + tag.3 / 2.0), 0xFF2F_7BFF);
        }
    }

    /// Near the right or the bottom edge the name goes to the other side
    /// of the arrow, so it can be read everywhere.
    #[test]
    fn a_visitors_name_stays_on_the_screen() {
        // A monitor to the left of the primary one.
        let screen = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        for scale in [1.0, 1.5] {
            let (_, tag_w) = name_tag(&named("OJAS_PREDATOR"), scale);
            for (x, y, sides) in [
                (-1000, 500, (false, false)),
                (-1920, 0, (false, false)),
                (-2, 500, (true, false)),
                (-1000, 1079, (false, true)),
                (-1, 1079, (true, true)),
            ] {
                let (left, above) = tag_side(POINT { x, y }, tag_w, scale, &screen);
                assert_eq!((left, above), sides, "at {x}, {y}");
                let look = Look {
                    dpi: (96.0 * scale) as u32,
                    arrow: true,
                    left,
                    above,
                };
                let (tip, tag) = (look.tip(tag_w), look.tag(tag_w));
                let (l, t) = (x as f32 + tag.0 - tip.0, y as f32 + tag.1 - tip.1);
                assert!(l >= -1920.0 && l + tag.2 <= 0.0, "at {x}, {y}: {l}");
                assert!(t >= 0.0 && t + tag.3 <= 1080.0, "at {x}, {y}: {t}");
            }
        }
    }

    #[test]
    fn the_map_sits_where_placement_says() {
        let work = RECT {
            left: 0,
            top: 40,
            right: 1920,
            bottom: 1080,
        };
        let at = |placement| place(work, (120, 46), placement, 96);
        assert_eq!(at(MapPlacement::TopCentre), (900, 52));
        assert_eq!(at(MapPlacement::LeftMiddle), (12, 537));
        // Larger than the screen: at its corner.
        assert_eq!(
            place(work, (4000, 3000), MapPlacement::TopCentre, 96),
            (0, 40)
        );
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
    fn the_overlay_shows_hides_and_tears_down() {
        // No interactive desktop (some CI sessions): nothing to test.
        let Ok(mut overlay) = WinTopologyOverlay::new() else {
            return;
        };
        let hwnd = HWND(overlay.hwnd as _);
        // SAFETY: `IsWindow`/`IsWindowVisible` accept any handle value.
        let visible = || unsafe { IsWindowVisible(hwnd) }.as_bool();
        assert!(!visible());
        overlay.set_map(Some(map((0.1, 0.1))));
        assert!(eventually(visible));
        for x in 0..50 {
            overlay.set_map(Some(map((x as f32 / 50.0, 0.5))));
            overlay.set_guests(vec![sprite(x, x % 2 == 0)]);
        }
        overlay.set_map(None);
        assert!(eventually(|| !visible()));
        overlay.set_map(Some(map((0.1, 0.1))));
        assert!(eventually(visible));
        drop(overlay);
        // SAFETY: as above.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        // A second overlay reuses the class.
        drop(WinTopologyOverlay::new().unwrap());
    }
}
