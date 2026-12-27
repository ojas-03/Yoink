//! Where a window that is on another PC belongs on its own screen, and its way back
//! there: clean, with all of it on the screen.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowPlacement, GetWindowRect, IsZoomed, SW_SHOWMAXIMIZED,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos, ShowWindow,
    WINDOWPLACEMENT,
};

use super::places::{height, width};
use super::{frame, hold, reach};

/// A place on the screen, and how a window lies there.
#[derive(Debug, Clone, Copy)]
pub struct Place {
    about: WINDOWPLACEMENT,
    /// With the edges that nobody sees, and without them.
    whole: RECT,
    seen: RECT,
    /// It fills the screen.
    zoomed: bool,
    /// It neither does that nor was put to one of its sides.
    free: bool,
}

fn whole(hwnd: HWND) -> Option<RECT> {
    let mut whole = RECT::default();
    // SAFETY: a live variable.
    unsafe { GetWindowRect(hwnd, &mut whole) }.ok()?;
    Some(whole)
}

fn is_zoomed(hwnd: HWND) -> bool {
    // SAFETY: a plain query.
    unsafe { IsZoomed(hwnd) }.as_bool()
}

/// Lets a window that fills the screen have its usual size, without the keyboard.
pub fn unzoom(hwnd: HWND) {
    if is_zoomed(hwnd) {
        // SAFETY: a plain window call. It waits for the program.
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    }
}

fn put(hwnd: HWND, at: &RECT) {
    let (w, h) = (width(at), height(at));
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: a plain window call.
    let _ = unsafe { SetWindowPos(hwnd, None, at.left, at.top, w, h, flags) };
}

fn moved(area: &RECT, (x, y): (i32, i32)) -> RECT {
    RECT {
        left: area.left + x,
        top: area.top + y,
        right: area.right + x,
        bottom: area.bottom + y,
    }
}

impl Place {
    /// Where a window is now.
    pub fn of(hwnd: HWND) -> Option<Self> {
        let mut about = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: a live variable that says its size.
        unsafe { GetWindowPlacement(hwnd, &mut about) }.ok()?;
        Some(Self {
            about,
            whole: whole(hwnd)?,
            seen: frame(hwnd)?,
            zoomed: is_zoomed(hwnd),
            free: hold::is_free(hwnd),
        })
    }

    /// The same for a window that was pulled away with this size. Off a screen that it
    /// has filled, Windows only brings it back as large, but forgets that it filled it.
    pub fn of_pulled(hwnd: HWND, size: (i32, i32)) -> Option<Self> {
        let mut place = Self::of(hwnd)?;
        let (screen, now) = (hold::work_area(hwnd), &place.whole);
        if width(now) >= width(&screen) && height(now) >= height(&screen) {
            // Whoever makes it smaller again gets it as large as it was in the hand.
            let middle = |from: i32, to: i32, size: i32| from + (to - from - size) / 2;
            let left = middle(screen.left, screen.right, size.0);
            let top = middle(screen.top, screen.bottom, size.1);
            place.zoomed = true;
            place.about.rcNormalPosition = RECT {
                left,
                top,
                right: left + size.0,
                bottom: top + size.1,
            };
        }
        Some(place)
    }

    /// Puts a window back there, wherever it has been moved since. One that lay half
    /// beyond the screen comes in. The keyboard stays where it is.
    pub fn restore(&self, hwnd: HWND) {
        if self.zoomed {
            if is_zoomed(hwnd) && whole(hwnd) == Some(self.whole) {
                return;
            }
            // SAFETY: a plain query.
            let front = unsafe { GetForegroundWindow() };
            let about = WINDOWPLACEMENT {
                showCmd: SW_SHOWMAXIMIZED.0 as u32,
                ..self.about
            };
            // SAFETY: a complete description that says its size. It waits for the
            // program.
            let _ = unsafe { SetWindowPlacement(hwnd, &about) };
            // Whatever fills the screen like this also takes the keyboard.
            if front != hwnd {
                reach::focus(front);
            }
            return;
        }
        let to = if self.free {
            let way = hold::way_in(&self.seen, &hold::work_area(hwnd));
            moved(&self.whole, way)
        } else {
            self.whole
        };
        if is_zoomed(hwnd) || whole(hwnd) != Some(to) {
            unzoom(hwnd);
            put(hwnd, &to);
        }
    }

    /// While it is away, a window that was pulled off the edge of its screen or from
    /// all of it is as large as it was in the hand.
    pub fn resize(&self, hwnd: HWND, (w, h): (i32, i32)) {
        let now = (width(&self.whole), height(&self.whole));
        if !self.zoomed && now == (w, h) {
            return;
        }
        unzoom(hwnd);
        let corner = (self.whole.left, self.whole.top);
        let mut to = RECT {
            left: corner.0,
            top: corner.1,
            right: corner.0 + w,
            bottom: corner.1 + h,
        };
        super::places::within(&mut to, &hold::work_area(hwnd));
        put(hwnd, &to);
    }
}
