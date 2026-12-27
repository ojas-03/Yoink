//! The windows of the widgets, and what the mouse does with them.

use std::cell::{Cell, RefCell};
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
    MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint, MonitorFromWindow, UpdateWindow,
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
use super::edge::{self, Way};
use super::look::{self, Row};
use super::places::{self, area};
use super::{Order, Tools};

/// The layered windows on a widget, as the live picture covers all that is painted in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    /// Brings the window back.
    Back,
    /// Makes an icon of the widget.
    Fold,
}

const BUTTONS: [Button; 2] = [Button::Back, Button::Fold];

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
    /// From the corner of the widget, or of the icon, to the mouse.
    grab: (i32, i32),
    on: Option<Button>,
    drags: bool,
}

/// A widget that is only an icon at an edge of the screen.
#[derive(Debug, Clone, Copy)]
struct Tab {
    way: Way,
    /// Where it is on that, and where it goes.
    place: f32,
    to: i32,
    /// So much of it lies outside the screen.
    beyond: i32,
}

impl Tab {
    /// Where it is when its name has come out this far, of 1.
    fn area(&self, out: f32, dpi: u32) -> RECT {
        let (small, wide) = (self.way.size, scaled(places::WIDE, dpi));
        let wide = small + ((wide - small) as f32 * out).round() as i32;
        self.way.area(self.place.round() as i32, wide, self.beyond)
    }
}

#[derive(Debug, Clone, Copy)]
struct Motion {
    from: RECT,
    to: RECT,
    small: (f32, f32),
    folded: (f32, f32),
    begun: Instant,
}

struct Widget {
    hwnd: HWND,
    /// As in [`BUTTONS`].
    buttons: [HWND; 2],
    source: HWND,
    /// The live picture.
    picture: isize,
    /// The sides of the window.
    shape: (i32, i32),
    icon: HICON,
    title: String,
    to: String,
    /// Where that PC lies.
    side: Side,
    reachable: bool,
    at: RECT,
    /// Its place as a widget, once it has arrived.
    rest: RECT,
    tab: Option<Tab>,
    /// Of 1: 0 when it looks like its window, 1 when it is a widget or an icon.
    small: f32,
    /// Of 1: 1 when it is an icon.
    folded: f32,
    motion: Option<Motion>,
    /// The mouse is over it, and on one of the buttons.
    hot: bool,
    on: Option<Button>,
    /// Of 1: how far the buttons have come out, or the name beside an icon.
    warm: f32,
    stepped: Instant,
    press: Option<Press>,
    life: Life,
    /// How it is about to come back.
    returns: Option<Return>,
    events: async_channel::Sender<AwayEvent>,
    /// Of its screen, times 96.
    dpi: u32,
}

thread_local! {
    /// The widgets of this thread.
    static ALL: RefCell<Vec<Widget>> = const { RefCell::new(Vec::new()) };
    /// Where the last icon was put, of 1 on its way around the screen.
    static LAST: Cell<Option<f32>> = const { Cell::new(None) };
}

/// Does `f` with what is known about a widget, which may also be named by one of its
/// buttons. No window calls in there.
fn with<R>(hwnd: HWND, f: impl FnOnce(&mut Widget) -> R) -> Option<R> {
    ALL.with(|all| {
        let mut all = all.try_borrow_mut().ok()?;
        let known = all
            .iter_mut()
            .find(|w| w.hwnd == hwnd || w.buttons.contains(&hwnd));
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
                    (w.life, w.motion) = (Life::Here, Some(w.way_to(w.rest, 1.0, 0.0)));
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
        let button = |name: PCWSTR| {
            let style = on_top | WS_EX_LAYERED;
            let owner = Some(hwnd);
            CreateWindowExW(
                style, BUTTON, name, WS_POPUP, 0, 0, 1, 1, owner, None, None, None,
            )
        };
        let rest = || {
            let buttons = [button(w!("back"))?, button(w!("fold"))?];
            Ok::<_, windows::core::Error>((buttons, DwmRegisterThumbnail(hwnd, source)?))
        };
        let (buttons, picture) = rest().inspect_err(|_| {
            // The buttons go with their owner.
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
        let others = widgets_but(hwnd);
        let beside = (scaled(places::GAP, dpi), &others[..]);
        let rest = area(places::place_new(&start, size, &screen, side, beside), size);
        Ok(Widget {
            hwnd,
            buttons,
            source,
            picture,
            shape,
            icon: icon_of(source),
            title: title(source),
            to,
            side,
            reachable: true,
            at: if from.is_some() { start } else { rest },
            rest,
            tab: None,
            small: if from.is_some() { 0.0 } else { 1.0 },
            folded: 0.0,
            motion: None,
            hot: false,
            on: None,
            warm: 0.0,
            stepped: Instant::now(),
            press: None,
            life: Life::Coming,
            returns: None,
            events: tools.events.clone(),
            dpi,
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
            (w.life, w.motion) = (Life::Here, Some(w.way_to(w.rest, 1.0, 0.0)));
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
        (w.press, w.hot, w.tab) = (None, false, None);
        match (w.life, flies) {
            (Life::Here, Some(there)) => {
                (w.life, w.motion) = (Life::Going(how), Some(w.way_to(there, 0.0, 0.0)));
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
        // SAFETY: windows of this thread. The buttons go with their owner.
        unsafe {
            let _ = DwmUnregisterThumbnail(widget.picture);
            let _ = DestroyWindow(widget.hwnd);
        }
    }
}

pub fn close_all() {
    everyone().into_iter().for_each(close);
}

/// Where all the others are that are no icons.
fn widgets_but(hwnd: HWND) -> Vec<RECT> {
    ALL.with_borrow(|all| {
        let others = all.iter().filter(|w| w.hwnd != hwnd && w.tab.is_none());
        others.map(|w| w.rest).collect()
    })
}

/// The way for icons around this screen, and which places the others have there.
fn way_around(hwnd: HWND, screen: RECT, dpi: u32) -> (Way, Vec<i32>) {
    let way = Way {
        screen,
        size: scaled(edge::TAB, dpi),
        gap: scaled(edge::GAP, dpi),
    };
    let others = ALL.with_borrow(|all| {
        let tabs = all.iter().filter(|w| w.hwnd != hwnd).filter_map(|w| w.tab);
        let here = tabs.filter(|tab| tab.way.screen == screen);
        here.map(|tab| tab.to).collect()
    });
    (way, others)
}

/// How much of an icon at this place may lie outside its screen: nothing where the next
/// screen begins.
fn beyond(way: &Way, place: i32, dpi: u32) -> i32 {
    let (side, at) = way.at(place);
    let (half, far) = (way.size / 2, scaled(edge::BEYOND, dpi));
    let outside = match side {
        Side::Left => (at.x - far, at.y + half),
        Side::Top => (at.x + half, at.y - far),
        Side::Right | Side::Bottom => (at.x + way.size + far, at.y + half),
    };
    let outside = POINT {
        x: outside.0,
        y: outside.1,
    };
    // SAFETY: a plain query.
    let next = unsafe { MonitorFromPoint(outside, MONITOR_DEFAULTTONULL) };
    if next.is_invalid() { far } else { 0 }
}

/// The widget becomes an icon at the edge: at the right one, or where the last one was
/// put.
fn fold(hwnd: HWND) {
    let (screen, dpi) = (screen_of(hwnd), dpi(hwnd));
    let (way, others) = way_around(hwnd, screen, dpi);
    let folded = with(hwnd, |w| {
        let middle = POINT {
            x: (w.at.left + w.at.right) / 2,
            y: (w.at.top + w.at.bottom) / 2,
        };
        let last = LAST.get().map(|part| (part * way.end() as f32) as i32);
        let wanted = last.unwrap_or_else(|| way.at_edge(Side::Right, middle));
        way.free(wanted, &others)
    });
    let Some(to) = folded else {
        return;
    };
    let tab = Tab {
        way,
        place: to as f32,
        to,
        beyond: beyond(&way, to, dpi),
    };
    with(hwnd, |w| {
        (w.tab, w.hot, w.on, w.warm) = (Some(tab), false, None, 0.0);
        w.motion = Some(w.way_to(tab.area(0.0, dpi), 1.0, 1.0));
    });
    if !moves_allowed() {
        with(hwnd, Widget::arrive);
    }
    render(hwnd, true);
}

/// The icon becomes a widget again, where that was before if nothing else is there now.
fn unfold(hwnd: HWND) {
    let (screen, dpi) = (screen_of(hwnd), dpi(hwnd));
    let others = widgets_but(hwnd);
    with(hwnd, |w| {
        let size = size(w.shape, dpi);
        let from = places::resized(&w.rest, size, &screen);
        w.rest = if others.iter().any(|other| places::meets(&from, other)) {
            let beside = (scaled(places::GAP, dpi), &others[..]);
            area(
                places::place_new(&from, size, &screen, w.side, beside),
                size,
            )
        } else {
            from
        };
        (w.tab, w.hot, w.warm) = (None, false, 0.0);
        w.motion = Some(w.way_to(w.rest, 1.0, 0.0));
    });
    if !moves_allowed() {
        with(hwnd, Widget::arrive);
    }
    render(hwnd, true);
}

impl Widget {
    fn way_to(&self, to: RECT, small: f32, folded: f32) -> Motion {
        Motion {
            from: self.at,
            to,
            small: (self.small, small),
            folded: (self.folded, folded),
            begun: Instant::now(),
        }
    }

    /// At the end of its way, whichever that is.
    fn arrive(&mut self) {
        if let Some(motion) = self.motion.take() {
            (self.at, self.small, self.folded) = (motion.to, motion.small.1, motion.folded.1);
        }
    }

    /// Whether anything of it is open to the mouse: not on a way.
    fn rests(&self) -> bool {
        self.life == Life::Here && self.motion.is_none()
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
            let part = |(from, to): (f32, f32)| from + (to - from) * way;
            (self.small, self.folded) = (part(motion.small), part(motion.folded));
            moves = true;
            if time >= 1.0 {
                self.arrive();
                if let Life::Going(how) = self.life {
                    (self.life, back) = (Life::Done, Some(how));
                }
            }
        }
        let drags = self.press.is_some_and(|press| press.drags);
        let warm = if self.hot && !drags && self.rests() {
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
        if let Some(tab) = self.tab.as_mut().filter(|_| self.motion.is_none())
            && (moves || tab.place != tab.to as f32)
        {
            tab.place = edge::glide(tab.place, tab.to, passed);
            self.at = tab.area(places::softly(self.warm), self.dpi);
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
        let known = with(hwnd, |w| (w.source, w.at, w.shape, w.tab));
        let Some((source, at, old, tab)) = known else {
            continue;
        };
        let (dpi, screen, title) = (dpi(hwnd), screen_of(hwnd), title(source));
        let shape = frame(source).filter(|_| is_open(source) && !is_minimized(source));
        let shape = shape.map_or(old, |now| (width(&now), height(&now)));
        let tab = tab.map(|tab| {
            let (way, _) = way_around(hwnd, screen, dpi);
            if way == tab.way {
                return tab;
            }
            let part = tab.to as f32 / tab.way.end().max(1) as f32;
            let to = (part * way.end() as f32) as i32;
            let (place, beyond) = (to as f32, beyond(&way, to, dpi));
            Tab {
                way,
                place,
                to,
                beyond,
            }
        });
        let new = match tab {
            Some(tab) => tab.area(0.0, dpi),
            None => places::resized(&at, size(shape, dpi), &screen),
        };
        let changed = with(hwnd, |w| {
            let rests = w.rests() && w.press.is_none() && w.warm <= 0.0;
            let changed = rests && (w.at != new || w.shape != shape) || w.title != title;
            if rests {
                (w.at, w.shape, w.tab) = (new, shape, tab);
                if tab.is_none() {
                    w.rest = new;
                }
            }
            (w.title, w.dpi) = (title, dpi);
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
        let held = w.press.and_then(|press| press.on);
        // Those of an icon have no room.
        let out = if w.folded > 0.0 { 0.0 } else { w.warm };
        let hot = held.or(w.on);
        let looks = (w.buttons, (hot, held), out);
        (w.at, w.small, w.folded, looks, w.picture, w.shape)
    });
    let Some((at, small, folded, (buttons, (hot, held), out), picture, shape)) = known else {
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
            opacity: ((255.0 - DIMMED * out) * (1.0 - folded)) as u8,
            // Behind an icon Windows has nothing to draw.
            fVisible: BOOL::from(folded < 1.0),
            ..Default::default()
        };
        let _ = DwmUpdateThumbnailProperties(picture, &about);
        repaint(hwnd);
        let _ = UpdateWindow(hwnd);
        for (window, button) in buttons.into_iter().zip(BUTTONS) {
            if out <= 0.0 {
                let _ = ShowWindow(window, SW_HIDE);
                continue;
            }
            let place = look::button_area(&above, button, dpi);
            let (x, y) = (at.left + place.left, at.top + place.top);
            let look = (hot == Some(button), held == Some(button));
            look::button(button, dpi, look).show_faded(window, x, y, (out * 255.0) as u8);
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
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
        let line = match (w.on, w.reachable) {
            (Some(Button::Back), _) => "Bring it back to this PC".to_owned(),
            (Some(Button::Fold), _) => "Shrink it to an icon".to_owned(),
            (None, true) => format!("On {}", w.to),
            (None, false) => format!("{} is out of reach", w.to),
        };
        let tab = w.tab.map(|tab| {
            let place = tab.to;
            (tab.way.at(place).0, tab.way.grows_right(place), tab.beyond)
        });
        let looks = (w.small, w.warm, w.folded);
        (w.at, looks, w.icon, w.title.clone(), line, w.on, tab)
    });
    let Some((at, (small, warm, folded), icon, title, line, on, tab)) = known else {
        return;
    };
    let dpi = dpi(hwnd);
    let inside = RECT {
        left: 0,
        top: 0,
        right: width(&at),
        bottom: height(&at),
    };
    let (side, grows_right, beyond) = tab.unwrap_or((Side::Bottom, true, 0));
    let about = Row {
        icon,
        title: &title,
        line: &line,
        inviting: on.is_some(),
        folded,
        icon_right: !grows_right,
        // What lies outside the screen has nothing in it.
        margins: match side {
            Side::Left => (beyond, 0),
            Side::Right => (0, beyond),
            Side::Top | Side::Bottom => (0, 0),
        },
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
fn moved(hwnd: HWND, on: Option<Button>, at: POINT) {
    let far = scaled(DRAG, dpi(hwnd));
    let known = with(hwnd, |w| {
        if w.life != Life::Here {
            return None;
        }
        let Some(press) = &mut w.press else {
            let before = (w.hot, w.on);
            (w.hot, w.on) = (true, on);
            return Some((None, before != (true, on)));
        };
        let way = (at.x - press.from.x).abs().max((at.y - press.from.y).abs());
        if way > far && !press.drags {
            press.drags = true;
            (w.motion, w.on) = (None, None);
        }
        let grab = press.drags.then_some((press.grab, w.shape));
        Some((grab, false))
    });
    if with(hwnd, |w| w.tab.is_some()) == Some(true) {
        if let Some((Some((grab, _)), _)) = known.flatten() {
            return drag_tab(hwnd, at, grab);
        }
        return render(hwnd, false);
    }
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

/// An icon goes along the edges, as near to the mouse as they are.
fn drag_tab(hwnd: HWND, at: POINT, grab: (i32, i32)) {
    // SAFETY: a plain query.
    let screen = work_area(unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) });
    let dpi = dpi(hwnd);
    let (way, _) = way_around(hwnd, screen, dpi);
    let known = with(hwnd, |w| w.tab).flatten();
    let Some(tab) = known else {
        return;
    };
    let middle = POINT {
        x: at.x - grab.0 + way.size / 2,
        y: at.y - grab.1 + way.size / 2,
    };
    let (now, place) = if way == tab.way {
        (tab.to, tab.place)
    } else {
        // On another screen.
        let to = way.nearest(middle, 0);
        (to, to as f32)
    };
    let to = way.nearest(middle, now);
    let beyond = beyond(&way, to, dpi);
    with(hwnd, |w| {
        w.tab = Some(Tab {
            way,
            place,
            to,
            beyond,
        });
        w.dpi = dpi;
        w.step(Instant::now());
    });
    render(hwnd, false);
}

/// An icon was let go of: it goes to where none of the others is, and the next one goes
/// there too.
fn settle(hwnd: HWND) {
    let known = with(hwnd, |w| w.tab.map(|tab| (tab, w.dpi))).flatten();
    let Some((mut tab, dpi)) = known else {
        return;
    };
    let (_, others) = way_around(hwnd, tab.way.screen, dpi);
    tab.to = tab.way.free(tab.to, &others);
    tab.beyond = beyond(&tab.way, tab.to, dpi);
    LAST.set(Some(tab.to as f32 / tab.way.end().max(1) as f32));
    with(hwnd, |w| w.tab = Some(tab));
}

fn pressed(hwnd: HWND, on: Option<Button>, at: POINT) {
    let taken = with(hwnd, |w| {
        let here = w.life == Life::Here && (w.tab.is_none() || w.motion.is_none());
        if here {
            let corner = w.tab.map(|tab| tab.way.at(tab.place as i32).1);
            let corner = corner.unwrap_or(POINT {
                x: w.at.left,
                y: w.at.top,
            });
            w.press = Some(Press {
                from: at,
                grab: (at.x - corner.x, at.y - corner.y),
                on,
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
    let known = with(hwnd, |w| {
        let picture = picture_area(&w.at, w.small, dpi);
        let inside = POINT {
            x: at.x - w.at.left,
            y: at.y - w.at.top,
        };
        // Only what was pressed and is still under the mouse.
        let clicked = press.filter(|press| !press.drags && w.rests());
        let button = clicked.and_then(|press| press.on).filter(|button| {
            let area = look::button_area(&picture, *button, dpi);
            look::is_on(&area, inside)
        });
        if button == Some(Button::Back) {
            let id = WindowId(w.source.0 as u64);
            let _ = w.events.try_send(AwayEvent::Wanted(id));
        }
        let opens = w.tab.is_some() && clicked.is_some() && look::is_on(&w.at, at);
        (button, opens, w.tab.is_some())
    });
    let Some((button, opens, is_tab)) = known else {
        return;
    };
    match (button, press) {
        _ if opens => return unfold(hwnd),
        (Some(Button::Fold), _) => return fold(hwnd),
        (_, Some(press)) if is_tab && press.drags => settle(hwnd),
        _ => {}
    }
    render(hwnd, false);
    // The mouse may be somewhere else by now.
    left(hwnd);
}

/// The mouse may have left the widget, or only gone from the picture to a button.
fn left(hwnd: HWND) {
    let mut at = POINT::default();
    // SAFETY: a live variable.
    let known = unsafe { GetCursorPos(&mut at) }.is_ok();
    let gone = with(hwnd, |w| {
        let gone = w.press.is_none() && !(known && look::is_on(&w.at, at));
        if gone {
            (w.hot, w.on) = (false, None);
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
    let (widget, on, is_tab) = with(hwnd, |w| {
        let on = w.buttons.iter().position(|button| *button == hwnd);
        (w.hwnd, on.map(|n| BUTTONS[n]), w.tab.is_some())
    })?;
    match msg {
        WM_PAINT if on.is_none() => paint(widget),
        WM_SETCURSOR => {
            let shape = if on.is_some() || is_tab {
                IDC_HAND
            } else {
                IDC_ARROW
            };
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
            moved(widget, on, place_of(hwnd, l));
            // SAFETY: a complete order.
            let _ = unsafe { TrackMouseEvent(&mut leaves) };
        }
        WM_MOUSELEAVE => left(widget),
        WM_LBUTTONDOWN => pressed(widget, on, place_of(hwnd, l)),
        WM_LBUTTONUP => released(widget, place_of(hwnd, l)),
        WM_CAPTURECHANGED => {
            with(widget, |w| w.press = None);
        }
        _ => return None,
    }
    done
}
