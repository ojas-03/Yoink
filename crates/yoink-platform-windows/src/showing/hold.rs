//! Windows that are moved with the mouse: which one is, how that ends without a
//! trace, and how a window gets into a hand that holds the button already.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GUI_INMOVESIZE, GUITHREADINFO, GetAncestor, GetCursorPos, GetGUIThreadInfo,
    GetWindowRect, GetWindowThreadProcessId, HTCAPTION, IsIconic, IsWindowArranged, IsZoomed,
    PostMessageW, SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW,
    SetWindowPos, WM_KEYDOWN, WM_NCHITTEST, WindowFromPoint,
};
use yoink_platform::CursorShape;

use super::places::{scaled, width, within};
use super::{frame, reach};

/// How many pictures of the screen a window takes to come in from beyond it.
const STEPS: i32 = 8;
/// How long a program may take to say what lies at a place of its window.
const ASK_MS: u32 = 50;

/// What a thread does with its windows; 0 means the thread in front.
fn about(thread: u32) -> Option<GUITHREADINFO> {
    let mut about = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size.
    unsafe { GetGUIThreadInfo(thread, &mut about) }.ok()?;
    Some(about)
}

/// The window that the thread moves or sizes with the mouse right now.
fn in_loop(thread: u32) -> Option<HWND> {
    let about = about(thread)?;
    let moves = about.flags.contains(GUI_INMOVESIZE) && !about.hwndMoveSize.is_invalid();
    moves.then_some(about.hwndMoveSize)
}

/// Whether this very window is moved or sized with the mouse right now.
pub fn is_in_loop(hwnd: HWND) -> bool {
    // SAFETY: a plain query, also about a window that is gone.
    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    thread != 0 && in_loop(thread) == Some(hwnd)
}

/// Whether a press of the button has reached this window: it is moved, or will be as
/// soon as the mouse moves.
pub fn has_press(hwnd: HWND) -> bool {
    // SAFETY: a plain query, also about a window that is gone.
    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    let captures = |about: GUITHREADINFO| about.hwndCapture == hwnd;
    thread != 0 && (in_loop(thread) == Some(hwnd) || about(thread).is_some_and(captures))
}

/// Whether the mouse has hold of an edge, so that what it does is to size.
pub fn sizes() -> bool {
    use CursorShape::{SizeNesw, SizeNs, SizeNwse, SizeWe};
    let shape = reach::cursor();
    shape.is_some_and(|shape| [SizeWe, SizeNs, SizeNwse, SizeNesw].contains(&shape))
}

/// The window that is being moved by this thread (0: the one in front), and where
/// along its upper edge it is held.
pub fn moved(thread: u32) -> Option<(HWND, u16)> {
    let hwnd = in_loop(thread).filter(|_| !sizes())?;
    let (at, seen) = (cursor()?, frame(hwnd)?);
    let along = i64::from(at.x - seen.left) * 1_000 / i64::from(width(&seen).max(1));
    Some((hwnd, along.clamp(0, 1_000) as u16))
}

/// Ends the moving of the window in front: it goes back to where it was. Windows
/// takes Escape for that, and the program never hears of it.
pub fn stop_moving(thread: u32) {
    if let Some(hwnd) = in_loop(thread) {
        let key = WPARAM(VK_ESCAPE.0.into());
        // SAFETY: a message without pointers.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_KEYDOWN, key, LPARAM(0x0001_0001)) };
    }
}

pub fn cursor() -> Option<POINT> {
    let mut at = POINT::default();
    // SAFETY: a live variable.
    unsafe { GetCursorPos(&mut at) }.ok()?;
    Some(at)
}

/// Whether a window is moved by whoever presses it at this place of the screen.
pub fn moves(hwnd: HWND, x: i32, y: i32) -> bool {
    let at = LPARAM((y as isize) << 16 | (x as isize & 0xFFFF));
    let mut part = 0usize;
    let to = Some(&raw mut part);
    // SAFETY: a live variable. A program that hangs is not waited for.
    unsafe {
        let how = SMTO_ABORTIFHUNG;
        SendMessageTimeoutW(hwnd, WM_NCHITTEST, WPARAM(0), at, how, ASK_MS, to)
    };
    part == HTCAPTION as usize
}

/// Whether a press of the button would move this window right now, and reach nothing
/// else.
pub fn is_under_cursor(hwnd: HWND) -> bool {
    cursor().is_some_and(|at| {
        // SAFETY: plain queries.
        let under = unsafe { GetAncestor(WindowFromPoint(at), GA_ROOT) };
        under == hwnd && moves(hwnd, at.x, at.y)
    })
}

/// A place of a window that moves it when it is pressed there, as near to `grip`
/// along its upper edge as there is one: from its upper left corner.
pub fn title_bar(hwnd: HWND, grip: u16) -> Option<(i32, i32)> {
    let mut whole = RECT::default();
    // SAFETY: a live variable, and a plain query.
    let dpi = unsafe {
        GetWindowRect(hwnd, &mut whole).ok()?;
        GetDpiForWindow(hwnd).max(96)
    };
    let seen = frame(hwnd)?;
    let wide = i64::from(width(&seen));
    let along = |part: i32| seen.left + (wide * i64::from(part) / 1_000) as i32;
    let near = [0, 40, -40, 100, -100, 200, -200, 300, -300, 450, -450];
    let rows = [14, 8, 22].map(|row| seen.top + scaled(row, dpi));
    let mut places = near
        .iter()
        .map(|beside| i32::from(grip) + beside)
        .filter(|part| (10..=990).contains(part))
        .flat_map(|part| rows.map(|y| (along(part), y)));
    let (x, y) = places.find(|(x, y)| moves(hwnd, *x, *y))?;
    Some((x - whole.left, y - whole.top))
}

/// The part of the screen of a window that windows may fill.
pub fn work_area(hwnd: HWND) -> RECT {
    let mut about = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size.
    unsafe {
        let screen = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(screen, &mut about);
    }
    about.rcWork
}

/// How large things are on the screen of a window, whatever its program knows of that.
pub fn dpi_of_screen(hwnd: HWND) -> u32 {
    let (mut x, mut y) = (0, 0);
    // SAFETY: live variables; without an answer they stay.
    let _ = unsafe {
        let screen = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetDpiForMonitor(screen, MDT_EFFECTIVE_DPI, &mut x, &mut y)
    };
    if x == 0 { 96 } else { x }
}

/// Whether a window has a place of its own: it neither fills the screen nor was put
/// to one of its sides.
pub fn is_free(hwnd: HWND) -> bool {
    // SAFETY: plain queries.
    unsafe {
        !IsZoomed(hwnd).as_bool() && !IsIconic(hwnd).as_bool() && !IsWindowArranged(hwnd).as_bool()
    }
}

/// How far a window with this frame has to move until all of it is in `area`, or at
/// least its upper left corner.
pub fn way_in(seen: &RECT, area: &RECT) -> (i32, i32) {
    let mut inside = *seen;
    within(&mut inside, area);
    (inside.left - seen.left, inside.top - seen.top)
}

/// Brings a window to the cursor, which has hold of it there, from its upper left
/// corner.
pub fn follow(hwnd: HWND, held: (i32, i32)) {
    if let Some(at) = cursor() {
        let (x, y) = (at.x - held.0, at.y - held.1);
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        // SAFETY: a plain window call. It waits until the window is there.
        let _ = unsafe { SetWindowPos(hwnd, None, x, y, 0, 0, flags) };
    }
}

/// Lets a window that lies half beyond the screen come in, softly.
pub fn bring_in(hwnd: HWND) {
    let mut whole = RECT::default();
    // SAFETY: a live variable.
    let known = unsafe { GetWindowRect(hwnd, &mut whole) }.is_ok();
    let Some(seen) = frame(hwnd).filter(|_| known && is_free(hwnd)) else {
        return;
    };
    let (dx, dy) = way_in(&seen, &work_area(hwnd));
    if (dx, dy) == (0, 0) {
        return;
    }
    for step in 1..=STEPS {
        // Fast at first, and soft at the end.
        let left = STEPS - step;
        let part = |way: i32| way - way * left * left / (STEPS * STEPS);
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        // SAFETY: a plain window call, and a wait for the screen.
        unsafe {
            let (x, y) = (whole.left + part(dx), whole.top + part(dy));
            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, flags);
            let _ = DwmFlush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn all_of_it_comes_onto_the_screen() {
        let screen = area(0, 0, 1_920, 1_040);
        let way = |left, top| way_in(&area(left, top, left + 800, top + 600), &screen);
        assert_eq!(way(100, 100), (0, 0));
        assert_eq!(way(-500, 100), (500, 0));
        assert_eq!(way(1_500, 900), (-380, -460));
        assert_eq!(way(-1, -200), (1, 200));
        // Larger than the screen: its title bar is there.
        let large = area(-300, 500, 2_000, 1_700);
        assert_eq!(way_in(&large, &screen), (300, -500));
    }
}
