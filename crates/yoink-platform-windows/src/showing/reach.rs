//! Input for a window of this PC that is used from another one: whether it
//! would get there, and how the window comes to the front.
//!
//! A program's menus, lists and dialogs are windows of their own. They belong
//! to the window when the same thread of the program made them.

use std::sync::{OnceLock, mpsc};

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CURSOR_SHOWING, CURSORINFO, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetCursorInfo,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId, HCURSOR, HWND_NOTOPMOST,
    HWND_TOPMOST, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
    IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, IsIconic,
    LoadCursorW, SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetForegroundWindow, SetWindowPos, ShowWindowAsync, WINDOW_EX_STYLE, WS_EX_TOPMOST,
    WindowFromPoint,
};
use windows::core::PCWSTR;
use yoink_layout::PxPoint;
use yoink_platform::{CursorShape, WindowFrame};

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

/// The thread that made a window.
fn maker(hwnd: HWND) -> u32 {
    // SAFETY: a plain query; 0 for a window that is gone.
    unsafe { GetWindowThreadProcessId(hwnd, None) }
}

/// Whether `other` is `hwnd` or a menu, a list or a dialog of it.
fn belongs(other: HWND, hwnd: HWND) -> bool {
    // SAFETY: a plain query.
    let root = unsafe { GetAncestor(other, GA_ROOT) };
    !root.is_invalid() && (root == hwnd || maker(root) == maker(hwnd) && maker(hwnd) != 0)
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
    // SAFETY: a plain query.
    belongs(unsafe { WindowFromPoint(point) }, hwnd)
}

pub fn keys_reach(hwnd: HWND) -> bool {
    // SAFETY: a plain query.
    belongs(unsafe { GetForegroundWindow() }, hwnd)
}

/// On a thread of its own: some of it waits for the program, and that may hang.
pub fn bring_to_front(hwnd: HWND) {
    static RAISER: OnceLock<Option<mpsc::Sender<isize>>> = OnceLock::new();
    let raiser = RAISER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("yoink-raiser".into());
        let work = move || {
            for hwnd in rx {
                raise(HWND(hwnd as _));
            }
        };
        thread.spawn(work).ok().map(|_| tx)
    });
    if let Some(raiser) = raiser {
        let _ = raiser.send(hwnd.0 as isize);
    }
}

fn raise(hwnd: HWND) {
    // SAFETY: plain window calls; for a window that is gone they do nothing.
    // The two threads share their input only until the end of this.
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
