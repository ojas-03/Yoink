//! Input for a window of this PC that is used from another one: whether it
//! would get there, and how the window comes to the front.
//!
//! A program's menus, lists and dialogs are windows of their own. What is done
//! in them counts as done in the window they belong to.

use std::sync::{OnceLock, mpsc};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CURSOR_SHOWING, CURSORINFO, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetCursorInfo,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, HCURSOR, HWND_NOTOPMOST, HWND_TOPMOST,
    IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, IsIconic, IsZoomed, LoadCursorW,
    SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SetForegroundWindow, SetWindowPos, ShowWindowAsync, WINDOW_EX_STYLE, WS_EX_TOPMOST,
    WindowFromPoint,
};
use windows::core::PCWSTR;
use yoink_layout::PxPoint;
use yoink_platform::{CursorShape, WindowFrame};

use super::family::{belongs, maker};
use super::{frame, is_minimized};

const SHAPES: [(PCWSTR, CursorShape); 13] = [
    (IDC_ARROW, CursorShape::Arrow),
    (IDC_IBEAM, CursorShape::Text),
    (IDC_HAND, CursorShape::Hand),
    (IDC_WAIT, CursorShape::Wait),
    (IDC_APPSTARTING, CursorShape::ArrowWait),
    (IDC_CROSS, CursorShape::Cross),
    (IDC_SIZEWE, CursorShape::SizeWe),
    (IDC_SIZENS, CursorShape::SizeNs),
    (IDC_SIZENWSE, CursorShape::SizeNwse),
    (IDC_SIZENESW, CursorShape::SizeNesw),
    (IDC_SIZEALL, CursorShape::SizeAll),
    (IDC_NO, CursorShape::No),
    (IDC_HELP, CursorShape::Help),
];

/// One of Windows' own cursors.
pub fn cursor_of(shape: CursorShape) -> HCURSOR {
    let name = SHAPES.iter().find(|(_, s)| *s == shape);
    let name = name.map_or(IDC_ARROW, |(name, _)| *name);
    // SAFETY: a cursor of Windows' own, which is shared and never freed.
    unsafe { LoadCursorW(None, name) }.unwrap_or_default()
}

/// How the cursor looks; `None` while it is hidden. One that a program has drawn
/// itself counts as an arrow.
pub fn cursor() -> Option<CursorShape> {
    let mut about = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size.
    unsafe { GetCursorInfo(&mut about) }.ok()?;
    if about.hCursor.is_invalid() || about.flags != CURSOR_SHOWING {
        return None;
    }
    let mut shapes = SHAPES.iter().map(|(_, shape)| *shape);
    let same = shapes.find(|shape| cursor_of(*shape) == about.hCursor);
    Some(same.unwrap_or_default())
}

/// Whether `other` is `hwnd`, a part of it, or a menu, a list or a dialog of it.
fn is_of(other: HWND, hwnd: HWND) -> bool {
    // SAFETY: a plain query.
    let root = unsafe { GetAncestor(other, GA_ROOT) };
    !root.is_invalid() && (root == hwnd || belongs(root, hwnd))
}

pub fn frame_of(hwnd: HWND) -> Option<WindowFrame> {
    let seen = frame(hwnd).filter(|_| !is_minimized(hwnd))?;
    Some(WindowFrame {
        corner: PxPoint {
            x: seen.left,
            y: seen.top,
        },
        width: seen.right - seen.left,
        height: seen.bottom - seen.top,
    })
}

pub fn mouse_reaches(hwnd: HWND, at: PxPoint) -> bool {
    let point = POINT { x: at.x, y: at.y };
    // SAFETY: a plain query. The mouse does not get to a part of the window that
    // lies beyond the screens.
    is_on_screen(point) && is_of(unsafe { WindowFromPoint(point) }, hwnd)
}

fn is_on_screen(at: POINT) -> bool {
    // SAFETY: a plain query.
    !unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONULL) }.is_invalid()
}

pub fn keys_reach(hwnd: HWND) -> bool {
    // SAFETY: a plain query.
    is_of(unsafe { GetForegroundWindow() }, hwnd)
}

/// Windows as integers, as `HWND` is not `Send`.
enum Job {
    /// To the front, and onto the screen if it is clicked beyond it.
    Raise(isize, Option<PxPoint>),
    /// Only the keyboard goes there.
    Focus(isize),
}

pub fn bring_to_front(hwnd: HWND, click: Option<PxPoint>) {
    later(Job::Raise(hwnd.0 as isize, click));
}

/// The keyboard goes to this window, wherever it lies.
pub fn focus(hwnd: HWND) {
    later(Job::Focus(hwnd.0 as isize));
}

/// On a thread of its own, one after the other: some of it waits for the program,
/// and that may hang.
fn later(job: Job) {
    static RAISER: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();
    let raiser = RAISER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("yoink-raiser".into());
        let work = move || {
            for job in rx {
                match job {
                    Job::Raise(hwnd, click) => {
                        raise(HWND(hwnd as _));
                        if let Some(PxPoint { x, y }) = click {
                            come_in(HWND(hwnd as _), POINT { x, y });
                        }
                    }
                    Job::Focus(hwnd) => activate(HWND(hwnd as _)),
                }
            }
        };
        thread.spawn(work).ok().map(|_| tx)
    });
    if let Some(raiser) = raiser {
        let _ = raiser.send(job);
    }
}

/// Moves a window onto its screen if this place of it lies beyond all of them.
fn come_in(hwnd: HWND, at: POINT) {
    let (mut about, mut whole) = (MONITORINFO::default(), RECT::default());
    about.cbSize = size_of::<MONITORINFO>() as u32;
    let Some(seen) = frame(hwnd).filter(|_| !is_on_screen(at)) else {
        return;
    };
    // SAFETY: plain queries into live variables, and a plain window call. One
    // that fills its screen lies right already.
    unsafe {
        let screen = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let known = GetMonitorInfoW(screen, &mut about).as_bool();
        if IsZoomed(hwnd).as_bool() || !known || GetWindowRect(hwnd, &mut whole).is_err() {
            return;
        }
        let work = about.rcWork;
        let x = whole.left + shift((seen.left, seen.right), (work.left, work.right), at.x);
        let y = whole.top + shift((seen.top, seen.bottom), (work.top, work.bottom), at.y);
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        let _ = SetWindowPos(hwnd, None, x, y, 0, 0, flags);
    }
}

/// How far the stretch `a..b` has to move to lie in `from..to`. One that is too
/// long only moves until `at` does.
fn shift((a, b): (i32, i32), (from, to): (i32, i32), at: i32) -> i32 {
    let (a, b) = if b - a > to - from {
        (at, at + 1)
    } else {
        (a, b)
    };
    (from - a).max(0) + (to - b).min(0)
}

/// To the front, and the keyboard to it. Waits for the program.
pub fn raise(hwnd: HWND) {
    // SAFETY: plain window calls; for a window that is gone they do nothing.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        // One that is always on top stays so.
        let style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let after = (!style.contains(WS_EX_TOPMOST)).then_some(HWND_NOTOPMOST);
        for level in [Some(HWND_TOPMOST), after].into_iter().flatten() {
            let _ = SetWindowPos(hwnd, Some(level), 0, 0, 0, 0, flags);
        }
    }
    activate(hwnd);
}

/// Gives a window the keyboard.
fn activate(hwnd: HWND) {
    // SAFETY: as above. The two threads share their input only until the end of
    // this.
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return;
        }
        // Windows lets a program in the background only do that when it has the
        // input of the one in front.
        let (own, front) = (GetCurrentThreadId(), maker(GetForegroundWindow()));
        let shared = front != 0 && AttachThreadInput(own, front, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if shared {
            let _ = AttachThreadInput(own, front, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shift;

    #[test]
    fn a_window_moves_only_as_far_as_it_has_to() {
        let screen = (0, 1_000);
        assert_eq!(shift((100, 400), screen, 300), 0);
        assert_eq!(shift((900, 1_200), screen, 1_100), -200);
        assert_eq!(shift((-250, 50), screen, -10), 250);
        // It does not fit, so only what is clicked comes in.
        assert_eq!(shift((-100, 1_300), screen, 1_199), -200);
        assert_eq!(shift((-100, 1_300), screen, -40), 40);
        assert_eq!(shift((-100, 1_300), screen, 500), 0);
        // Beside the first screen.
        assert_eq!(shift((-1_100, -900), (-1_000, 0), -1_050), 100);
    }
}
