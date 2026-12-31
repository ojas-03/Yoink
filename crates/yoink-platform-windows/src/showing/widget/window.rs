//! The windows of the widgets, and what the mouse does with them. They lie on one pile
//! ([`pile`]), or all of them are one icon at an edge of the screen ([`edge`]).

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
    MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint, MonitorFromWindow, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GCLP_HICON, GetClassLongPtrW, HICON, HTCLIENT,
    HWND_TOPMOST, ICON_BIG, ICON_SMALL2, IDC_ARROW, IDC_HAND, IDI_APPLICATION, LoadCursorW,
    LoadIconW, MA_NOACTIVATE, RegisterClassW, SMTO_ABORTIFHUNG, SPI_GETCLIENTAREAANIMATION,
    SW_HIDE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageTimeoutW,
    SetCursor, SetWindowPos, ShowWindow, SystemParametersInfoW, WM_CAPTURECHANGED, WM_CLOSE,
    WM_DPICHANGED, WM_ERASEBKGND, WM_GETICON, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCHITTEST, WM_PAINT, WM_SETCURSOR, WNDCLASSW,
    WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR, Result, w};
use yoink_layout::Side;
use yoink_platform::{AwayEvent, Return, WindowId};

use super::super::places::{fitted, height, scaled, width};
use super::super::{frame, is_minimized, is_open, title};
use super::edge::{self, Way};
use super::look::{self, Row, Tone};
use super::pile::{self, Place, Steps};
use super::places::{self, area};
use super::{LOOK, Order, Tools};
use crate::input::own_cursor;

/// The layered windows on a widget, as the live picture covers all that is painted in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    /// Brings the window back.
    Back,
    /// Makes one icon of all widgets.
    Fold,
}

const BUTTONS: [Button; 2] = [Button::Back, Button::Fold];

pub const WIDGET: PCWSTR = w!("Yoink.Widget");
pub const BUTTON: PCWSTR = w!("Yoink.Widget.Button");

/// How long the way to the pile and back takes, how long the pile needs to spread out or
/// to lie together again, and those behind the one in the hand to follow it.
const FLIGHT: Duration = Duration::from_millis(240);
const SPREAD: Duration = Duration::from_millis(160);
const TRAIL: Duration = Duration::from_millis(90);
/// How long the buttons need to come out.
const WARMING: Duration = Duration::from_millis(120);
/// How long the mouse has to be on the pile until that spreads out, and beside it until
/// it lies together again. How often that is looked at meanwhile.
const OPENS_AFTER: Duration = Duration::from_millis(110);
const CLOSES_AFTER: Duration = Duration::from_millis(350);
const LOOK_AT_MOUSE: Duration = Duration::from_millis(30);
/// So far around the pile the mouse still counts as on it, at 96 dpi.
const AROUND: i32 = 8;
/// How far the mouse has to go with a button down until it drags, at 96 dpi.
const DRAG: i32 = 4;
/// One notch of the wheel.
const NOTCH: i32 = 120;
/// How long a program may take to say which icon it has.
const ICON_MS: u32 = 100;
/// How much the picture steps back behind the buttons, of 255.
const DIMMED: f32 = 90.0;

/// Where a widget is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    /// Its window is not out of sight yet.
    Coming,
    /// It belongs to the pile.
    Here,
    /// On the way back to where its window is.
    Going(Return),
    /// It is there and waits until its window is to be seen.
    Done,
}

/// The mouse button is down on one of them.
#[derive(Debug, Clone, Copy)]
struct Press {
    card: HWND,
    from: POINT,
    /// From the corner of that one, or of the icon, to the mouse.
    grab: (i32, i32),
    on: Option<Button>,
    drags: bool,
}

/// All widgets are only an icon at an edge of the screen.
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
    /// Where it is when the name has come out this far, of 1.
    fn area(&self, out: f32, dpi: u32) -> RECT {
        let (small, wide) = (self.way.size, scaled(edge::TAB_WIDE, dpi));
        let wide = small + ((wide - small) as f32 * out).round() as i32;
        self.way.area(self.place.round() as i32, wide, self.beyond)
    }
}

/// The part of a screen that windows may fill, and its scaling, times 96.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Screen {
    area: RECT,
    dpi: u32,
}

/// All widgets together.
struct Pile {
    /// Where it lies on that screen.
    place: Place,
    screen: Screen,
    /// Somebody has put it there, so it stays there when it is empty for a while. The
    /// screen is not known before the first widget if that was before a restart.
    moved: bool,
    tab: Option<Tab>,
    /// It is spread out, and this one begins.
    open: bool,
    from: usize,
    /// How far the wheel has been turned, less than a notch.
    turned: i32,
    /// Whether the mouse is on it, and since when.
    hot: bool,
    since: Instant,
    /// It was only just put down. Before it spreads out the mouse has to leave it.
    rests: bool,
    press: Option<Press>,
    /// The first one of these lies on top of all others.
    order: Vec<HWND>,
    /// When the icon has moved last.
    glided: Instant,
}

/// How a widget is to be seen, each part of 1.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pose {
    at: RECT,
    /// 0 when it looks like its window, 1 when it is a widget or an icon.
    small: f32,
    /// 1 when it is an icon.
    folded: f32,
    /// 1 when another one lies on it: then there is no picture on it.
    covered: f32,
}

impl Pose {
    fn between(from: &Self, to: &Self, way: f32) -> Self {
        let part = |from: f32, to: f32| from + (to - from) * way;
        Self {
            at: places::between(&from.at, &to.at, way),
            small: part(from.small, to.small),
            folded: part(from.folded, to.folded),
            covered: part(from.covered, to.covered),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Motion {
    from: Pose,
    to: Pose,
    begun: Instant,
    takes: Duration,
}

struct Widget {
    hwnd: HWND,
    /// As in [`BUTTONS`].
    buttons: [HWND; 2],
    source: HWND,
    /// The live picture, and where in the widget it is now and how strong. Windows needs a
    /// while to change that when it has much to do, so it only hears of what is different.
    picture: isize,
    shows: Option<(RECT, u8)>,
    /// The sides of the window.
    shape: (i32, i32),
    icon: HICON,
    /// The colour of that, if it has one.
    tint: Option<u32>,
    title: String,
    to: String,
    reachable: bool,
    now: Pose,
    motion: Option<Motion>,
    /// Where it belongs on the pile, and whether it is to be seen there.
    goal: Option<Pose>,
    seen: bool,
    /// The mouse is over it, and on one of the buttons.
    hot: bool,
    on: Option<Button>,
    /// Of 1: how far the buttons have come out, or the name beside the icon.
    warm: f32,
    stepped: Instant,
    life: Life,
    /// How it is about to come back.
    returns: Option<Return>,
    events: async_channel::Sender<AwayEvent>,
}

/// What a widget has to know about the pile to go on.
struct Around {
    tab: Option<Tab>,
    /// The buttons may come out, or the name.
    warms: bool,
    dpi: u32,
}

thread_local! {
    /// The widgets of this thread. The one that came last, or was in the hand last, is the
    /// last one here and the first one on the pile.
    static ALL: RefCell<Vec<Widget>> = const { RefCell::new(Vec::new()) };
    static PILE: RefCell<Pile> = RefCell::new(Pile::new());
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

/// Those on the pile, the first one on top, and the sides of their windows.
fn on_pile() -> Vec<(HWND, (i32, i32))> {
    ALL.with_borrow(|all| {
        let here = all.iter().rev().filter(|w| w.life == Life::Here);
        here.map(|w| (w.hwnd, w.shape)).collect()
    })
}

/// Until when nothing has to be looked at. `None` as long as there are no widgets.
pub fn pause() -> Option<Duration> {
    let busy = PILE.with_borrow(|pile| pile.hot || pile.open);
    let (any, hot) = ALL.with_borrow(|all| (!all.is_empty(), all.iter().any(|w| w.hot)));
    any.then_some(if busy || hot { LOOK_AT_MOUSE } else { LOOK })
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

fn screen_at(monitor: HMONITOR) -> Screen {
    let mut about = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dpi, mut same) = (96, 96);
    // SAFETY: live variables, one of which says its size.
    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut about);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut same);
    }
    let area = about.rcWork;
    Screen { area, dpi }
}

fn screen_under(at: POINT) -> Screen {
    // SAFETY: a plain query.
    screen_at(unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) })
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

fn middle(at: &RECT) -> POINT {
    POINT {
        x: (at.left + at.right) / 2,
        y: (at.top + at.bottom) / 2,
    }
}

impl Pile {
    fn new() -> Self {
        let screen = Screen {
            area: RECT::default(),
            dpi: 96,
        };
        Self {
            place: Place::default(),
            screen,
            moved: false,
            tab: None,
            open: false,
            from: 0,
            turned: 0,
            hot: false,
            since: Instant::now(),
            rests: false,
            press: None,
            order: Vec::new(),
            glided: Instant::now(),
        }
    }

    fn sizes(&self, here: &[(HWND, (i32, i32))]) -> Vec<(i32, i32)> {
        let shapes = here.iter().map(|(_, shape)| *shape);
        shapes.map(|shape| size(shape, self.screen.dpi)).collect()
    }

    fn steps(&self) -> Steps {
        Steps::at(self.screen.dpi)
    }

    /// Where each of them belongs, whether it is to be seen there, and how many lie on it.
    fn poses(&self, here: &[(HWND, (i32, i32))]) -> Vec<(Pose, bool, usize)> {
        let (small, folded, covered) = (1.0, 0.0, 0.0);
        if let Some(tab) = self.tab {
            let there = Tab {
                place: tab.to as f32,
                ..tab
            };
            let pose = Pose {
                at: there.area(0.0, self.screen.dpi),
                small,
                folded: 1.0,
                covered,
            };
            return (0..here.len()).map(|n| (pose, n == 0, n)).collect();
        }
        let (sizes, area, steps) = (self.sizes(here), &self.screen.area, self.steps());
        let cards = if self.open {
            pile::open(&self.place, &sizes, area, steps, self.from)
        } else {
            pile::closed(&self.place, &sizes, area, steps)
        };
        let pose = |card: pile::Card| Pose {
            at: card.at,
            small,
            folded,
            covered: if card.below > 0 { 1.0 } else { covered },
        };
        let all = cards.into_iter();
        all.map(|card| (pose(card), card.seen, card.below))
            .collect()
    }

    /// The one in the hand.
    fn held(&self) -> Option<HWND> {
        let press = self.press.filter(|press| press.drags);
        press.map(|press| press.card)
    }

    fn close(&mut self) {
        (self.open, self.from, self.turned) = (false, 0, 0);
    }

    /// The icon goes on to where it was drawn.
    fn glide(&mut self) {
        let passed = std::mem::replace(&mut self.glided, Instant::now()).elapsed();
        if let Some(tab) = &mut self.tab {
            tab.place = edge::glide(tab.place, tab.to, passed.as_secs_f32());
        }
    }

    /// The edge that the icon goes to from here.
    fn edge(&self) -> Side {
        let Place {
            right,
            x,
            bottom,
            y,
        } = self.place;
        match right {
            _ if !bottom && y == 0 && x > 0 => Side::Top,
            true => Side::Right,
            false => Side::Left,
        }
    }
}

/// Each of them goes to where it belongs now, and takes so long for that.
fn arrange(takes: Duration) {
    let here = on_pile();
    let (poses, held, order) = PILE.with_borrow_mut(|pile| {
        let poses = pile.poses(&here);
        // Whoever waits for room lies behind those that have some.
        let mut order: Vec<_> = here.iter().zip(&poses).collect();
        order.sort_by_key(|(_, (.., below))| *below);
        let order: Vec<HWND> = order.into_iter().map(|((hwnd, _), _)| *hwnd).collect();
        let new = pile.order != order;
        pile.order.clone_from(&order);
        (poses, pile.held(), new.then_some(order))
    });
    let moves = moves_allowed();
    for ((hwnd, _), (pose, seen, _)) in here.iter().zip(poses) {
        with(*hwnd, |w| {
            w.seen = seen;
            if w.goal.replace(pose) != Some(pose) {
                w.motion = Some(w.way_to(pose, takes));
            }
            // The one in the hand is always right there.
            if held == Some(*hwnd) || !moves {
                w.arrive();
            }
        });
    }
    for hwnd in order.into_iter().flatten().rev() {
        to_top(hwnd);
    }
    for (hwnd, _) in here {
        render(hwnd);
    }
}

fn to_top(hwnd: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    // SAFETY: a window of this thread.
    let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
}

pub fn follow(order: Order, tools: &Tools) {
    match order {
        Order::Leave(source, to) => leave(HWND(source as _), to, tools),
        Order::Hidden(source, done) => hidden(source, done),
        Order::Put(at) => {
            PILE.with_borrow_mut(|pile| (pile.place, pile.moved) = (at.into(), true));
            arrange(SPREAD);
        }
        Order::Reachable(source, reachable) => {
            if let Some(hwnd) = of(source) {
                with(hwnd, |w| w.reachable = reachable);
                repaint(hwnd);
            }
        }
        Order::Size(source, (w, h), whole) => {
            let size = (w as i32, h as i32);
            tools.veil.resize(HWND(source as _), size, whole);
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
fn leave(source: HWND, to: String, tools: &Tools) {
    let id = WindowId(source.0 as u64);
    let left = tools.events.clone();
    let left = move || {
        let _ = left.try_send(AwayEvent::Left(id));
    };
    if let Some(hwnd) = of(source.0 as isize) {
        let turned = with(hwnd, |w| {
            w.to.clone_from(&to);
            w.returns = None;
            if matches!(w.life, Life::Going(_)) {
                (w.life, w.goal) = (Life::Here, None);
            }
            w.life != Life::Done
        });
        if turned == Some(true) {
            left();
            arrange(FLIGHT);
            return repaint(hwnd);
        }
        close(hwnd);
    }
    if everyone().is_empty() {
        // SAFETY: a plain query.
        let screen = screen_at(unsafe { MonitorFromWindow(source, MONITOR_DEFAULTTONEAREST) });
        PILE.with_borrow_mut(|pile| {
            pile.close();
            if !pile.moved || pile.screen.area == RECT::default() {
                pile.screen = screen;
            }
        });
    }
    let from = frame(source).filter(|_| is_open(source) && !is_minimized(source));
    let widget = match make(source, from.as_ref(), to, tools) {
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
            render(hwnd);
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

fn make(source: HWND, from: Option<&RECT>, to: String, tools: &Tools) -> Result<Widget> {
    let shape = from.map_or((160, 100), |from| (width(from), height(from)));
    // Without a place of its own it is on the pile from the beginning.
    let start = from.copied().unwrap_or_else(|| {
        PILE.with_borrow(|pile| {
            let size = size(shape, pile.screen.dpi);
            pile.place.area(size, &pile.screen.area)
        })
    });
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
            width(&start),
            height(&start),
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
        let icon = icon_of(source);
        Ok(Widget {
            hwnd,
            buttons,
            source,
            picture,
            shows: None,
            shape,
            icon,
            tint: look::tint_of(icon),
            title: title(source),
            to,
            reachable: true,
            now: Pose {
                at: start,
                small: if from.is_some() { 0.0 } else { 1.0 },
                folded: 0.0,
                covered: 0.0,
            },
            motion: None,
            goal: None,
            seen: true,
            hot: false,
            on: None,
            warm: 0.0,
            stepped: Instant::now(),
            life: Life::Coming,
            returns: None,
            events: tools.events.clone(),
        })
    }
}

/// The window is out of sight now, so its widget flies onto the pile. Or it stays:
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
            w.life = Life::Here;
        }
    });
    arrange(FLIGHT);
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
    let holds = |press: &mut Press| press.card == hwnd;
    let held = PILE.with_borrow_mut(|pile| pile.press.take_if(holds));
    if held.is_some() {
        // SAFETY: a plain window call.
        let _ = unsafe { ReleaseCapture() };
    }
    let done = with(hwnd, |w| {
        (w.hot, w.on, w.goal) = (false, None, None);
        match (w.life, flies) {
            (Life::Here, Some(at)) => {
                let home = Pose {
                    at,
                    small: 0.0,
                    folded: 0.0,
                    covered: 0.0,
                };
                (w.life, w.motion) = (Life::Going(how), Some(w.way_to(home, FLIGHT)));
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
    arrange(SPREAD);
    // It flies over all the others, which close the gap.
    to_top(hwnd);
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
        arrange(SPREAD);
    }
    if everyone().is_empty() {
        // The next one is a widget again, wherever the icon was.
        PILE.with_borrow_mut(Pile::empty);
    }
}

pub fn close_all() {
    everyone().into_iter().for_each(close);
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

fn way_around(screen: &Screen) -> Way {
    Way {
        screen: screen.area,
        size: scaled(edge::TAB, screen.dpi),
        gap: scaled(edge::GAP, screen.dpi),
    }
}

impl Pile {
    /// All of them become one icon, at the edge where they lie or the nearer one. They are
    /// so `wide`.
    fn fold(&mut self, wide: i32) {
        let way = way_around(&self.screen);
        // Its lower end is where theirs was, or its upper one.
        let at = self.place.area((wide, way.size), &self.screen.area);
        let to = way.at_edge(self.edge(), middle(&at));
        self.close();
        self.hot = false;
        self.tab = Some(Tab {
            way,
            place: to as f32,
            to,
            beyond: beyond(&way, to, self.screen.dpi),
        });
    }

    /// The icon becomes a pile again.
    fn unfold(&mut self) {
        self.tab = None;
        (self.hot, self.rests) = (false, false);
    }

    /// Somebody has put the pile there, or the icon: then the pile goes there too.
    fn placed(&mut self) -> Place {
        if let Some(tab) = &self.tab {
            let at = tab.way.area(tab.to, tab.way.size, 0);
            self.place = Place::of(&at, &self.screen.area);
            // The icon cannot get closer to the lower edge.
            if self.place.bottom && self.place.y <= tab.way.gap {
                self.place.y = 0;
            }
        }
        self.moved = true;
        self.place
    }

    /// There is none any more. Where somebody has put it, the next one goes.
    fn empty(&mut self) {
        self.unfold();
        self.close();
        self.press = None;
    }
}

fn fold() {
    let first = on_pile().first().map(|(hwnd, _)| *hwnd);
    let first = first.and_then(|hwnd| with(hwnd, |w| w.goal));
    let Some(Some(first)) = first else {
        return;
    };
    PILE.with_borrow_mut(|pile| pile.fold(width(&first.at)));
    for hwnd in everyone() {
        with(hwnd, |w| (w.hot, w.on, w.warm) = (false, None, 0.0));
    }
    arrange(FLIGHT);
}

fn unfold() {
    PILE.with_borrow_mut(Pile::unfold);
    for hwnd in everyone() {
        with(hwnd, |w| (w.hot, w.warm) = (false, 0.0));
    }
    arrange(FLIGHT);
}

impl Widget {
    fn way_to(&self, to: Pose, takes: Duration) -> Motion {
        Motion {
            from: self.now,
            to,
            begun: Instant::now(),
            takes,
        }
    }

    /// At the end of its way, whichever that is.
    fn arrive(&mut self) {
        if let Some(motion) = self.motion.take() {
            self.now = motion.to;
        }
    }

    /// Whether anything of it is open to the mouse: not on a way.
    fn rests(&self) -> bool {
        self.life == Life::Here && self.motion.is_none()
    }

    /// Goes on with whatever moves. Whether anything did, and whether it is back
    /// at its window.
    fn step(&mut self, now: Instant, around: &Around) -> (bool, Option<Return>) {
        let passed = now.duration_since(self.stepped).as_secs_f32();
        self.stepped = now;
        let mut moves = false;
        let mut back = None;
        if let Some(motion) = self.motion {
            let time = motion.begun.elapsed().as_secs_f32() / motion.takes.as_secs_f32().max(0.001);
            self.now = Pose::between(&motion.from, &motion.to, places::softly(time));
            moves = true;
            if time >= 1.0 {
                self.arrive();
                if let Life::Going(how) = self.life {
                    (self.life, back) = (Life::Done, Some(how));
                }
            }
        }
        let warms = self.hot && around.warms && self.rests() && self.now.covered <= 0.0;
        let warm = if warms { 1.0 } else { 0.0 };
        if (self.warm - warm).abs() > f32::EPSILON {
            // After a rest the first step is a small one.
            let most = passed.min(0.02) / WARMING.as_secs_f32();
            self.warm += (warm - self.warm).clamp(-most, most);
            moves = true;
        }
        if let Some(tab) = around.tab.filter(|_| self.rests() && self.seen) {
            let at = tab.area(places::softly(self.warm), around.dpi);
            moves |= std::mem::replace(&mut self.now.at, at) != at;
        }
        (moves, back)
    }
}

/// Moves all that moves by one picture of the screen. Whether there was any.
pub fn step(tools: &Tools) -> bool {
    let (now, mut moved) = (Instant::now(), false);
    let several = on_pile().len() > 1;
    let around = PILE.with_borrow_mut(|pile| {
        pile.glide();
        let drags = pile.held().is_some();
        Around {
            tab: pile.tab,
            warms: !drags && (pile.tab.is_some() || pile.open || !several),
            dpi: pile.screen.dpi,
        }
    });
    for hwnd in everyone() {
        let step = with(hwnd, |w| (w.step(now, &around), w.source.0 as isize));
        let Some(((moves, back), source)) = step else {
            continue;
        };
        if moves {
            render(hwnd);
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
    let mut changed = false;
    for hwnd in everyone() {
        let Some(source) = with(hwnd, |w| w.source) else {
            continue;
        };
        let title = title(source);
        let shape = frame(source).filter(|_| is_open(source) && !is_minimized(source));
        let shape = shape.map(|now| (width(&now), height(&now)));
        let renamed = with(hwnd, |w| {
            let shape = shape.unwrap_or(w.shape);
            changed |= std::mem::replace(&mut w.shape, shape) != shape;
            let renamed = w.title != title;
            w.title = title;
            renamed
        });
        if renamed == Some(true) {
            repaint(hwnd);
        }
    }
    let first = on_pile().first().map(|(hwnd, _)| *hwnd);
    let first = first.and_then(|hwnd| with(hwnd, |w| w.goal));
    let Some(Some(first)) = first else {
        return;
    };
    let screen = screen_under(middle(&first.at));
    PILE.with_borrow_mut(|pile| {
        if pile.press.is_some() || pile.screen == screen {
            return;
        }
        (pile.screen, changed) = (screen, true);
        if let Some(tab) = &mut pile.tab {
            let way = way_around(&screen);
            let part = tab.to as f32 / tab.way.end().max(1) as f32;
            let to = (part * way.end() as f32) as i32;
            (tab.way, tab.place, tab.to) = (way, to as f32, to);
            tab.beyond = beyond(&way, to, screen.dpi);
        }
    });
    if changed {
        arrange(SPREAD);
    }
}

fn repaint(hwnd: HWND) {
    // SAFETY: a window of this thread.
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// Brings all of a widget to where it is and how it looks now.
fn render(hwnd: HWND) {
    let held = PILE.with_borrow(|pile| pile.press.and_then(|press| press.on));
    let known = with(hwnd, |w| {
        // Those of an icon have no room.
        let out = if w.now.folded > 0.0 { 0.0 } else { w.warm };
        let looks = (w.buttons, (held.or(w.on), held), out);
        let seen = w.seen || !w.rests();
        // One that lies on the pile has the same picture all the time, whatever size it has
        // on the way to its place there.
        let lies = w.life == Life::Here && w.now.small >= 1.0 && w.now.folded <= 0.0;
        let room = w.goal.filter(|_| lies).map_or(w.now.at, |goal| goal.at);
        let clear = match (1.0 - w.now.folded) * (1.0 - w.now.covered) {
            clear if lies && clear > 0.0 => 1.0,
            clear => clear,
        };
        (w.now, looks, (w.picture, room, clear), w.shape, seen)
    });
    let Some((now, (buttons, (hot, held), out), picture, shape, seen)) = known else {
        return;
    };
    let hide = |window: HWND| {
        // SAFETY: a window of this thread.
        let _ = unsafe { ShowWindow(window, SW_HIDE) };
    };
    if !seen {
        buttons.into_iter().chain([hwnd]).for_each(hide);
        return;
    }
    let (dpi, at) = (dpi(hwnd), now.at);
    let above = picture_area(&at, now.small, dpi);
    let shape = (shape.0.max(1) as u32, shape.1.max(1) as u32);
    let (picture, room, clear) = picture;
    let room = fitted(shape, &picture_area(&room, now.small, dpi));
    let shows = (room, ((255.0 - DIMMED * out) * clear) as u8);
    let changes = with(hwnd, |w| w.shows.replace(shows) != Some(shows)) == Some(true);
    // SAFETY: windows and a picture of this thread, and live values.
    unsafe {
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOZORDER;
        let (wide, high) = (width(&at), height(&at));
        let _ = SetWindowPos(hwnd, None, at.left, at.top, wide, high, flags);
        if changes {
            let about = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
                rcDestination: shows.0,
                opacity: shows.1,
                // Behind an icon, or below another one, Windows has nothing to draw.
                fVisible: BOOL::from(shows.1 > 0),
                ..Default::default()
            };
            let _ = DwmUpdateThumbnailProperties(picture, &about);
        }
        repaint(hwnd);
        let _ = UpdateWindow(hwnd);
        for (window, button) in buttons.into_iter().zip(BUTTONS) {
            if out <= 0.0 {
                hide(window);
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
    let top = row(small, dpi);
    RECT {
        left: 0,
        top,
        right: width(at),
        bottom: height(at).max(top + 1),
    }
}

/// Where they are, in words: on that PC, or on so many.
fn whereabouts() -> String {
    ALL.with_borrow(|all| {
        let mut names: Vec<&str> = all.iter().map(|w| w.to.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        match names[..] {
            [name] => format!("On {name}"),
            _ => format!("On {} PCs", names.len()),
        }
    })
}

fn paint(hwnd: HWND) {
    // Painting asks the window for this and that, so nothing stays borrowed.
    let here = on_pile();
    let below = here.iter().position(|(here, _)| *here == hwnd);
    let (tab, open) = PILE.with_borrow(|pile| {
        let tab = pile.tab.map(|tab| {
            let place = tab.to;
            (tab.way.at(place).0, tab.way.grows_right(place), tab.beyond)
        });
        (tab, pile.open)
    });
    // How many of them are not to be seen at all: the icon stands for them, or the last
    // one that looks out.
    let more = match below {
        Some(0) if tab.is_some() => here.len() - 1,
        Some(pile::STRIPS) if tab.is_none() && !open => here.len() - 1 - pile::STRIPS,
        _ => 0,
    };
    let known = with(hwnd, |w| {
        let (text, tone) = match w.on {
            _ if tab.is_some() && more > 0 => (format!("{} windows", more + 1), Tone::Plain),
            _ if tab.is_some() => (w.title.clone(), Tone::Plain),
            Some(Button::Back) => ("Bring it back".to_owned(), Tone::Inviting),
            Some(Button::Fold) => ("Make it an icon".to_owned(), Tone::Inviting),
            None if !w.reachable => ("No connection".to_owned(), Tone::Quiet),
            None if w.warm > 0.0 => (format!("On {}", w.to), Tone::Quiet),
            None => (w.title.clone(), Tone::Plain),
        };
        (w.now, w.warm, (w.icon, w.tint), text, tone, w.reachable)
    });
    let Some((now, warm, (icon, tint), text, tone, reachable)) = known else {
        return;
    };
    let line = if reachable {
        whereabouts()
    } else {
        "No connection".to_owned()
    };
    let dpi = dpi(hwnd);
    let inside = RECT {
        left: 0,
        top: 0,
        right: width(&now.at),
        bottom: height(&now.at),
    };
    let (side, grows_right, beyond) = tab.unwrap_or((Side::Bottom, true, 0));
    let about = Row {
        icon,
        tint,
        text: &text,
        tone,
        line: &line,
        more,
        folded: now.folded,
        icon_right: !grows_right,
        // What lies outside the screen has nothing in it.
        margins: match side {
            Side::Left => (beyond, 0),
            Side::Right => (0, beyond),
            Side::Top | Side::Bottom => (0, 0),
        },
    };
    // The icon is all there is of it in the end.
    let row = row(now.small, dpi);
    let row = row + ((scaled(edge::TAB, dpi) - row) as f32 * now.folded).round() as i32;
    look::paint(hwnd, &inside, row, (now.small, warm), &about, dpi);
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

/// Looks whether the mouse is on the pile. Once it has been there for a moment, that
/// spreads out, and once it has been away for a moment, it lies together again.
pub fn look_at_mouse() {
    let is_hot = |hwnd: &HWND| with(*hwnd, |w| w.hot) == Some(true);
    // It may leave one of them without a word: when it was at work somewhere else.
    everyone().into_iter().filter(is_hot).for_each(left);
    let goals = ALL.with_borrow(|all| {
        let here = all.iter().filter(|w| w.life == Life::Here);
        here.filter_map(|w| w.goal).collect::<Vec<_>>()
    });
    let at = own_cursor();
    let turns = PILE.with_borrow_mut(|pile| {
        if pile.press.is_some() || pile.tab.is_some() {
            return false;
        }
        let all = goals.iter().map(|goal| goal.at);
        let whole = pile::whole(all, scaled(AROUND, pile.screen.dpi));
        let hot = at.is_some_and(|at| look::is_on(&whole, at));
        if hot != pile.hot {
            (pile.hot, pile.since) = (hot, Instant::now());
        }
        pile.rests &= hot;
        let long = pile.since.elapsed();
        let open = goals.len() > 1
            && if hot {
                pile.open || !pile.rests && long >= OPENS_AFTER
            } else {
                pile.open && long < CLOSES_AFTER
            };
        let turns = open != pile.open;
        if turns {
            pile.close();
            pile.open = open;
        }
        turns
    });
    if turns {
        arrange(SPREAD);
    }
}

/// The wheel goes through the pile if there is no room for all of it.
fn turned(by: i32) {
    let here = on_pile();
    let turns = PILE.with_borrow_mut(|pile| {
        if !pile.open {
            return false;
        }
        pile.turned += by;
        let notches = pile.turned / NOTCH;
        pile.turned -= notches * NOTCH;
        // Up is to what lies further up.
        let last = pile::last_begin(&pile.sizes(&here), &pile.screen.area, pile.steps());
        let from = pile.from.saturating_add_signed(notches as isize);
        let from = from.min(last);
        std::mem::replace(&mut pile.from, from) != from
    });
    if turns {
        arrange(SPREAD);
    }
}

/// The mouse has moved over a widget, or anywhere while it is held.
fn moved(hwnd: HWND, on: Option<Button>, at: POINT) {
    let far = scaled(DRAG, dpi(hwnd));
    let held = PILE.with_borrow_mut(|pile| {
        let is_tab = pile.tab.is_some();
        let press = pile.press.as_mut()?;
        let way = (at.x - press.from.x).abs().max((at.y - press.from.y).abs());
        let begins = way > far && !press.drags;
        press.drags |= begins;
        let press = *press;
        if begins && !is_tab {
            pile.close();
            pile.rests = true;
        }
        Some((press, begins, is_tab))
    });
    let Some((press, begins, is_tab)) = held else {
        let changed = with(hwnd, |w| {
            let before = std::mem::replace(&mut w.on, on);
            !std::mem::replace(&mut w.hot, true) || before != on
        });
        if changed == Some(true) {
            render(hwnd);
        }
        return look_at_mouse();
    };
    if !press.drags {
        return;
    }
    if is_tab {
        return drag_tab(press.card, at, press.grab);
    }
    if begins {
        // The one in the hand is the first one from now on.
        ALL.with_borrow_mut(|all| {
            if let Some(n) = all.iter().position(|w| w.hwnd == press.card) {
                let mut card = all.remove(n);
                card.on = None;
                all.push(card);
            }
        });
    }
    drag(press.card, at, press.grab);
}

/// The pile follows the mouse, stays on its screen, and sticks to an edge of it when it is
/// near one.
fn drag(card: HWND, at: POINT, grab: (i32, i32)) {
    let Some(shape) = with(card, |w| w.shape) else {
        return;
    };
    let screen = screen_under(at);
    let size = size(shape, screen.dpi);
    // The others look out above the one in the hand, and stay on the screen too.
    let above = pile::strips(on_pile().len(), Steps::at(screen.dpi));
    let whole = (size.0, size.1 + above);
    // On another screen it may be smaller than where it was taken.
    let wanted = POINT {
        x: at.x - grab.0.min(size.0),
        y: at.y - grab.1.min(size.1) - above,
    };
    let kept = places::keep_in(wanted, whole, &screen.area);
    let near = scaled(places::NEAR, screen.dpi);
    let now = area(places::stick(kept, whole, &screen.area, near), whole);
    PILE.with_borrow_mut(|pile| {
        pile.screen = screen;
        pile.place = Place::of(&now, &screen.area);
    });
    arrange(TRAIL);
}

/// The icon goes along the edges, as near to the mouse as they are.
fn drag_tab(card: HWND, at: POINT, grab: (i32, i32)) {
    let screen = screen_under(at);
    let way = way_around(&screen);
    let middle = POINT {
        x: at.x - grab.0 + way.size / 2,
        y: at.y - grab.1 + way.size / 2,
    };
    PILE.with_borrow_mut(|pile| {
        pile.screen = screen;
        if let Some(tab) = &mut pile.tab {
            if way != tab.way {
                // On another screen.
                let to = way.nearest(middle, 0);
                (tab.way, tab.to, tab.place) = (way, to, to as f32);
            }
            tab.to = way.nearest(middle, tab.to);
            tab.beyond = beyond(&way, tab.to, screen.dpi);
        }
        pile.glide();
    });
    let tab = PILE.with_borrow(|pile| pile.tab);
    with(card, |w| {
        if let Some(tab) = tab.filter(|_| w.rests()) {
            w.now.at = tab.area(places::softly(w.warm), screen.dpi);
        }
    });
    render(card);
}

fn pressed(hwnd: HWND, on: Option<Button>, at: POINT) {
    let tab = PILE.with_borrow(|pile| pile.tab);
    let taken = with(hwnd, |w| {
        let ready = w.life == Life::Here && (tab.is_none() || w.motion.is_none());
        let corner = tab.map(|tab| tab.way.at(tab.place as i32).1);
        let corner = corner.unwrap_or(POINT {
            x: w.now.at.left,
            y: w.now.at.top,
        });
        ready.then_some((w.hwnd, corner))
    });
    let Some((card, corner)) = taken.flatten() else {
        return;
    };
    PILE.with_borrow_mut(|pile| {
        pile.press = Some(Press {
            card,
            from: at,
            grab: (at.x - corner.x, at.y - corner.y),
            on,
            drags: false,
        });
    });
    // SAFETY: a window of this thread.
    unsafe { SetCapture(card) };
    render(card);
}

fn released(hwnd: HWND, at: POINT) {
    let (press, is_tab) = PILE.with_borrow_mut(|pile| (pile.press.take(), pile.tab.is_some()));
    // SAFETY: a plain window call.
    let _ = unsafe { ReleaseCapture() };
    // Only what was pressed and is still under the mouse.
    let Some(press) = press.filter(|press| !press.drags) else {
        if press.is_some() {
            let place = PILE.with_borrow_mut(Pile::placed);
            with(hwnd, |w| w.events.try_send(AwayEvent::Placed(place.into())));
            arrange(SPREAD);
        }
        render(hwnd);
        // The mouse may be somewhere else by now.
        return left(hwnd);
    };
    let dpi = dpi(hwnd);
    let button = with(hwnd, |w| {
        let picture = picture_area(&w.now.at, w.now.small, dpi);
        let inside = POINT {
            x: at.x - w.now.at.left,
            y: at.y - w.now.at.top,
        };
        let on = press.on.filter(|button| {
            let area = look::button_area(&picture, *button, dpi);
            w.rests() && look::is_on(&area, inside)
        });
        if on == Some(Button::Back) {
            let id = WindowId(w.source.0 as u64);
            let _ = w.events.try_send(AwayEvent::Wanted(id));
        }
        (on, look::is_on(&w.now.at, at))
    });
    match button {
        Some((_, true)) if is_tab => return unfold(),
        Some((Some(Button::Fold), _)) => return fold(),
        // Whoever clicks on the pile does not have to wait until it spreads out.
        Some((None, true)) if press.on.is_none() && on_pile().len() > 1 => {
            let turns = PILE.with_borrow_mut(|pile| {
                (pile.hot, pile.rests, pile.since) = (true, false, Instant::now());
                !std::mem::replace(&mut pile.open, true)
            });
            if turns {
                return arrange(SPREAD);
            }
        }
        _ => {}
    }
    render(hwnd);
    left(hwnd);
}

/// The mouse may have left the widget, or only gone from the picture to a button.
fn left(hwnd: HWND) {
    let at = own_cursor();
    let held = PILE.with_borrow(|pile| pile.press.is_some());
    let gone = with(hwnd, |w| {
        let gone = !held && !at.is_some_and(|at| look::is_on(&w.now.at, at));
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
    let (widget, on) = with(hwnd, |w| {
        let on = w.buttons.iter().position(|button| *button == hwnd);
        (w.hwnd, on.map(|n| BUTTONS[n]))
    })?;
    match msg {
        WM_PAINT if on.is_none() => paint(widget),
        WM_SETCURSOR => {
            let is_tab = PILE.with_borrow(|pile| pile.tab.is_some());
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
        WM_MOUSEWHEEL => turned(i32::from((w.0 >> 16) as i16)),
        WM_LBUTTONDOWN => pressed(widget, on, place_of(hwnd, l)),
        WM_LBUTTONUP => released(widget, place_of(hwnd, l)),
        WM_CAPTURECHANGED => PILE.with_borrow_mut(|pile| pile.press = None),
        _ => return None,
    }
    done
}
