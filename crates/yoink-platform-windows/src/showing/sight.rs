//! What whoever only sees the picture of a window misses: a dialog beside it, or
//! that nothing is drawn any more.

use std::sync::OnceLock;

use windows::Foundation::Metadata::ApiInformation;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetLastActivePopup, GetLayeredWindowAttributes,
    GetWindowLongPtrW, IsWindowVisible, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, LWA_COLORKEY,
    WINDOW_EX_STYLE, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, h};
use yoink_platform::Hitch;

use super::asked::is_asked;
use super::{frame, is_minimized};

/// Browsers, and the many programs that are one inside: they stop drawing when
/// nothing of them is in sight.
const BROWSERS: [&str; 2] = ["Chrome_WidgetWin_", "MozillaWindowClass"];

pub fn hitch(hwnd: HWND) -> Option<Hitch> {
    let seen = frame(hwnd).filter(|_| !is_minimized(hwnd))?;
    // SAFETY: plain queries. A window is disabled while a dialog of it waits.
    let dialog = unsafe {
        let waits = !IsWindowEnabled(hwnd).as_bool();
        Some(GetLastActivePopup(hwnd)).filter(|dialog| waits && *dialog != hwnd)
    };
    if let Some(dialog) = dialog.and_then(frame) {
        let whole = holds_dialogs() && !is_asked(hwnd) && lies_in(&dialog, &seen);
        return (!whole).then_some(Hitch::Dialog);
    }
    (is_browser(&class(hwnd)) && is_covered(hwnd, seen)).then_some(Hitch::Covered)
}

/// Whether Windows takes the dialogs of a window into its picture. Older versions
/// do not.
fn holds_dialogs() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        let session = h!("Windows.Graphics.Capture.GraphicsCaptureSession");
        let property = h!("IncludeSecondaryWindows");
        ApiInformation::IsPropertyPresent(session, property).unwrap_or(false)
    })
}

fn lies_in(inner: &RECT, outer: &RECT) -> bool {
    inner.left >= outer.left
        && inner.top >= outer.top
        && inner.right <= outer.right
        && inner.bottom <= outer.bottom
}

fn class(hwnd: HWND) -> String {
    let mut name = [0u16; 64];
    // SAFETY: a live buffer that knows its length.
    let len = unsafe { GetClassNameW(hwnd, &mut name) };
    String::from_utf16_lossy(&name[..len.max(0) as usize])
}

fn is_browser(class: &str) -> bool {
    BROWSERS.iter().any(|name| class.starts_with(name))
}

/// Whether other windows lie on all of it.
pub fn is_covered(hwnd: HWND, seen: RECT) -> bool {
    let mut look = Look {
        hwnd,
        rest: vec![seen],
    };
    // SAFETY: `lay` only uses the pointer as the look it is, and only until this
    // returns. It ends early with an error, which says nothing new.
    let _ = unsafe { EnumWindows(Some(lay), LPARAM(&raw mut look as isize)) };
    look.rest.is_empty()
}

struct Look {
    hwnd: HWND,
    /// What of it no window above lies on.
    rest: Vec<RECT>,
}

/// Lays a window on the one that is looked at. They come from the front to the
/// back.
unsafe extern "system" fn lay(above: HWND, look: LPARAM) -> BOOL {
    // SAFETY: the look that `is_covered` passes along, which waits for us.
    let look = unsafe { &mut *(look.0 as *mut Look) };
    if above == look.hwnd || look.rest.is_empty() {
        return BOOL(0);
    }
    if let Some(cover) = frame(above).filter(|_| hides(above)) {
        let rest = std::mem::take(&mut look.rest);
        look.rest = rest.iter().flat_map(|part| without(part, &cover)).collect();
    }
    TRUE
}

/// Whether nothing is to be seen through a window. Goes by what browsers go by.
fn hides(hwnd: HWND) -> bool {
    let (mut cloaked, mut alpha) = (0u32, 255u8);
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    // SAFETY: plain queries into live variables; without an answer they stay.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || is_minimized(hwnd) {
            return false;
        }
        let style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        if style.contains(WS_EX_TRANSPARENT) || style.contains(WS_EX_TOOLWINDOW) {
            return false;
        }
        let size = size_of_val(&cloaked) as u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size);
        if style.contains(WS_EX_LAYERED) {
            let mut key = COLORREF(0);
            let (key, alpha, flags) = (&raw mut key, &raw mut alpha, &raw mut flags);
            if GetLayeredWindowAttributes(hwnd, Some(key), Some(alpha), Some(flags)).is_err() {
                return false;
            }
        }
    }
    let see_through = flags.contains(LWA_ALPHA) && alpha < 255 || flags.contains(LWA_COLORKEY);
    cloaked == 0 && !see_through
}

/// The parts of a rectangle that another one does not cover.
fn without(part: &RECT, cover: &RECT) -> Vec<RECT> {
    let (top, bottom) = (cover.top.max(part.top), cover.bottom.min(part.bottom));
    let (left, right) = (cover.left.max(part.left), cover.right.min(part.right));
    if left >= right || top >= bottom {
        return vec![*part];
    }
    let beside = |left, right| RECT {
        left,
        top,
        right,
        bottom,
    };
    let rest = [
        RECT {
            bottom: top,
            ..*part
        },
        RECT {
            top: bottom,
            ..*part
        },
        beside(part.left, left),
        beside(right, part.right),
    ];
    let some = |r: &RECT| r.left < r.right && r.top < r.bottom;
    rest.into_iter().filter(some).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn what_is_left_of_a_window() {
        let window = rect(0, 0, 100, 100);
        let left = |covers: &[RECT]| {
            let lay = |rest: Vec<RECT>, cover: &RECT| {
                rest.iter().flat_map(|part| without(part, cover)).collect()
            };
            let rest = covers.iter().fold(vec![window], lay);
            let area = |r: &RECT| (r.right - r.left) * (r.bottom - r.top);
            rest.iter().map(area).sum::<i32>()
        };
        assert_eq!(left(&[]), 10_000);
        assert_eq!(left(&[rect(100, 0, 200, 100)]), 10_000, "beside it");
        assert_eq!(left(&[rect(25, 25, 75, 75)]), 7_500, "a hole");
        assert_eq!(left(&[rect(-10, -10, 50, 500)]), 5_000);
        let halves = [rect(-10, -10, 50, 500), rect(50, 0, 100, 99)];
        assert_eq!(left(&halves), 50, "one row");
        assert_eq!(left(&[halves[0], halves[1], rect(0, 90, 300, 300)]), 0);
        assert_eq!(left(&[rect(0, 0, 100, 100)]), 0);
    }

    #[test]
    fn browsers_are_known() {
        for class in [
            "Chrome_WidgetWin_1",
            "Chrome_WidgetWin_0",
            "MozillaWindowClass",
        ] {
            assert!(is_browser(class));
        }
        for class in ["Notepad", "", "CabinetWClass"] {
            assert!(!is_browser(class));
        }
    }

    #[test]
    fn a_dialog_inside_is_seen() {
        let window = rect(0, 0, 100, 100);
        assert!(lies_in(&rect(10, 10, 100, 90), &window));
        assert!(!lies_in(&rect(10, 10, 101, 90), &window));
        assert!(!lies_in(&rect(10, -1, 90, 90), &window));
    }
}
