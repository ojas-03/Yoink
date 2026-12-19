//! [`SessionBadge`] for Windows (phase-3 §1.15): a small `Controlled by
//! <name>` pill near the top centre of the primary monitor while a peer
//! controls this PC.
//!
//! The window is topmost, layered (semi-transparent), click-through
//! (`WS_EX_TRANSPARENT`), never activated and off the taskbar. It lives
//! on its own `yoink-session-badge` thread with its own message pump, so
//! it shows whether or not the main window is hidden in the tray.
//! Like the cursor shim (§1.6) it is a visible utility window on a
//! dedicated thread until Phase 4 brings the window-owning OLE thread
//! (§1.14 reconciliation).
//!
//! The badge only ever shows the controller's display name, cleaned of
//! control and bidi characters — never input. Every call is best-effort
//! and non-blocking: `show`/`hide` post a message and return. The
//! lifecycle ([`BadgeLifecycle`]) is generic over the OS half so its
//! idempotence is tested without a desktop.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, ERROR_TIMEOUT, GetLastError, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateRoundRectRgn,
    CreateSolidBrush, DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FW_SEMIBOLD, FillRect, GetDC, GetMonitorInfoW,
    GetTextExtentPoint32W, HFONT, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, TRANSPARENT,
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

use yoink_platform::{InputError, SessionBadge};

/// The badge's class name.
const BADGE_CLASS: PCWSTR = w!("Yoink.SessionBadge");
/// Opacity out of 255: readable, yet the screen shows through.
const BADGE_ALPHA: u8 = 224;
/// Fill and text colours (`0x00BBGGRR`).
const BADGE_FILL: COLORREF = COLORREF(0x0024_2020);
const BADGE_TEXT: COLORREF = COLORREF(0x00FF_FFFF);
/// Geometry in 96-dpi pixels, scaled by the monitor's DPI.
const FONT_PX: i32 = 15;
const PAD_X: i32 = 16;
const PAD_Y: i32 = 8;
const TOP_GAP: i32 = 12;
const CORNER: i32 = 14;
/// The longest controller name shown, in characters (the engine already
/// caps names at `yoink_proto::MAX_NAME_CHARS`; this repeats it).
const MAX_NAME_CHARS: usize = 64;
/// Shown when the name is empty after cleaning.
const FALLBACK_NAME: &str = "another device";
/// Bound on startup and on the teardown wait in `Drop`.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);
/// Posted after the wanted text changes: re-read it and show or hide.
const WM_BADGE_UPDATE: u32 = WM_APP + 1;
/// While shown, `HWND_TOPMOST` is re-asserted this often so another
/// topmost window cannot settle above the badge for long.
const TOPMOST_TIMER: usize = 1;
const TOPMOST_MS: u32 = 1_000;

/// The badge text for `controller_name`: control and bidi-override
/// characters removed (a name cannot reorder or break the line), capped
/// at [`MAX_NAME_CHARS`].
fn badge_text(controller_name: &str) -> String {
    let cleaned: String = controller_name
        .chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .collect();
    let name: String = cleaned.trim().chars().take(MAX_NAME_CHARS).collect();
    let name = name.trim_end();
    let name = if name.is_empty() { FALLBACK_NAME } else { name };
    format!("Controlled by {name}")
}

/// Unicode bidi embedding, override, isolate and mark characters.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// `px` 96-dpi pixels at `dpi`, rounded.
fn scale(px: i32, dpi: u32) -> i32 {
    let dpi = i64::from(dpi.max(1));
    i32::try_from((i64::from(px) * dpi + 48) / 96).unwrap_or(px)
}

/// The badge's outer rectangle `(x, y, width, height)`: `text` plus
/// padding, centred horizontally `gap` below the top of `work`, and no
/// wider than `work`.
fn badge_rect(work: RECT, text: SIZE, pad_x: i32, pad_y: i32, gap: i32) -> (i32, i32, i32, i32) {
    let width = (text.cx + 2 * pad_x).min(work.right - work.left).max(1);
    let height = (text.cy + 2 * pad_y).max(1);
    let x = work.left + (work.right - work.left - width) / 2;
    (x, work.top + gap, width, height)
}

/// The OS half of [`BadgeLifecycle`]. Dropping it destroys the window.
trait BadgeOs {
    /// Puts `text` on screen, replacing any shown. `false` if the window
    /// is gone.
    fn show(&mut self, text: &str) -> bool;
    /// Takes the badge off screen.
    fn hide(&mut self);
}

/// The badge's lifecycle: `shown` is the text on screen. Both calls are
/// idempotent and valid from either state.
struct BadgeLifecycle<O: BadgeOs> {
    os: O,
    shown: Option<String>,
}

impl<O: BadgeOs> BadgeLifecycle<O> {
    fn new(os: O) -> Self {
        Self { os, shown: None }
    }

    /// Shows (or re-labels) the badge; a repeat of the shown name is a
    /// no-op. A failed show is retried by the next call.
    fn show(&mut self, controller_name: &str) {
        let text = badge_text(controller_name);
        if self.shown.as_deref() != Some(text.as_str()) {
            self.shown = self.os.show(&text).then_some(text);
        }
    }

    /// Hides the badge if it is shown.
    fn hide(&mut self) {
        if self.shown.take().is_some() {
            self.os.hide();
        }
    }
}

/// The Win32 [`SessionBadge`]: the badge window on its own thread.
/// Dropping it destroys the window (bounded wait).
pub struct WinSessionBadge(BadgeLifecycle<BadgeThread>);

impl WinSessionBadge {
    /// Starts the badge thread with the badge hidden. `Err` when the
    /// thread or window cannot start; the badge is cosmetic, so callers
    /// may carry on without one.
    pub fn new() -> Result<Self, InputError> {
        BadgeThread::spawn()
            .map(|thread| Self(BadgeLifecycle::new(thread)))
            .map_err(InputError::Os)
    }
}

impl std::fmt::Debug for WinSessionBadge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinSessionBadge")
            .field("shown", &self.0.shown.is_some())
            .finish()
    }
}

impl SessionBadge for WinSessionBadge {
    fn show(&mut self, controller_name: &str) {
        self.0.show(controller_name);
    }

    fn hide(&mut self) {
        self.0.hide();
    }
}

/// The text the window should show; `None` hides it. Written by the
/// caller's thread, read by the badge thread on `WM_BADGE_UPDATE`, so
/// the last write wins however the posts interleave.
type Wanted = Arc<Mutex<Option<Vec<u16>>>>;

/// Owns the badge thread and its window. Dropping it ends the pump,
/// which destroys the window before the thread exits.
struct BadgeThread {
    /// The badge window, as an integer: `HWND` is not `Send`.
    hwnd: isize,
    /// Win32 id of the badge thread; kept unique by the open `handle`.
    tid: u32,
    wanted: Wanted,
    /// Disconnects once the thread has destroyed its window.
    exited: mpsc::Receiver<Result<(u32, isize), u32>>,
    handle: Option<JoinHandle<()>>,
}

impl BadgeThread {
    /// Starts the thread and waits (bounded) until the hidden window
    /// exists. `Err` carries `GetLastError`.
    fn spawn() -> Result<Self, u32> {
        let wanted: Wanted = Arc::default();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::clone(&wanted);
        let handle = thread::Builder::new()
            .name("yoink-session-badge".to_string())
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

    /// Records the wanted text and wakes the thread.
    fn request(&self, text: Option<Vec<u16>>) -> bool {
        *self.wanted.lock().unwrap_or_else(PoisonError::into_inner) = text;
        // SAFETY: posting to the window the badge thread owns; if it is
        // already gone the post fails harmlessly.
        unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as _)),
                WM_BADGE_UPDATE,
                WPARAM(0),
                LPARAM(0),
            )
        }
        .is_ok()
    }
}

impl BadgeOs for BadgeThread {
    fn show(&mut self, text: &str) -> bool {
        self.request(Some(text.encode_utf16().collect()))
    }

    fn hide(&mut self) {
        let _ = self.request(None);
    }
}

impl Drop for BadgeThread {
    fn drop(&mut self) {
        // SAFETY: `tid` names our thread, kept unique by the open
        // `handle`; if its queue is already gone the post fails harmlessly.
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

/// What the window proc needs, owned by the badge thread.
struct Painter {
    wanted: Wanted,
    /// The text on screen, UTF-16.
    text: Vec<u16>,
    /// The font and the DPI it was made for.
    font: Option<(u32, HFONT)>,
}

impl Painter {
    /// The badge font at `dpi`, made (and the old one freed) on change.
    fn font_for(&mut self, dpi: u32) -> HFONT {
        if let Some((made_for, font)) = self.font
            && made_for == dpi
        {
            return font;
        }
        self.free_font();
        // SAFETY: plain constructor; the face name is static. A failed
        // call returns a null font, which drawing skips.
        let font = unsafe {
            CreateFontW(
                -scale(FONT_PX, dpi),
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            )
        };
        self.font = Some((dpi, font));
        font
    }

    fn free_font(&mut self) {
        if let Some((_, font)) = self.font.take()
            && !font.is_invalid()
        {
            // SAFETY: made by `CreateFontW` above, selected into no DC
            // (every selection is undone before the DC goes), freed once.
            let _ = unsafe { DeleteObject(HGDIOBJ::from(font)) };
        }
    }
}

thread_local! {
    /// The badge thread's [`Painter`]; the window proc runs on the thread
    /// that created the window, so no other thread touches it.
    static PAINTER: RefCell<Option<Painter>> = const { RefCell::new(None) };
}

/// Runs `f` on this thread's painter. `None` when there is none or it is
/// borrowed: a message re-entered from an OS call made while borrowed
/// is skipped rather than panicking. Borrows never span OS calls that
/// send messages.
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

/// Registers the class once per process.
fn ensure_class(hinst: HINSTANCE) -> Result<(), u32> {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let class = WNDCLASSW {
        lpfnWndProc: Some(badge_wnd_proc),
        hInstance: hinst,
        lpszClassName: BADGE_CLASS,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised; the name is static and
    // `badge_wnd_proc` matches `WNDPROC`.
    if unsafe { RegisterClassW(&class) } == 0 {
        let code = last_error();
        // A racing registration won: its class is identical.
        if code != ERROR_CLASS_ALREADY_EXISTS.0 {
            return Err(code);
        }
    }
    REGISTERED.store(true, Ordering::SeqCst);
    Ok(())
}

/// Creates the hidden badge window on the calling thread.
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
            BADGE_CLASS,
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
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), BADGE_ALPHA, LWA_ALPHA) }.is_err() {
        let code = last_error();
        // SAFETY: created above on this thread, destroyed once.
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(code);
    }
    Ok(hwnd)
}

/// The badge thread: create, report, pump until `WM_QUIT`, tear down.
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
            text: Vec::new(),
            font: None,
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
    // SAFETY: created on this thread and destroyed exactly once; the
    // timer dies with the window.
    let _ = unsafe { DestroyWindow(hwnd) };
    if let Ok(Some(mut painter)) = PAINTER.try_with(|slot| slot.borrow_mut().take()) {
        painter.free_font();
    }
}

/// Applies the wanted text: shows and places the badge, or hides it.
fn update(hwnd: HWND) {
    let wanted = with_painter(|p| {
        let wanted = p
            .wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(text) = &wanted {
            p.text.clone_from(text);
        }
        wanted.is_some()
    });
    match wanted {
        Some(true) => {
            relayout(hwnd);
            // SAFETY: `hwnd` is the live badge owned by this thread; a
            // repeated id replaces the timer.
            let _ = unsafe { SetTimer(Some(hwnd), TOPMOST_TIMER, TOPMOST_MS, None) };
        }
        Some(false) => {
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

/// Sizes the badge to its text at the primary monitor's DPI, rounds it,
/// and shows it topmost at the top centre of the primary work area.
fn relayout(hwnd: HWND) {
    // SAFETY: `hwnd` is live; 0 (failure) falls back to 96 dpi.
    let dpi = match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        dpi => dpi,
    };
    let Some((font, text)) = with_painter(|p| (p.font_for(dpi), p.text.clone())) else {
        return;
    };
    let Some(work) = primary_work_area() else {
        return;
    };
    let mut extent = SIZE::default();
    // SAFETY: a DC for our own window, released below; `font` is undone
    // from it before release; `extent` is live and writable.
    unsafe {
        let hdc = GetDC(Some(hwnd));
        let old = (!font.is_invalid()).then(|| SelectObject(hdc, HGDIOBJ::from(font)));
        let _ = GetTextExtentPoint32W(hdc, &text, &mut extent);
        if let Some(old) = old {
            SelectObject(hdc, old);
        }
        ReleaseDC(Some(hwnd), hdc);
    }
    let (x, y, width, height) = badge_rect(
        work,
        extent,
        scale(PAD_X, dpi),
        scale(PAD_Y, dpi),
        scale(TOP_GAP, dpi),
    );
    let corner = scale(CORNER, dpi);
    // SAFETY: `hwnd` is live and owned by this thread. `SetWindowRgn`
    // takes ownership of the region on success; on failure it is freed
    // here.
    unsafe {
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, corner, corner);
        if !region.is_invalid() && SetWindowRgn(hwnd, Some(region), false) == 0 {
            let _ = DeleteObject(HGDIOBJ::from(region));
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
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

/// Paints the pill: fill, then the centred text.
fn paint(hwnd: HWND) {
    let (font, mut text) =
        with_painter(|p| (p.font.map(|(_, f)| f), p.text.clone())).unwrap_or((None, Vec::new()));
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: a paint cycle on our own window in its WM_PAINT; every
    // GDI object made here is freed and every selection undone before
    // `EndPaint`.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let brush = CreateSolidBrush(BADGE_FILL);
        if !brush.is_invalid() {
            FillRect(hdc, &rc, brush);
            let _ = DeleteObject(HGDIOBJ::from(brush));
        }
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, BADGE_TEXT);
        let old = font
            .filter(|f| !f.is_invalid())
            .map(|f| SelectObject(hdc, HGDIOBJ::from(f)));
        if !text.is_empty() {
            DrawTextW(
                hdc,
                &mut text,
                &mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }
        if let Some(old) = old {
            SelectObject(hdc, old);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn last_error() -> u32 {
    // SAFETY: `GetLastError` only reads thread-local state.
    unsafe { GetLastError() }.0
}

unsafe extern "system" fn badge_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `hwnd` is this proc's own live window.
        let visible = || unsafe { IsWindowVisible(hwnd) }.as_bool();
        match msg {
            WM_BADGE_UPDATE => update(hwnd),
            WM_PAINT => paint(hwnd),
            // `paint` fills the whole pill; erasing first only flickers.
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
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE if visible() => relayout(hwnd),
            // Never take focus from the app the user is in.
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            // Clicks fall through to whatever is below (with
            // WS_EX_TRANSPARENT, belt and braces).
            WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
            // Only `Drop` ends the badge.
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

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Show(String),
        Hide,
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

    impl BadgeOs for FakeOs {
        fn show(&mut self, text: &str) -> bool {
            if *self.fail_show.borrow() {
                return false;
            }
            self.log.borrow_mut().push(Call::Show(text.to_owned()));
            true
        }

        fn hide(&mut self) {
            self.log.borrow_mut().push(Call::Hide);
        }
    }

    impl Drop for FakeOs {
        fn drop(&mut self) {
            // Only the lifecycle's own copy logs (the test keeps another).
            if Rc::strong_count(&self.log) == 2 {
                self.log.borrow_mut().push(Call::Destroy);
            }
        }
    }

    fn show(text: &str) -> Call {
        Call::Show(text.to_owned())
    }

    #[test]
    fn badge_show_hide_is_idempotent() {
        let os = FakeOs::default();
        let mut badge = BadgeLifecycle::new(os.clone());

        // Hiding a hidden badge does nothing.
        badge.hide();
        assert_eq!(os.take(), []);

        // One show however often the same controller is named.
        badge.show("Laptop");
        badge.show("Laptop");
        assert_eq!(os.take(), [show("Controlled by Laptop")]);

        // A different controller re-labels it.
        badge.show("Office PC");
        assert_eq!(os.take(), [show("Controlled by Office PC")]);

        badge.hide();
        badge.hide();
        assert_eq!(os.take(), [Call::Hide]);

        // A later session shows it again.
        badge.show("Laptop");
        assert_eq!(os.take(), [show("Controlled by Laptop")]);
    }

    #[test]
    fn failed_show_is_retried_and_never_hidden_twice() {
        let os = FakeOs::default();
        let mut badge = BadgeLifecycle::new(os.clone());
        *os.fail_show.borrow_mut() = true;
        badge.show("Laptop");
        // Nothing reached the screen, so there is nothing to hide.
        badge.hide();
        assert_eq!(os.take(), []);
        *os.fail_show.borrow_mut() = false;
        badge.show("Laptop");
        assert_eq!(os.take(), [show("Controlled by Laptop")]);
    }

    #[test]
    fn dropping_the_badge_destroys_the_window() {
        let os = FakeOs::default();
        let mut badge = BadgeLifecycle::new(os.clone());
        badge.show("Laptop");
        os.take();
        drop(badge);
        assert_eq!(os.take(), [Call::Destroy]);
    }

    #[test]
    fn badge_text_names_only_the_cleaned_controller() {
        assert_eq!(badge_text("Laptop"), "Controlled by Laptop");
        assert_eq!(
            badge_text("  Lap\u{202E}top\r\n\u{7}  "),
            "Controlled by Laptop"
        );
        assert_eq!(badge_text("\u{2066}\t"), "Controlled by another device");
        let long = badge_text(&"x".repeat(300));
        assert_eq!(
            long,
            format!("Controlled by {}", "x".repeat(MAX_NAME_CHARS))
        );
    }

    #[test]
    fn badge_sits_top_centre_of_the_work_area() {
        let work = RECT {
            left: 0,
            top: 40,
            right: 1920,
            bottom: 1080,
        };
        let text = SIZE { cx: 200, cy: 20 };
        assert_eq!(badge_rect(work, text, 16, 8, 12), (844, 52, 232, 36));
        // A second monitor left of the primary's origin still centres.
        let left = RECT {
            left: -1280,
            top: 0,
            right: 0,
            bottom: 1024,
        };
        assert_eq!(badge_rect(left, text, 16, 8, 12), (-756, 12, 232, 36));
        // Never wider than the work area.
        let narrow = RECT {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        assert_eq!(badge_rect(narrow, text, 16, 8, 0).2, 100);
        assert_eq!(scale(16, 96), 16);
        assert_eq!(scale(16, 144), 24);
        assert_eq!(scale(15, 120), 19);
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
    fn real_badge_thread_spawns_shows_and_tears_down() {
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;

        // No interactive desktop (some CI sessions): nothing to test.
        let Ok(mut badge) = BadgeThread::spawn() else {
            return;
        };
        let hwnd = HWND(badge.hwnd as _);
        // SAFETY: `IsWindow`/`IsWindowVisible` accept any handle value.
        let visible = || unsafe { IsWindowVisible(hwnd) }.as_bool();
        assert!(unsafe { IsWindow(Some(hwnd)) }.as_bool());
        assert!(!visible());
        assert!(BadgeOs::show(&mut badge, "Controlled by Yoink test"));
        assert!(eventually(visible));
        BadgeOs::hide(&mut badge);
        assert!(eventually(|| !visible()));
        drop(badge);
        // SAFETY: as above.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        // The class is registered once; a second badge reuses it.
        drop(BadgeThread::spawn().unwrap());
    }
}
