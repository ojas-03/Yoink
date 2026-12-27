//! The windows of the widgets, and what the mouse does with them.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE,
    DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWMWINDOWATTRIBUTE, DwmFlush, DwmRegisterThumbnail, DwmSetWindowAttribute,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, HMONITOR, InvalidateRect, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, MonitorFromWindow, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GCLP_HICON, GetClassLongPtrW, GetCursorPos,
    HICON, HTCLIENT, HWND_TOPMOST, ICON_BIG, ICON_SMALL2, IDC_ARROW, IDC_HAND, IDI_APPLICATION,
    LoadCursorW, LoadIconW, MA_NOACTIVATE, RegisterClassW, SMTO_ABORTIFHUNG,
    SPI_GETCLIENTAREAANIMATION, SW_HIDE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SendMessageTimeoutW, SetCursor, SetWindowPos, ShowWindow, SystemParametersInfoW,
    WM_CAPTURECHANGED, WM_CLOSE, WM_DPICHANGED, WM_ERASEBKGND, WM_GETICON, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_PAINT,
    WM_SETCURSOR, WNDCLASSW, WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP, WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR, Result, w};
use yoink_layout::Side;
use yoink_platform::{AwayEvent, Return, WindowId};

use super::super::places::{fitted, height, scaled, width};
use super::super::{frame, is_minimized, is_open, title};
use super::look::{self, Row};
use super::places::{self, area};
use super::{Order, Tools};

pub const WIDGET: PCWSTR = w!("Yoink.Widget");
pub const BUTTON: PCWSTR = w!("Yoink.Widget.Button");

/// How long the way to a widget and back takes, and how long the icon needs to
/// come out.
const FLIGHT: Duration = Duration::from_millis(240);
const WARMING: Duration = Duration::from_millis(120);
/// How far the mouse has to go with a button down until it drags, at 96 dpi.
const DRAG: i32 = 4;
/// How long a program may take to say which icon it has.
const ICON_MS: u32 = 100;
/// How much the picture steps back behind the icon, of 255.
const DIMMED: f32 = 90.0;

/// Where a widget is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    /// Its window is not out of sight yet.
    Coming,
    Here,
    /// On the way back to where its window is.
    Going(Return),
    /// It is there and waits until its window is to be seen.
    Done,
}

/// The mouse button is down on it.
#[derive(Debug, Clone, Copy)]
struct Press {
    from: POINT,
    /// From the corner of the widget to the mouse.
    grab: (i32, i32),
    on_button: bool,
    drags: bool,
}

#[derive(Debug, Clone, Copy)]
struct Motion {
    from: RECT,
    to: RECT,
    small: (f32, f32),
    begun: Instant,
}

struct Widget {
    hwnd: HWND,
    /// The icon that brings the window back: a window of its own, as the live
    /// picture covers all that is painted in this one.
    button: HWND,
    source: HWND,
    /// The live picture.
    picture: isize,
    /// The sides of the window.
    shape: (i32, i32),
    icon: HICON,
    title: String,
    to: String,
    reachable: bool,
    at: RECT,
    /// Its place once it has arrived.
    rest: RECT,
    /// Of 1: 0 when it looks like its window, 1 when it is a widget.
    small: f32,
    motion: Option<Motion>,
    /// The mouse is over it, and on the icon.
    hot: bool,
    on_button: bool,
    /// Of 1: how far the icon has come out.
    warm: f32,
    stepped: Instant,
    press: Option<Press>,
    life: Life,
    /// How it is about to come back.
    returns: Option<Return>,
    events: async_channel::Sender<AwayEvent>,
}

thread_local! {
    /// The widgets of this thread.
    static ALL: RefCell<Vec<Widget>> = const { RefCell::new(Vec::new()) };
}

/// Does `f` with what is known about a widget, which may also be named by its
/// icon. No window calls in there.
fn with<R>(hwnd: HWND, f: impl FnOnce(&mut Widget) -> R) -> Option<R> {
    ALL.with(|all| {
        let mut all = all.try_borrow_mut().ok()?;
        let known = all.iter_mut().find(|w| w.hwnd == hwnd || w.button == hwnd);
        known.map(f)
    })
}

/// The widget of a window.
fn of(source: isize) -> Option<HWND> {
    let source = HWND(source as _);
    ALL.with_borrow(|all| all.iter().find(|w| w.source == source).map(|w| w.hwnd))
}

fn everyone() -> Vec<HWND> {
    ALL.with_borrow(|all| all.iter().map(|w| w.hwnd).collect())
}

pub fn are_any() -> bool {
    ALL.with_borrow(|all| !all.is_empty())
}

pub fn prepare() -> Result<()> {
    for name in [WIDGET, BUTTON] {
        // SAFETY: a complete description. A class that is there already is ours.
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(on_message),
                hInstance: GetModuleHandleW(None)?.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: name,
                ..Default::default()
            };
            RegisterClassW(&class);
        }
    }
    Ok(())
}

fn dpi(hwnd: HWND) -> u32 {
    // SAFETY: a plain query.
    unsafe { GetDpiForWindow(hwnd) }.max(96)
}

/// The part of a screen that windows may fill.
fn work_area(monitor: HMONITOR) -> RECT {
    let mut about = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size.
    let _ = unsafe { GetMonitorInfoW(monitor, &mut about) };
    about.rcWork
}

fn screen_of(hwnd: HWND) -> RECT {
    // SAFETY: a plain query.
    work_area(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

/// Whether the user wants things to move.
fn moves_allowed() -> bool {
    let mut on = BOOL(1);
    let none = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    let to = Some((&raw mut on).cast());
    // SAFETY: a live variable of the type that is asked for.
    let _ = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, to, none) };
    on.as_bool()
}

/// The icon a program gives its window.
fn icon_of(hwnd: HWND) -> HICON {
    for kind in [ICON_BIG, ICON_SMALL2] {
        let mut icon = 0usize;
        let kind = WPARAM(kind as usize);
        // SAFETY: a live variable. A program that hangs is not waited for.
        unsafe {
            let how = SMTO_ABORTIFHUNG;
            let to = Some(&raw mut icon);
            SendMessageTimeoutW(hwnd, WM_GETICON, kind, LPARAM(0), how, ICON_MS, to);
        }
        if icon != 0 {
            return HICON(icon as _);
        }
    }
    // SAFETY: plain queries.
    unsafe {
        match GetClassLongPtrW(hwnd, GCLP_HICON) {
            0 => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            icon => HICON(icon as _),
        }
    }
}

/// How large a widget is at this scaling for a window with this shape.
fn size(shape: (i32, i32), dpi: u32) -> (i32, i32) {
    let wide = scaled(places::WIDE, dpi);
    let high = places::picture_height(wide, shape);
    (wide, high + scaled(places::ROW, dpi))
}

pub fn follow(order: Order, tools: &Tools) {
    match order {
        Order::Leave(source, to, side) => leave(HWND(source as _), to, side, tools),
        Order::Hidden(source, done) => hidden(source, done),
        Order::Reachable(source, reachable) => {
            if let Some(hwnd) = of(source) {
                with(hwnd, |w| w.reachable = reachable);
                repaint(hwnd);
            }
        }
        Order::ComeBack(source, how @ Return::InHand(_)) => come_back(source, how, tools),
        Order::ComeBack(source, how) => {
            if let Some(hwnd) = of(source) {
                with(hwnd, |w| w.returns = Some(how));
            }
            let line = tools.line.clone();
            let told = move |_| line.tell(Order::AtHome(source, how));
            tools.veil.go_home(HWND(source as _), Box::new(told));
        }
        Order::AtHome(source, how) => {
            // It may have left again meanwhile.
            let widget = of(source).map(|hwnd| with(hwnd, |w| w.returns.take()));
            if widget.is_none_or(|how| how.flatten().is_some()) {
                come_back(source, how, tools);
            }
        }
        Order::Shown(source) => {
            let done = |w: &mut Widget| w.life == Life::Done;
            if let Some(hwnd) = of(source).filter(|hwnd| with(*hwnd, done) == Some(true)) {
                // Not before the window has been painted below it.
                for _ in 0..2 {
                    // SAFETY: only waits for the screen.
                    let _ = unsafe { DwmFlush() };
                }
                close(hwnd);
            }
        }
        Order::End => {}
    }
}

/// A widget comes up right on its window and looks the same. The window goes out
/// of sight below it.
fn leave(source: HWND, to: String, side: Side, tools: &Tools) {
    let id = WindowId(source.0 as u64);
    let left = tools.events.clone();
    let left = move || {
        let _ = left.try_send(AwayEvent::Left(id));
    };
    if let Some(hwnd) = of(source.0 as isize) {
        let turned = with(hwnd, |w| {
            w.to.clone_from(&to);
            w.returns = None;
            match w.life {
                Life::Coming | Life::Here => true,
                Life::Going(_) => {
                    // It turns around.
                    (w.life, w.motion) = (Life::Here, Some(w.way_to(w.rest, 1.0)));
                    true
                }
                Life::Done => false,
            }
        });
        if turned == Some(true) {
            left();
            return repaint(hwnd);
        }
        close(hwnd);
    }
    let from = frame(source).filter(|_| is_open(source) && !is_minimized(source));
    let widget = match open(source, from.as_ref(), to, side, tools) {
        Ok(widget) => widget,
        Err(error) => {
            // Without a widget nobody would find the window again.
            tracing::warn!(%error, "no widget, so the window stays");
            return left();
        }
    };
    let hwnd = widget.hwnd;
    ALL.with_borrow_mut(|all| all.push(widget));
    // SAFETY: a window of this thread. It asks for its edges again, now that the
    // widget is known.
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED;
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        if from.is_some() {
            render(hwnd, true);
            let _ = DwmFlush();
        }
    }
    let (line, source) = (tools.line.clone(), source.0 as isize);
    let told = move |done| {
        line.tell(Order::Hidden(source, done));
        left();
    };
    tools.veil.hide(HWND(source as _), Box::new(told));
}

fn open(
    source: HWND,
    from: Option<&RECT>,
    to: String,
    side: Side,
    tools: &Tools,
) -> Result<Widget> {
    let screen = screen_of(source);
    // Without a place of its own it begins in the middle of the screen, unseen.
    let middle = RECT {
        left: (screen.left + screen.right) / 2,
        top: (screen.top + screen.bottom) / 2,
        right: (screen.left + screen.right) / 2 + 160,
        bottom: (screen.top + screen.bottom) / 2 + 100,
    };
    let start = *from.unwrap_or(&middle);
    let shape = (width(&start), height(&start));
    let on_top = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    // SAFETY: windows of this thread, and live values of the sizes told.
    unsafe {
        let hwnd = CreateWindowExW(
            on_top,
            WIDGET,
            None,
            // Windows gives a frame round corners and a shadow.
            WS_POPUP | WS_CAPTION | WS_THICKFRAME,
            start.left,
            start.top,
            shape.0,
            shape.1,
            None,
            None,
            None,
            None,
        )?;
        let rest = || {
            let button = CreateWindowExW(
                on_top | WS_EX_LAYERED,
                BUTTON,
                None,
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(hwnd),
                None,
                None,
                None,
            )?;
            Ok::<_, windows::core::Error>((button, DwmRegisterThumbnail(hwnd, source)?))
        };
        let (button, picture) = rest().inspect_err(|_| {
            // The icon goes with its owner.
            let _ = DestroyWindow(hwnd);
        })?;
        let set = |what: DWMWINDOWATTRIBUTE, value: i32| {
            let size = size_of_val(&value) as u32;
            let _ = DwmSetWindowAttribute(hwnd, what, (&raw const value).cast(), size);
        };
        set(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND.0);
        set(DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
        set(DWMWA_TRANSITIONS_FORCEDISABLED, 1);
        let dpi = dpi(hwnd);
        let size = size(shape, dpi);
        let others: Vec<RECT> = ALL.with_borrow(|all| all.iter().map(|w| w.rest).collect());
        let beside = (scaled(places::GAP, dpi), &others[..]);
        let rest = area(places::place_new(&start, size, &screen, side, beside), size);
        Ok(Widget {
            hwnd,
            button,
            source,
            picture,
            shape,
            icon: icon_of(source),
            title: title(source),
            to,
            reachable: true,
            at: if from.is_some() { start } else { rest },
            rest,
            small: if from.is_some() { 0.0 } else { 1.0 },
            motion: None,
            hot: false,
            on_button: false,
            warm: 0.0,
            stepped: Instant::now(),
            press: None,
            life: Life::Coming,
            returns: None,
            events: tools.events.clone(),
        })
    }
}

/// The window is out of sight now, so its widget flies to its place. Or it stays:
/// then there is no widget.
fn hidden(source: isize, done: bool) {
    let Some(hwnd) = of(source) else {
        return;
    };
    if !done {
        return close(hwnd);
    }
    with(hwnd, |w| {
        if w.life == Life::Coming {
            (w.life, w.motion) = (Life::Here, Some(w.way_to(w.rest, 1.0)));
        }
    });
    if !moves_allowed() {
        with(hwnd, Widget::arrive);
    }
    render(hwnd, true);
}

/// Back to where the window is. It is only to be seen again once the widget is
/// there and looks like it.
fn come_back(source: isize, how: Return, tools: &Tools) {
    let window = HWND(source as _);
    let Some(hwnd) = of(source) else {
        return tools.veil.give_back(window, how, Box::new(|_| {}));
    };
    let there = frame(window).filter(|_| is_open(window) && !is_minimized(window));
    // The hand is quicker.
    let in_hand = matches!(how, Return::InHand(_));
    let flies = there.filter(|_| !in_hand && moves_allowed());
    // SAFETY: plain window calls.
    let _ = unsafe { ReleaseCapture() };
    let done = with(hwnd, |w| {
        (w.press, w.hot) = (None, false);
        match (w.life, flies) {
            (Life::Here, Some(there)) => {
                (w.life, w.motion) = (Life::Going(how), Some(w.way_to(there, 0.0)));
                false
            }
            (Life::Going(_), _) if !in_hand => {
                w.life = Life::Going(how);
                false
            }
            (Life::Done, _) => false,
            _ => {
                w.life = Life::Done;
                true
            }
        }
    });
    if done == Some(true) {
        show_again(source, how, tools);
    }
}

fn show_again(source: isize, how: Return, tools: &Tools) {
    let line = tools.line.clone();
    let told = move |_| line.tell(Order::Shown(source));
    tools.veil.give_back(HWND(source as _), how, Box::new(told));
}

fn close(hwnd: HWND) {
    let gone = ALL.with_borrow_mut(|all| {
        let at = all.iter().position(|w| w.hwnd == hwnd)?;
        Some(all.remove(at))
    });
    if let Some(widget) = gone {
        // SAFETY: windows of this thread. The icon goes with its owner.
        unsafe {
            let _ = DwmUnregisterThumbnail(widget.picture);
            let _ = DestroyWindow(widget.hwnd);
        }
    }
}

pub fn close_all() {
    everyone().into_iter().for_each(close);
}

impl Widget {
    fn way_to(&self, to: RECT, small: f32) -> Motion {
        Motion {
            from: self.at,
            to,
            small: (self.small, small),
            begun: Instant::now(),
        }
    }

    /// At the end of its way, whichever that is.
    fn arrive(&mut self) {
        if let Some(motion) = self.motion.take() {
            (self.at, self.small) = (motion.to, motion.small.1);
        }
    }

    /// Goes on with whatever moves. Whether anything did, and whether it is back
    /// at its window.
    fn step(&mut self, now: Instant) -> (bool, Option<Return>) {
        let passed = now.duration_since(self.stepped).as_secs_f32();
        self.stepped = now;
        let mut moves = false;
        let mut back = None;
        if let Some(motion) = self.motion {
            let time = motion.begun.elapsed().as_secs_f32() / FLIGHT.as_secs_f32();
            let way = places::softly(time);
            self.at = places::between(&motion.from, &motion.to, way);
            self.small = motion.small.0 + (motion.small.1 - motion.small.0) * way;
            moves = true;
            if time >= 1.0 {
                self.arrive();
                if let Life::Going(how) = self.life {
                    (self.life, back) = (Life::Done, Some(how));
                }
            }
        }
        let drags = self.press.is_some_and(|press| press.drags);
        let warm = if self.hot && !drags && self.life == Life::Here {
            1.0
        } else {
            0.0
        };
        if (self.warm - warm).abs() > f32::EPSILON {
            // After a rest the first step is a small one.
            let most = passed.min(0.02) / WARMING.as_secs_f32();
            self.warm += (warm - self.warm).clamp(-most, most);
            moves = true;
        }
        (moves, back)
    }
}

/// Moves all that moves by one picture of the screen. Whether there was any.
pub fn step(tools: &Tools) -> bool {
    let (now, mut moved) = (Instant::now(), false);
    for hwnd in everyone() {
        let step = with(hwnd, |w| (w.step(now), w.source.0 as isize));
        let Some(((moves, back), source)) = step else {
            continue;
        };
        if moves {
            render(hwnd, false);
            moved = true;
        }
        if let Some(how) = back {
            show_again(source, how, tools);
        }
    }
    if moved {
        // SAFETY: only waits for the screen.
        let _ = unsafe { DwmFlush() };
    }
    moved
}

/// Follows the names and the shapes of the windows, and the size of the screen.
pub fn look_again() {
    for hwnd in everyone() {
        let known = with(hwnd, |w| (w.source, w.at, w.shape));
        let Some((source, at, old)) = known else {
            continue;
        };
        let (dpi, screen, title) = (dpi(hwnd), screen_of(hwnd), title(source));
        let shape = frame(source).filter(|_| is_open(source) && !is_minimized(source));
        let shape = shape.map_or(old, |now| (width(&now), height(&now)));
        let new = places::resized(&at, size(shape, dpi), &screen);
        let changed = with(hwnd, |w| {
            let rests = w.life == Life::Here && w.motion.is_none() && w.press.is_none();
            let changed = rests && (w.at != new || w.shape != shape) || w.title != title;
            if rests {
                (w.at, w.rest, w.shape) = (new, new, shape);
            }
            w.title = title;
            changed
        });
        if changed == Some(true) {
            render(hwnd, false);
        }
    }
}

fn repaint(hwnd: HWND) {
    // SAFETY: a window of this thread.
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// Brings all of a widget to where it is and how it looks now.
fn render(hwnd: HWND, first: bool) {
    let known = with(hwnd, |w| {
        let held = w.press.is_some_and(|press| press.on_button);
        let look = (w.on_button || held, held);
        (w.at, w.small, w.warm, (w.button, look), w.picture, w.shape)
    });
    let Some((at, small, warm, (button, (hot, held)), picture, shape)) = known else {
        return;
    };
    let dpi = dpi(hwnd);
    let above = picture_area(&at, small, dpi);
    let shape = (shape.0.max(1) as u32, shape.1.max(1) as u32);
    // SAFETY: windows and a picture of this thread, and live values.
    unsafe {
        let mut flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        if !first {
            flags |= SWP_NOZORDER;
        }
        let (wide, high) = (width(&at), height(&at));
        let top = Some(HWND_TOPMOST);
        let _ = SetWindowPos(hwnd, top, at.left, at.top, wide, high, flags);
        let about = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
            rcDestination: fitted(shape, &above),
            opacity: (255.0 - DIMMED * warm) as u8,
            fVisible: BOOL(1),
            ..Default::default()
        };
        let _ = DwmUpdateThumbnailProperties(picture, &about);
        repaint(hwnd);
        let _ = UpdateWindow(hwnd);
        if warm > 0.0 {
            let place = look::button_area(&above, dpi);
            let (x, y) = (at.left + place.left, at.top + place.top);
            look::button(dpi, hot, held).show_faded(button, x, y, (warm * 255.0) as u8);
            let _ = ShowWindow(button, SW_SHOWNOACTIVATE);
        } else {
            let _ = ShowWindow(button, SW_HIDE);
        }
    }
}

/// How high the row with the name is.
fn row(small: f32, dpi: u32) -> i32 {
    (scaled(places::ROW, dpi) as f32 * small).round() as i32
}

/// The part of a widget with the picture, seen from its corner.
fn picture_area(at: &RECT, small: f32, dpi: u32) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: width(at),
        bottom: (height(at) - row(small, dpi)).max(1),
    }
}

fn paint(hwnd: HWND) {
    // Painting asks the window for this and that, so nothing stays borrowed.
    let known = with(hwnd, |w| {
        let line = match (w.on_button, w.reachable) {
            (true, _) => "Bring it back to this PC".to_owned(),
            (_, true) => format!("On {}", w.to),
            (_, false) => format!("{} is out of reach", w.to),
        };
        (
            w.at,
            (w.small, w.warm),
            w.icon,
            w.title.clone(),
            line,
            w.on_button,
        )
    });
    let Some((at, (small, warm), icon, title, line, inviting)) = known else {
        return;
    };
    let dpi = dpi(hwnd);
    let inside = RECT {
        left: 0,
        top: 0,
        right: width(&at),
        bottom: height(&at),
    };
    let about = Row {
        icon,
        title: &title,
        line: &line,
        inviting,
    };
    look::paint(hwnd, &inside, row(small, dpi), (small, warm), &about, dpi);
}

/// The place of a mouse message on the screen.
fn place_of(hwnd: HWND, l: LPARAM) -> POINT {
    let part = |shift: isize| i32::from((l.0 >> shift) as i16);
    let mut at = POINT {
        x: part(0),
        y: part(16),
    };
    // SAFETY: a live variable.
    let _ = unsafe { ClientToScreen(hwnd, &mut at) };
    at
}

/// The mouse has moved over a widget, or anywhere while it is held.
fn moved(hwnd: HWND, on_button: bool, at: POINT) {
    let far = scaled(DRAG, dpi(hwnd));
    let known = with(hwnd, |w| {
        if w.life != Life::Here {
            return None;
        }
        let Some(press) = &mut w.press else {
            let before = (w.hot, w.on_button);
            (w.hot, w.on_button) = (true, on_button);
            return Some((None, before != (true, on_button)));
        };
        let way = (at.x - press.from.x).abs().max((at.y - press.from.y).abs());
        if way > far && !press.drags {
            press.drags = true;
            (w.motion, w.on_button) = (None, false);
        }
        let grab = press.drags.then_some((press.grab, w.shape));
        Some((grab, false))
    });
    match known.flatten() {
        Some((Some((grab, shape)), _)) => drag(hwnd, at, grab, shape),
        Some((None, true)) => render(hwnd, false),
        _ => {}
    }
}

/// It follows the mouse, stays on its screen, and sticks to an edge of it when
/// it is near one.
fn drag(hwnd: HWND, at: POINT, grab: (i32, i32), shape: (i32, i32)) {
    let dpi = dpi(hwnd);
    let size = size(shape, dpi);
    // SAFETY: a plain query.
    let screen = work_area(unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) });
    // On another screen it may be smaller than where it was taken.
    let wanted = POINT {
        x: at.x - grab.0.min(size.0),
        y: at.y - grab.1.min(size.1),
    };
    let kept = places::keep_in(wanted, size, &screen);
    let place = places::stick(kept, size, &screen, scaled(places::NEAR, dpi));
    let now = area(place, size);
    if with(hwnd, |w| std::mem::replace(&mut w.at, now) != now) == Some(true) {
        with(hwnd, |w| w.rest = now);
        render(hwnd, false);
    }
}

fn pressed(hwnd: HWND, on_button: bool, at: POINT) {
    let taken = with(hwnd, |w| {
        let here = w.life == Life::Here;
        if here {
            w.press = Some(Press {
                from: at,
                grab: (at.x - w.at.left, at.y - w.at.top),
                on_button,
                drags: false,
            });
        }
        here.then_some(w.hwnd)
    });
    if let Some(Some(widget)) = taken {
        // SAFETY: a window of this thread.
        unsafe { SetCapture(widget) };
        render(widget, false);
    }
}

fn released(hwnd: HWND, at: POINT) {
    let press = with(hwnd, |w| w.press.take()).flatten();
    // SAFETY: a plain window call.
    let _ = unsafe { ReleaseCapture() };
    let dpi = dpi(hwnd);
    let wanted = with(hwnd, |w| {
        let button = look::button_area(&picture_area(&w.at, w.small, dpi), dpi);
        let inside = POINT {
            x: at.x - w.at.left,
            y: at.y - w.at.top,
        };
        let on = look::is_on(&button, inside);
        let clicked = press.is_some_and(|press| press.on_button && !press.drags);
        if clicked && on && w.life == Life::Here {
            let id = WindowId(w.source.0 as u64);
            let _ = w.events.try_send(AwayEvent::Wanted(id));
        }
    });
    if wanted.is_some() {
        render(hwnd, false);
        // The mouse may be somewhere else by now.
        left(hwnd);
    }
}

/// The mouse may have left the widget, or only gone from the picture to the icon.
fn left(hwnd: HWND) {
    let mut at = POINT::default();
    // SAFETY: a live variable.
    let known = unsafe { GetCursorPos(&mut at) }.is_ok();
    let gone = with(hwnd, |w| {
        let gone = w.press.is_none() && !(known && look::is_on(&w.at, at));
        if gone {
            (w.hot, w.on_button) = (false, false);
        }
        gone
    });
    if gone == Some(true) {
        repaint(hwnd);
    }
}

unsafe extern "system" fn on_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // No panic may reach Windows (I5).
    let done = catch_unwind(AssertUnwindSafe(|| answer(hwnd, msg, w, l))).unwrap_or_default();
    // SAFETY: the message as it came.
    done.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, w, l) })
}

/// `None` leaves the message to Windows.
fn answer(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    let done = Some(LRESULT(0));
    match msg {
        // All of it is ours, up to the edges.
        WM_NCCALCSIZE if w.0 != 0 => return done,
        WM_NCHITTEST => return Some(LRESULT(HTCLIENT as isize)),
        // The keyboard stays where it is.
        WM_MOUSEACTIVATE => return Some(LRESULT(MA_NOACTIVATE as isize)),
        WM_ERASEBKGND => return Some(LRESULT(1)),
        // Its size follows the screen it is on by itself.
        WM_DPICHANGED | WM_CLOSE => return done,
        _ => {}
    }
    let (widget, is_button) = with(hwnd, |w| (w.hwnd, w.button == hwnd))?;
    match msg {
        WM_PAINT if !is_button => paint(widget),
        WM_SETCURSOR => {
            let shape = if is_button { IDC_HAND } else { IDC_ARROW };
            // SAFETY: a cursor of Windows' own.
            unsafe { SetCursor(LoadCursorW(None, shape).ok()) };
            return Some(LRESULT(1));
        }
        WM_MOUSEMOVE => {
            let mut leaves = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            moved(widget, is_button, place_of(hwnd, l));
            // SAFETY: a complete order.
            let _ = unsafe { TrackMouseEvent(&mut leaves) };
        }
        WM_MOUSELEAVE => left(widget),
        WM_LBUTTONDOWN => pressed(widget, is_button, place_of(hwnd, l)),
        WM_LBUTTONUP => released(widget, place_of(hwnd, l)),
        WM_CAPTURECHANGED => {
            with(widget, |w| w.press = None);
        }
        _ => return None,
    }
    done
}
