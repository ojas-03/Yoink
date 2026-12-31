//! A window that shows one of another PC, and the thread of all of them.
//!
//! It is an ordinary window without the ordinary bar: the edges, the shadow and
//! everything that Windows does with windows stay. The picture has a part of
//! its own, a child window that the graphics card fills.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow, ScreenToClient, ValidateRect,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
    GetWindowRect, HTCAPTION, HTCLIENT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_MESSAGE, HWND_NOTOPMOST,
    HWND_TOPMOST, IDC_ARROW, IsIconic, IsZoomed, KillTimer, LoadCursorW, MINMAXINFO, MSG,
    NCCALCSIZE_PARAMS, PostQuitMessage, RegisterClassW, SET_WINDOW_POS_FLAGS, SM_CXPADDEDBORDER,
    SM_CYFRAME, SW_HIDE, SW_MINIMIZE, SW_SHOWMAXIMIZED, SW_SHOWNA, SW_SHOWNOACTIVATE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_DPICHANGED, WM_ERASEBKGND, WM_EXITSIZEMOVE,
    WM_GETMINMAXINFO, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOVING, WM_NCACTIVATE,
    WM_NCCALCSIZE, WM_NCCREATE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_PAINT,
    WM_SETFOCUS, WM_SIZE, WM_SIZING, WM_TIMER, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};
use yoink_platform::{ShownAccess, ShownEvent, ShownInput, ShownState};

use super::hold::is_free;
use super::inhand::{self, Hand};
use super::look::{self, Button, Face};
use super::places::{self, Bar};
use super::reach;
use super::stage::{
    Life, Said, Shared, WM_BUSY, WM_END, WM_HOLD, WM_LET_GO, WM_NEWS, WM_OPEN, lock,
};
use super::touch::{self, Touch};

const CONTROL: PCWSTR = w!("Yoink.Stage");
pub const PANE: PCWSTR = w!("Yoink.Pane");
const CONTENT: PCWSTR = w!("Yoink.Pane.Picture");
/// Shows a window that has no picture yet after this time.
const LATE: usize = 1;
const LATE_MS: u32 = 800;
/// Its inside then, at 96 dpi.
const EMPTY: (i32, i32) = (560, 320);
/// The other PC may take so long to give its window another size.
const PATIENT: Duration = Duration::from_millis(900);
/// Looks what has become of that a little later.
const SETTLE: usize = 3;
const SETTLE_MS: u32 = 950;
/// Tells the other PC no more than so many sizes in a row, but always the last one.
const ASK: usize = 4;
const ASK_MS: u32 = 15;
/// Shows the picture once more: somebody else was at it.
const REDRAW: usize = 5;
const REDRAW_MS: u32 = 10;
/// Lets the graphics card rest when nothing was painted for so long.
const REST: usize = 6;
const REST_MS: u32 = 2_000;
/// Each window opens this much further down and to the right than the last.
const STEP: i32 = 32;

type Queue = Mutex<VecDeque<Arc<Shared>>>;

thread_local! {
    /// The windows of this thread.
    static OPEN: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

/// The thread. Says through `ready` which its hidden window is.
pub fn run(to_open: &Queue, ready: &mpsc::Sender<Option<isize>>) {
    // SAFETY: windows of this thread, whose messages it takes until the end.
    // The queue outlives the hidden window that points to it.
    unsafe {
        let mut classes = [
            (CONTROL, control as WndProc),
            (PANE, pane),
            (CONTENT, content),
        ];
        let control = classes
            .iter_mut()
            .try_for_each(|(name, proc)| register(*name, *proc));
        let control = control.and_then(|()| {
            let parent = Some(HWND_MESSAGE);
            let none = WINDOW_STYLE(0);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CONTROL,
                None,
                none,
                0,
                0,
                0,
                0,
                parent,
                None,
                None,
                None,
            )
        });
        let control = match control {
            Ok(control) => control,
            Err(error) => {
                tracing::warn!(%error, "windows of other PCs cannot be shown");
                let _ = ready.send(None);
                return;
            }
        };
        SetWindowLongPtrW(control, GWLP_USERDATA, (&raw const *to_open) as isize);
        let _ = ready.send(Some(control.0 as isize));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        for window in OPEN.take() {
            let _ = DestroyWindow(window);
        }
        let _ = DestroyWindow(control);
    }
}

type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

fn register(name: PCWSTR, proc: WndProc) -> windows::core::Result<()> {
    // SAFETY: a complete description. A class that is there already is ours.
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: GetModuleHandleW(None)?.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: name,
            ..Default::default()
        };
        RegisterClassW(&class);
    }
    Ok(())
}

/// Runs `f`; whatever panics in it does not reach Windows (I5).
fn guarded(hwnd: HWND, msg: (u32, WPARAM, LPARAM), f: impl FnOnce() -> Option<LRESULT>) -> LRESULT {
    let done = catch_unwind(AssertUnwindSafe(f)).unwrap_or_default();
    // SAFETY: the message as it came.
    done.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg.0, msg.1, msg.2) })
}

/// The hidden window. It gets its messages also while the user moves one of
/// the others.
unsafe extern "system" fn control(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    guarded(hwnd, (msg, w, l), || {
        match msg {
            WM_OPEN => {
                // SAFETY: set in `run`, which waits for the last message.
                let queue =
                    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Queue).as_ref() };
                while let Some(shared) = queue.and_then(|queue| lock(queue).pop_front()) {
                    open(&shared);
                }
            }
            WM_LET_GO => {
                for window in OPEN.with_borrow(Vec::clone) {
                    if let Some(content) = with(window, |pane| pane.content) {
                        touch::lose_mouse(content);
                    }
                }
            }
            // SAFETY: ends the loop in `run`.
            WM_END => unsafe { PostQuitMessage(0) },
            _ => return None,
        }
        Some(LRESULT(0))
    })
}

/// The part with the picture.
unsafe extern "system" fn content(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    guarded(hwnd, (msg, w, l), || match msg {
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_PAINT => {
            // SAFETY: the graphics card fills it, there is nothing to paint.
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
            Some(LRESULT(0))
        }
        _ => touch::on_message(hwnd, msg, w, l),
    })
}

/// The size that a window is to have, and whether that is the whole screen.
type Wanted = ((u32, u32), bool);

/// What a window knows about itself.
pub struct Pane {
    pub shared: Arc<Shared>,
    content: HWND,
    /// What it says at the moment.
    pub said: Said,
    /// The mouse and the keyboard over the picture.
    pub touch: Touch,
    /// The user can see it.
    shown: bool,
    active: bool,
    /// The button under the mouse, and the one that is held down.
    hot: Option<Button>,
    held: Option<Button>,
    /// How large its user wants pictures: so many times as large as things are on this
    /// screen. Those that do not fit are smaller, and tiny ones larger.
    zoom: f64,
    /// The size that the other PC was told last and whether that is the whole screen, and
    /// when.
    asked: Option<(Wanted, Instant)>,
    /// It is told that in a moment.
    asks: bool,
    /// Its size is changed by us, and not by its user or Windows.
    ours: bool,
    /// Its user drags one of its edges.
    dragged: bool,
    /// Where he wants the window, while a picture is too large for that.
    corner: Option<(i32, i32)>,
    /// Somebody has it in his hand, or will in a moment.
    pub hand: Option<Hand>,
    /// It is as large as for a picture of this size, though there is none yet.
    expects: Option<(u32, u32)>,
}

impl Pane {
    /// How large things are on this screen, compared with the one it is from.
    fn natural(&self, dpi: u32) -> f64 {
        let there = self.said.scale.map_or(dpi, |scale| scale.dpi);
        f64::from(dpi) / f64::from(there.max(1))
    }

    /// Whether the other PC gives its window the size that there is room for.
    fn is_sizable(&self) -> bool {
        self.said.scale.is_some_and(|scale| scale.sizable)
    }

    /// Whether it was told another size a moment ago that has not come yet.
    fn waits(&self) -> bool {
        self.asked.is_some_and(|((size, _), since)| {
            Some(size) != self.said.size && since.elapsed() < PATIENT
        })
    }

    /// The user does this in it. Nothing of that has any effect here.
    pub fn tell(&self, input: ShownInput) {
        let event = ShownEvent::Input(self.shared.id, input);
        let _ = self.shared.events.try_send(event);
    }
}

/// Opens a window for `shared`. It stays hidden until there is something to see.
fn open(shared: &Arc<Shared>) {
    let mut pane = Box::new(Pane {
        shared: Arc::clone(shared),
        content: HWND::default(),
        said: lock(&shared.said).clone(),
        touch: Touch::default(),
        shown: false,
        active: false,
        hot: None,
        held: None,
        zoom: 1.0,
        asked: None,
        asks: false,
        ours: false,
        dragged: false,
        corner: None,
        hand: None,
        expects: None,
    });
    pane.said.size = None;
    let pointer = Box::into_raw(pane);
    // SAFETY: the window owns the pane from here on, and `WM_NCDESTROY` takes
    // it back. If there is no window, it is taken back here.
    let made = unsafe {
        let (style, class) = (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, PANE);
        let data = Some(pointer.cast_const().cast::<c_void>());
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            class,
            None,
            style,
            0,
            0,
            600,
            400,
            None,
            None,
            None,
            data,
        );
        hwnd.and_then(|hwnd| {
            let style = WS_CHILD | WS_CLIPSIBLINGS;
            let part = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CONTENT,
                None,
                style,
                0,
                0,
                1,
                1,
                Some(hwnd),
                None,
                None,
                None,
            )
            .inspect_err(|_| {
                let _ = DestroyWindow(hwnd);
            })?;
            (*pointer).content = part;
            Ok((hwnd, part))
        })
    };
    let (hwnd, part) = match made {
        Ok(made) => made,
        Err(error) => {
            tracing::warn!(%error, "a window of another PC cannot be shown");
            shared.set_life(Life::Gone);
            let _ = shared.events.try_send(ShownEvent::Closed(shared.id));
            return;
        }
    };
    OPEN.with_borrow_mut(|open| open.push(hwnd));
    // SAFETY: a window of this thread, and a live value of the size told.
    unsafe {
        let dark = BOOL(1);
        let (what, size) = (DWMWA_USE_IMMERSIVE_DARK_MODE, size_of_val(&dark) as u32);
        let _ = DwmSetWindowAttribute(hwnd, what, (&raw const dark).cast(), size);
        // Asks for its edges again, now without the bar.
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, flags);
        SetTimer(Some(hwnd), LATE, LATE_MS, None);
    }
    // Whoever changes something from now on tells the window.
    shared.set_life(Life::Open(hwnd.0 as isize, part.0 as isize));
    news(hwnd);
    inhand::on_holds(hwnd);
}

/// Does `f` with what the window knows about itself. It must not send messages
/// that need the same.
pub fn with<R>(hwnd: HWND, f: impl FnOnce(&mut Pane) -> R) -> Option<R> {
    // SAFETY: set when the window was made and cleared when it goes. Only this
    // thread uses it, and `f` lets nobody else in.
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Pane).as_mut() }.map(f)
}

pub fn dpi(hwnd: HWND) -> u32 {
    // SAFETY: a plain query.
    unsafe { GetDpiForWindow(hwnd) }.max(96)
}

pub fn inside(hwnd: HWND) -> RECT {
    let mut area = RECT::default();
    // SAFETY: a live variable.
    let _ = unsafe { GetClientRect(hwnd, &mut area) };
    area
}

pub fn outside(hwnd: HWND) -> RECT {
    let mut area = RECT::default();
    // SAFETY: a live variable.
    let _ = unsafe { GetWindowRect(hwnd, &mut area) };
    area
}

pub fn bar(hwnd: HWND) -> Bar {
    let dpi = dpi(hwnd);
    Bar::new(places::width(&inside(hwnd)), look::label_width(dpi), dpi)
}

/// The room for the picture.
fn below_bar(hwnd: HWND) -> RECT {
    RECT {
        top: bar(hwnd).all.bottom,
        ..inside(hwnd)
    }
}

/// What the window has besides the picture: its edges and the bar.
fn around(hwnd: HWND) -> (i32, i32) {
    let (out, inn) = (outside(hwnd), inside(hwnd));
    (
        places::width(&out) - places::width(&inn),
        places::height(&out) - places::height(&inn) + places::height(&bar(hwnd).all),
    )
}

/// The part of the screen without the taskbar.
pub fn work_area(hwnd: HWND, shown: bool) -> RECT {
    let mut about = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: live variables. A window that was never seen opens where the
    // cursor is.
    unsafe {
        let mut at = POINT::default();
        let monitor = if shown || GetCursorPos(&mut at).is_err() {
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST)
        };
        let _ = GetMonitorInfoW(monitor, &mut about);
    }
    about.rcWork
}

fn repaint(hwnd: HWND) {
    // SAFETY: a window of this thread.
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// Reads again what the window is to say, and sees to it.
fn news(hwnd: HWND) {
    let read = |pane: &mut Pane| {
        let now = lock(&pane.shared.said).clone();
        let old = std::mem::replace(&mut pane.said, now.clone());
        let titled = format!("{} ({})", now.title, pane.shared.from);
        (now, old, titled, pane.shown, pane.content)
    };
    let Some((now, old, titled, shown, content)) = with(hwnd, read) else {
        return;
    };
    // SAFETY: windows of this thread.
    unsafe {
        if now.closed {
            let _ = DestroyWindow(hwnd);
            return;
        }
        let _ = SetWindowTextW(hwnd, &HSTRING::from(titled));
        let scale = |said: &Said| said.scale.map(|scale| (scale.dpi, scale.sizable));
        let is_new = (now.size, scale(&now)) != (old.size, scale(&old));
        if let Some(size) = now.size.filter(|_| is_new) {
            resize(hwnd, size, old.size.is_none(), shown);
        }
        let live = now.size.is_some() && now.state == ShownState::Live;
        let was_shown = ShowWindow(content, if live { SW_SHOWNA } else { SW_HIDE });
        if live && !was_shown.as_bool() {
            redraw(hwnd);
        }
        if live && GetFocus() == hwnd {
            let _ = SetFocus(Some(content));
        }
    }
    if now.cursor != old.cursor {
        touch::cursor_changed(content);
    }
    if !shown && (now.size.is_some() || now.state != ShownState::Live) {
        show(hwnd);
    }
    let whole = |said: &Said| said.scale.is_some_and(|scale| scale.whole);
    let visible = with(hwnd, |pane| pane.shown) == Some(true);
    if visible && (whole(&now) != whole(&old) || !shown && whole(&now)) {
        follow_zoom(hwnd, whole(&now));
    }
    repaint(hwnd);
}

/// The picture has another size than before, or it is the `first`.
fn resize(hwnd: HWND, size: (u32, u32), first: bool, shown: bool) {
    // In the hand it keeps its size: a window that was pulled off the whole screen
    // may still look large there for a moment. The same while its user sizes it.
    let held = with(hwnd, |pane| pane.hand.is_some() || pane.dragged) == Some(true);
    if held || shown && !is_free(hwnd) {
        return layout(hwnd);
    }
    // One that came in a hand has its place already.
    let first = with(hwnd, |pane| pane.expects.take()).flatten().is_none() && first;
    let (area, whole) = (work_area(hwnd, shown), whole_for(hwnd, size, first, shown));
    put(hwnd, whole, &area, !first);
    layout(hwnd);
}

/// After it was in a hand or its user has sized it, the window gets the size that belongs
/// to its picture.
pub fn fit(hwnd: HWND) {
    let Some(size) = with(hwnd, |pane| pane.said.size.filter(|_| !pane.waits())).flatten() else {
        return;
    };
    let (now, wanted) = (outside(hwnd), whole_for(hwnd, size, false, true));
    if is_free(hwnd) && (places::width(&now), places::height(&now)) != wanted {
        resize(hwnd, size, false, true);
    }
}

/// There is room for a picture of this size: the other PC is told so, and the window waits
/// for it. `false` when it was told already, and nothing came of it.
fn ask(hwnd: HWND, size: (u32, u32)) -> bool {
    // SAFETY: a plain query.
    let whole = unsafe { IsZoomed(hwnd) }.as_bool();
    let known = with(hwnd, |pane| {
        let known = pane.asked.is_some_and(|(asked, _)| asked == (size, whole));
        if !known {
            pane.asked = Some(((size, whole), Instant::now()));
        }
        known
    });
    if known == Some(false) {
        // SAFETY: a window of this thread. A clock that runs already begins anew, but only
        // the second one: so it is told now and then while its user goes on.
        unsafe {
            SetTimer(Some(hwnd), SETTLE, SETTLE_MS, None);
            if with(hwnd, |pane| std::mem::replace(&mut pane.asks, true)) == Some(false) {
                SetTimer(Some(hwnd), ASK, ASK_MS, None);
            }
        }
    }
    known == Some(false) || with(hwnd, |pane| pane.waits()) == Some(true)
}

/// Now the other PC is told the last size.
fn tell_size(hwnd: HWND) {
    with(hwnd, |pane| {
        pane.asks = false;
        if let Some((((width, height), whole), _)) = pane.asked {
            pane.tell(ShownInput::Size {
                width,
                height,
                whole,
            });
        }
    });
}

/// The window has got another size, and not from us: there is room for a larger picture,
/// or only for a smaller one.
fn sized(hwnd: HWND) {
    let asks = |pane: &mut Pane| pane.shown && !pane.ours && pane.is_sizable();
    // SAFETY: a plain query.
    if with(hwnd, asks) != Some(true) || unsafe { IsIconic(hwnd) }.as_bool() {
        return;
    }
    let (room, dpi) = (below_bar(hwnd), dpi(hwnd));
    let room = (places::width(&room).max(1), places::height(&room).max(1));
    let natural = with(hwnd, |pane| pane.natural(dpi)).unwrap_or(1.0);
    let (w, h) = places::times((room.0 as u32, room.1 as u32), 1.0 / natural);
    ask(hwnd, (w as u32, h as u32));
}

/// Its original was maximised over there, or is no longer: so is this one. While it was
/// told a size itself a moment ago that does not count, or the two would never come to
/// rest.
fn follow_zoom(hwnd: HWND, whole: bool) {
    let busy = |pane: &mut Pane| {
        let asked = pane.asked.map(|(_, since)| since.elapsed());
        !pane.is_sizable() || pane.hand.is_some() || asked.is_some_and(|since| since < PATIENT)
    };
    // SAFETY: plain queries.
    let (now, front) = unsafe { (IsZoomed(hwnd).as_bool(), GetForegroundWindow()) };
    if now == whole || with(hwnd, busy) != Some(false) {
        return;
    }
    let how = if whole {
        SW_SHOWMAXIMIZED
    } else {
        SW_SHOWNOACTIVATE
    };
    // SAFETY: a window of this thread.
    let _ = unsafe { ShowWindow(hwnd, how) };
    // Whatever fills the screen like this also takes the keyboard.
    if front != hwnd {
        reach::focus(front);
    }
}

/// What was asked for a while ago has come or never will.
fn settle(hwnd: HWND) {
    // SAFETY: a window of this thread.
    let _ = unsafe { KillTimer(Some(hwnd), SETTLE) };
    let held = with(hwnd, |pane| pane.hand.is_some() || pane.dragged);
    if held == Some(false) && is_free(hwnd) {
        fit(hwnd);
    }
    layout(hwnd);
}

/// Before the first picture is there, the window gets the size it will have for one
/// this large.
pub fn size_for(hwnd: HWND, size: (u32, u32)) {
    if with(hwnd, |pane| pane.said.size.is_some()) != Some(false) {
        return;
    }
    let whole = whole_for(hwnd, size, true, false);
    with(hwnd, |pane| pane.expects = Some(size));
    place(hwnd, None, whole);
}

/// Gives the window this size, and a place if there is one. That counts as ours, whatever
/// Windows says to it meanwhile.
fn place(hwnd: HWND, at: Option<(i32, i32)>, (w, h): (i32, i32)) {
    let set = |now: bool| with(hwnd, |pane| std::mem::replace(&mut pane.ours, now));
    let before = set(true);
    let (x, y) = at.unwrap_or_default();
    let stays = if at.is_none() {
        SWP_NOMOVE
    } else {
        SET_WINDOW_POS_FLAGS(0)
    };
    let flags = stays | SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: a window of this thread.
    let _ = unsafe { SetWindowPos(hwnd, None, x, y, w, h, flags) };
    set(before.unwrap_or(false));
}

/// How large the window is for a picture of this size. If there is no room for that, the
/// other PC is asked for a smaller one.
fn whole_for(hwnd: HWND, size: (u32, u32), first: bool, shown: bool) -> (i32, i32) {
    let (area, extra, dpi) = (work_area(hwnd, shown), around(hwnd), dpi(hwnd));
    // A new one leaves some of the screen free.
    let share = if shown { 100 } else { 94 };
    let room = (
        places::width(&area) * share / 100 - extra.0,
        places::height(&area) * share / 100 - extra.1,
    );
    let known = with(hwnd, |pane| {
        let (natural, sizable) = (pane.natural(dpi), pane.is_sizable());
        if first {
            pane.zoom = if sizable {
                1.0
            } else {
                (places::largest(size, room) / natural).min(1.0)
            };
        }
        (natural * pane.zoom, sizable)
    });
    let (scale, sizable) = known.unwrap_or((1.0, false));
    let (w, h) = places::times(size, scale);
    let least = (w.min(room.0), h.min(room.1));
    if sizable && least != (w, h) {
        let smaller = places::times((least.0 as u32, least.1 as u32), 1.0 / scale);
        let side = |now: u32, fits: bool, smaller: i32| if fits { now } else { smaller as u32 };
        let wide = side(size.0, least.0 == w, smaller.0);
        if ask(hwnd, (wide, side(size.1, least.1 == h, smaller.1))) {
            return (least.0 + extra.0, least.1 + extra.1);
        }
    }
    let (w, h) = places::shown_size(size, scale, room);
    (w + extra.0, h + extra.1)
}

/// Gives the window this size: where it is, or in the middle of `area`.
fn put(hwnd: HWND, (w, h): (i32, i32), area: &RECT, stays: bool) {
    let now = outside(hwnd);
    let before = OPEN.with_borrow(|open| open.iter().position(|w| *w == hwnd).unwrap_or(0));
    let step = (before as i32 % 6) * places::scaled(STEP, dpi(hwnd));
    let (left, top) = if stays {
        let corner = with(hwnd, |pane| pane.corner).flatten();
        corner.unwrap_or((now.left, now.top))
    } else {
        let middle = |from: i32, to: i32, size: i32| from + (to - from - size) / 2 + step;
        (
            middle(area.left, area.right, w),
            middle(area.top, area.bottom, h),
        )
    };
    let mut to = RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    };
    // The hand that holds it decides where it is.
    if with(hwnd, |pane| pane.hand.is_none()) == Some(true) {
        places::within(&mut to, area);
    }
    let moved = stays && (to.left, to.top) != (left, top);
    with(hwnd, |pane| pane.corner = moved.then_some((left, top)));
    place(hwnd, Some((to.left, to.top)), (w, h));
}

/// Puts the picture where it belongs, and shows it as large.
fn layout(hwnd: HWND) {
    let dpi = dpi(hwnd);
    let about = |pane: &mut Pane| {
        let scale = pane.is_sizable().then(|| pane.natural(dpi));
        let waits = pane.waits() || pane.hand.is_some() || pane.dragged;
        (pane.said.size, pane.content, scale, waits)
    };
    let Some((Some(size), content, scale, waits)) = with(hwnd, about) else {
        return;
    };
    let area = below_bar(hwnd);
    let at = match scale {
        Some(scale) => places::laid(size, scale, &area, waits, !is_free(hwnd)),
        None => places::fitted(size, &area),
    };
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    let (w, h) = (places::width(&at), places::height(&at));
    // SAFETY: a window of this thread.
    let _ = unsafe { SetWindowPos(content, None, at.left, at.top, w, h, flags) };
    with(hwnd, |pane| *lock(&pane.shared.laid) = Some(size));
    redraw(hwnd);
}

/// Shows the last picture once more, as large as its place is now.
fn redraw(hwnd: HWND) {
    let done = with(hwnd, |pane| pane.shared.redraw()) != Some(false);
    // SAFETY: a window of this thread.
    unsafe {
        if done {
            let _ = KillTimer(Some(hwnd), REDRAW);
        } else {
            SetTimer(Some(hwnd), REDRAW, REDRAW_MS, None);
        }
    }
}

/// Lets the user see the window, above all others but without the focus: he
/// may be typing somewhere else.
pub fn show(hwnd: HWND) {
    with(hwnd, |pane| pane.shown = true);
    // SAFETY: a window of this thread.
    unsafe {
        let _ = KillTimer(Some(hwnd), LATE);
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
        for level in [HWND_TOPMOST, HWND_NOTOPMOST] {
            let _ = SetWindowPos(hwnd, Some(level), 0, 0, 0, 0, flags);
        }
    }
}

/// There is still no picture.
fn late(hwnd: HWND) {
    if with(hwnd, |pane| pane.shown) != Some(false) {
        return;
    }
    let (dpi, extra) = (dpi(hwnd), around(hwnd));
    let size = (
        places::scaled(EMPTY.0, dpi) + extra.0,
        places::scaled(EMPTY.1, dpi) + extra.1,
    );
    put(hwnd, size, &work_area(hwnd, false), false);
    show(hwnd);
}

/// A click below the bar while there is no picture: he wants the window back.
fn ask_for_it(hwnd: HWND, l: LPARAM) {
    let below = i32::from((l.0 >> 16) as i16) >= bar(hwnd).all.bottom;
    with(hwnd, |pane| {
        if below && pane.said.state == ShownState::Minimized {
            pane.tell(ShownInput::Restore);
        }
    });
}

/// The user does not want to see it any more.
fn send_back(hwnd: HWND) {
    // SAFETY: a window of this thread. It goes when the engine says so.
    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    with(hwnd, |pane| {
        let _ = pane
            .shared
            .events
            .try_send(ShownEvent::Closed(pane.shared.id));
    });
}

/// The button at a place inside the window.
fn button_at(hwnd: HWND, l: LPARAM) -> Option<Button> {
    // The low and the high word, each with a sign.
    let at = POINT {
        x: i32::from(l.0 as i16),
        y: i32::from((l.0 >> 16) as i16),
    };
    let bar = bar(hwnd);
    let buttons = [
        (Button::Minimize, bar.minimize),
        (Button::SendBack, bar.send_back),
    ];
    let mut hit = buttons
        .iter()
        .filter(|(_, area)| places::contains(area, at));
    hit.next().map(|(button, _)| *button)
}

/// Which part of the window is at a place on the screen.
fn part_at(hwnd: HWND, l: LPARAM) -> Option<LRESULT> {
    // SAFETY: plain queries.
    let (known, thick, at) = unsafe {
        let known = DefWindowProcW(hwnd, WM_NCHITTEST, WPARAM(0), l);
        let mut at = POINT {
            x: i32::from(l.0 as i16),
            y: i32::from((l.0 >> 16) as i16),
        };
        let _ = ScreenToClient(hwnd, &mut at);
        (known, edge(hwnd), at)
    };
    if known.0 != HTCLIENT as isize {
        return Some(known);
    }
    let wide = places::width(&inside(hwnd));
    // SAFETY: a plain query.
    let whole = unsafe { IsZoomed(hwnd) }.as_bool();
    let bar = bar(hwnd);
    // The upper edge lies inside, as there is no bar of Windows' own.
    let part = if at.y < thick / 2 && !whole {
        match at.x {
            x if x < thick => HTTOPLEFT,
            x if x >= wide - thick => HTTOPRIGHT,
            _ => HTTOP,
        }
    } else if places::contains(&bar.minimize, at) || places::contains(&bar.send_back, at) {
        HTCLIENT
    } else if places::contains(&bar.all, at) {
        HTCAPTION
    } else {
        HTCLIENT
    };
    Some(LRESULT(part as isize))
}

/// How thick the edge is that can be dragged.
fn edge(hwnd: HWND) -> i32 {
    let dpi = dpi(hwnd);
    // SAFETY: plain queries.
    unsafe {
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

fn set_hot(hwnd: HWND, hot: Option<Button>) {
    if with(hwnd, |pane| std::mem::replace(&mut pane.hot, hot) != hot) == Some(true) {
        repaint(hwnd);
    }
}

fn paint(hwnd: HWND) {
    let (bar, inside, dpi) = (bar(hwnd), inside(hwnd), dpi(hwnd));
    // Painting sends no messages to the window.
    with(hwnd, |pane| {
        let from = &pane.shared.from;
        let message = match pane.said.state {
            ShownState::Live if pane.said.size.is_some() => None,
            ShownState::Live => Some(format!("Waiting for the window from {from}…")),
            ShownState::Minimized => Some(format!(
                "This window is minimised on {from}. Click here to bring it back."
            )),
            ShownState::Away => Some(format!(
                "{from} is out of reach. The window goes on when it comes back soon."
            )),
        };
        let face = Face {
            bar,
            inside,
            dpi,
            from,
            title: &pane.said.title,
            note: match pane.said.access {
                ShownAccess::Free => None,
                ShownAccess::InUse => Some("in use there"),
                ShownAccess::WatchOnly => Some("only to watch"),
                ShownAccess::Covered => Some("covered there"),
                ShownAccess::Locked => Some("locked there"),
                ShownAccess::Dialog => Some("a dialog is open there"),
            },
            message,
            active: pane.active,
            hot: pane.hot,
            held: pane.held,
        };
        look::paint(hwnd, &face);
    });
}

/// A window that shows one of another PC.
unsafe extern "system" fn pane(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: what `l` points to is as Windows documents it for each message.
    guarded(hwnd, (msg, w, l), || unsafe { on_message(hwnd, msg, w, l) })
}

/// `None` leaves the message to Windows.
unsafe fn on_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    let done = Some(LRESULT(0));
    // SAFETY: see `pane`. The pane is made in `open` and taken back once.
    unsafe {
        match msg {
            WM_NCCREATE => {
                let about = &*(l.0 as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, about.lpCreateParams as isize);
                None
            }
            WM_NCDESTROY => {
                OPEN.with_borrow_mut(|open| open.retain(|w| *w != hwnd));
                let pane = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut Pane;
                if !pane.is_null() {
                    Box::from_raw(pane).shared.set_life(Life::Gone);
                }
                None
            }
            WM_NCCALCSIZE if w.0 != 0 => {
                let sizes = &mut *(l.0 as *mut NCCALCSIZE_PARAMS);
                let top = sizes.rgrc[0].top;
                let result = DefWindowProcW(hwnd, msg, w, l);
                // Everything as usual, only without the bar at the top.
                let hidden = if IsZoomed(hwnd).as_bool() {
                    edge(hwnd)
                } else {
                    0
                };
                sizes.rgrc[0].top = top + hidden;
                Some(result)
            }
            WM_NCHITTEST => part_at(hwnd, l),
            WM_NCLBUTTONDOWN if w.0 == HTCAPTION as usize => {
                inhand::pressed(hwnd);
                // Moves it until the button is released. If that is at once, nothing
                // else tells that it is over.
                let out = DefWindowProcW(hwnd, msg, w, l);
                inhand::let_go(hwnd);
                Some(out)
            }
            WM_HOLD => {
                inhand::on_holds(hwnd);
                done
            }
            WM_TIMER if w.0 == inhand::BACK => {
                inhand::back(hwnd);
                done
            }
            WM_NCACTIVATE => {
                with(hwnd, |pane| pane.active = w.0 != 0);
                repaint(hwnd);
                // Without painting a bar.
                Some(DefWindowProcW(hwnd, msg, w, LPARAM(-1)))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_PAINT => {
                paint(hwnd);
                done
            }
            WM_SIZE => {
                sized(hwnd);
                layout(hwnd);
                repaint(hwnd);
                done
            }
            WM_SIZING => {
                let dpi = dpi(hwnd);
                let about = with(hwnd, |pane| {
                    (pane.dragged, pane.corner) = (true, None);
                    (pane.said.size, pane.is_sizable(), pane.natural(dpi))
                });
                let (Some(size), false, natural) = about? else {
                    return None;
                };
                let (to, extra) = (&mut *(l.0 as *mut RECT), around(hwnd));
                places::keep_shape(to, w.0 as u32, extra, size);
                let wide = f64::from(places::width(to) - extra.0);
                let zoom = wide / (natural * f64::from(size.0.max(1)));
                with(hwnd, |pane| pane.zoom = zoom);
                Some(LRESULT(1))
            }
            WM_EXITSIZEMOVE => {
                if with(hwnd, |pane| std::mem::take(&mut pane.dragged)) == Some(true) {
                    fit(hwnd);
                }
                None
            }
            WM_MOVING => {
                with(hwnd, |pane| pane.corner = None);
                None
            }
            WM_GETMINMAXINFO => {
                let (dpi, extra) = (dpi(hwnd), around(hwnd));
                (*(l.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT {
                    x: places::scaled(places::LEAST.0, dpi) + extra.0,
                    y: places::scaled(places::LEAST.1, dpi) + extra.1,
                };
                done
            }
            WM_DPICHANGED => {
                let to = &*(l.0 as *const RECT);
                let size = with(hwnd, |pane| {
                    pane.corner = None;
                    pane.said.size.or(pane.expects)
                });
                let whole = match size.flatten().filter(|_| is_free(hwnd)) {
                    Some(size) => whole_for(hwnd, size, false, true),
                    None => (places::width(to), places::height(to)),
                };
                place(hwnd, Some((to.left, to.top)), whole);
                done
            }
            WM_MOUSEMOVE => {
                set_hot(hwnd, button_at(hwnd, l));
                let mut leaves = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut leaves);
                done
            }
            WM_MOUSELEAVE => {
                set_hot(hwnd, None);
                done
            }
            WM_LBUTTONDOWN => {
                let button = button_at(hwnd, l);
                with(hwnd, |pane| (pane.hot, pane.held) = (button, button));
                SetCapture(hwnd);
                repaint(hwnd);
                done
            }
            WM_LBUTTONUP => {
                let held = with(hwnd, |pane| pane.held.take()).flatten();
                let _ = ReleaseCapture();
                repaint(hwnd);
                match held.filter(|held| button_at(hwnd, l) == Some(*held)) {
                    Some(Button::Minimize) => drop(ShowWindow(hwnd, SW_MINIMIZE)),
                    Some(Button::SendBack) => send_back(hwnd),
                    None if held.is_none() => ask_for_it(hwnd, l),
                    None => {}
                }
                done
            }
            WM_SETFOCUS => {
                // The keys are for the picture.
                if let Some(content) = with(hwnd, |pane| pane.content) {
                    let _ = SetFocus(Some(content));
                }
                done
            }
            WM_CLOSE => {
                send_back(hwnd);
                done
            }
            WM_TIMER if w.0 == LATE => {
                let _ = KillTimer(Some(hwnd), LATE);
                late(hwnd);
                done
            }
            WM_TIMER if w.0 == SETTLE => {
                settle(hwnd);
                done
            }
            WM_TIMER if w.0 == ASK => {
                let _ = KillTimer(Some(hwnd), ASK);
                tell_size(hwnd);
                done
            }
            WM_TIMER if w.0 == REDRAW => {
                redraw(hwnd);
                done
            }
            WM_BUSY => {
                SetTimer(Some(hwnd), REST, REST_MS, None);
                done
            }
            WM_TIMER if w.0 == REST => {
                if with(hwnd, |pane| pane.shared.is_busy()) != Some(true) {
                    let _ = KillTimer(Some(hwnd), REST);
                }
                done
            }
            WM_NEWS => {
                news(hwnd);
                done
            }
            _ => None,
        }
    }
}
