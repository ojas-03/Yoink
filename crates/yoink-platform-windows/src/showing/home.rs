//! Where a window that is on another PC belongs on its own screen, and its way back
//! there: clean, with all of it on the screen.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowPlacement, GetWindowRect, IsZoomed, SW_SHOWMAXIMIZED,
    SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SetWindowPlacement, SetWindowPos, ShowWindow, WINDOWPLACEMENT,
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
    /// What it was given last by [`Self::give`], with its edges.
    given: Option<(i32, i32)>,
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

/// Lets a window fill the screen, and come back from that to its place in `about`. The
/// keyboard stays where it is.
fn zoom(hwnd: HWND, about: &WINDOWPLACEMENT) {
    // SAFETY: a plain query.
    let front = unsafe { GetForegroundWindow() };
    let about = WINDOWPLACEMENT {
        showCmd: SW_SHOWMAXIMIZED.0 as u32,
        ..*about
    };
    // SAFETY: a complete description that says its size. It waits for the program.
    let _ = unsafe { SetWindowPlacement(hwnd, &about) };
    // Whatever fills the screen like this also takes the keyboard.
    if front != hwnd {
        reach::focus(front);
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
            given: None,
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
            // Without that it would keep another size.
            unzoom(hwnd);
            return zoom(hwnd, &self.about);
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

    /// While it is away, a window is to be this large, without the edges that nobody sees,
    /// but never larger than its screen: the mouse has to get everywhere. If it is to be
    /// `zoomed`, it counts as maximised with that size. Does not wait until all that is so.
    pub fn give(&mut self, hwnd: HWND, (w, h): (i32, i32), zoomed: bool) {
        if !zoomed {
            unzoom(hwnd);
        } else if !is_zoomed(hwnd) {
            zoom(hwnd, &self.about);
        }
        let (Some(whole), Some(seen)) = (whole(hwnd), frame(hwnd)) else {
            return;
        };
        let area = hold::work_area(hwnd);
        let mut to = RECT {
            right: seen.left + w.min(width(&area)),
            bottom: seen.top + h.min(height(&area)),
            ..seen
        };
        super::places::within(&mut to, &area);
        let to = RECT {
            left: to.left - (seen.left - whole.left),
            top: to.top - (seen.top - whole.top),
            right: to.right + (whole.right - seen.right),
            bottom: to.bottom + (whole.bottom - seen.bottom),
        };
        self.given = Some((width(&to), height(&to)));
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        let (w, h) = (width(&to), height(&to));
        // SAFETY: a plain window call.
        let _ = unsafe { SetWindowPos(hwnd, None, to.left, to.top, w, h, flags) };
    }

    /// Whether it is as large as it was told to be last.
    pub fn has_taken(&self, hwnd: HWND) -> bool {
        let now = whole(hwnd).map(|now| (width(&now), height(&now)));
        self.given.is_none() || now == self.given
    }

    /// Gives it the size that it had before, wherever it is now.
    pub fn restore_size(&self, hwnd: HWND) {
        let before = if self.zoomed {
            &self.about.rcNormalPosition
        } else {
            &self.whole
        };
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE;
        let (w, h) = (width(before), height(before));
        // SAFETY: a plain window call. It waits for the program.
        let _ = unsafe { SetWindowPos(hwnd, None, 0, 0, w, h, flags) };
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
