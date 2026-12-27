//! The mouse and the keyboard over the picture of a window of another PC: what
//! happens there is meant for that PC.
//!
//! It gets what Windows gives to any window. So everything that Windows keeps
//! for itself stays here, such as the Windows key and Alt+Tab.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::Ime::{HIMC, ImmAssociateContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, GetParent, HTCLIENT, KillTimer, PostMessageW, SetCursor, SetTimer,
    WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_CREATE, WM_DEADCHAR, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS,
    WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP,
    WindowFromPoint,
};
use yoink_layout::PxPoint;
use yoink_platform::{InputEvent, MouseButton, ShownInput};

use super::pane::with;
use super::places::scaled;
use super::reach::cursor_of;

const F4: u16 = 0x73;
const PAUSE: u16 = 0x13;
/// Keys that are for this PC, whatever has the focus: both Windows keys, Print,
/// Sleep, and those for browsers, sound and starting programs.
const STAYS: [std::ops::RangeInclusive<u16>; 4] =
    [0x5B..=0x5C, 0x2C..=0x2C, 0x5F..=0x5F, 0xA6..=0xB7];
/// Shift, Ctrl and Alt, left and right: virtual key, scan code, extended.
const MODIFIERS: [(u16, u16, bool); 6] = [
    (0xA0, 0x2A, false),
    (0xA1, 0x36, false),
    (0xA2, 0x1D, false),
    (0xA3, 0x1D, true),
    (0xA4, 0x38, false),
    (0xA5, 0x38, true),
];

/// Looks whether the keys that are down still are. A key can go up without a
/// word to the window, as after Alt+Tab.
const STILL_DOWN: usize = 1;
const STILL_DOWN_MS: u32 = 100;

/// From how far beside the picture on the cursor has left it with what it holds, at 96
/// dpi: a hand that drags something around in there may shoot over the edge a little.
const BESIDE: i32 = 12;

/// What is down over the picture.
#[derive(Debug, Default)]
pub struct Touch {
    /// Virtual key, scan code, extended.
    keys: Vec<(u16, u16, bool)>,
    buttons: Vec<MouseButton>,
}

/// The part with the picture gets a message. `None` leaves it to Windows.
pub fn on_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    let done = Some(LRESULT(0));
    match msg {
        WM_CREATE => {
            // What the keys mean is decided over there, also where several of
            // them make one character.
            // SAFETY: a window of this thread.
            unsafe { ImmAssociateContext(hwnd, HIMC::default()) };
            return None;
        }
        WM_MOUSEMOVE => {
            // Only passing over it is nothing the other PC has to know.
            // SAFETY: a plain query.
            let focused = unsafe { GetFocus() } == hwnd;
            let holds = touch(hwnd, |touch| !touch.buttons.is_empty()) == Some(true);
            if focused || holds {
                let (x, y) = place(hwnd, l)?;
                // SAFETY: a plain query.
                let near = scaled(BESIDE, unsafe { GetDpiForWindow(hwnd) });
                if holds && beside(hwnd, l) > near {
                    tell_all(hwnd, ShownInput::Beside(PxPoint { x, y }));
                } else {
                    tell(hwnd, InputEvent::MouseMove { x, y });
                }
            }
        }
        WM_LBUTTONDOWN => press(hwnd, MouseButton::Left, l),
        WM_RBUTTONDOWN => press(hwnd, MouseButton::Right, l),
        WM_MBUTTONDOWN => press(hwnd, MouseButton::Middle, l),
        WM_LBUTTONUP => release(hwnd, MouseButton::Left, l),
        WM_RBUTTONUP => release(hwnd, MouseButton::Right, l),
        WM_MBUTTONUP => release(hwnd, MouseButton::Middle, l),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let button = if (w.0 >> 16) & 0xFFFF == 1 {
                MouseButton::X1
            } else {
                MouseButton::X2
            };
            if msg == WM_XBUTTONDOWN {
                press(hwnd, button, l);
            } else {
                release(hwnd, button, l);
            }
            // Says that nobody else has to deal with it.
            return Some(LRESULT(1));
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            // Turns what lies under the mouse, with the focus or without.
            let mut at = POINT {
                x: i32::from(l.0 as i16),
                y: i32::from((l.0 >> 16) as i16),
            };
            // SAFETY: a live variable.
            let _ = unsafe { ScreenToClient(hwnd, &mut at) };
            let at = LPARAM((at.y as isize) << 16 | (at.x as isize & 0xFFFF));
            let (x, y) = place(hwnd, at)?;
            tell(hwnd, InputEvent::MouseMove { x, y });
            let turn = i32::from((w.0 >> 16) as i16);
            let (dx, dy) = if msg == WM_MOUSEWHEEL {
                (0, turn)
            } else {
                (turn, 0)
            };
            tell(hwnd, InputEvent::Wheel { dx, dy });
        }
        // Somebody else has the mouse now, and we never hear of the button.
        WM_CAPTURECHANGED => {
            if touch(hwnd, |touch| !touch.buttons.is_empty()) == Some(true) {
                let_go(hwnd);
            }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            return key(hwnd, msg, w.0 as u16, l);
        }
        WM_SETFOCUS => {
            if let Some(owner) = owner(hwnd) {
                with(owner, |pane| pane.tell(ShownInput::Focus));
            }
            hold_modifiers(hwnd);
        }
        WM_TIMER if w.0 == STILL_DOWN => still_down(hwnd),
        WM_KILLFOCUS => let_go(hwnd),
        // What the keys mean is decided over there.
        WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => {}
        WM_SETCURSOR if l.0 as u32 & 0xFFFF == HTCLIENT => {
            set_cursor(hwnd);
            return Some(LRESULT(1));
        }
        _ => return None,
    }
    done
}

fn owner(hwnd: HWND) -> Option<HWND> {
    // SAFETY: a plain query.
    unsafe { GetParent(hwnd) }.ok()
}

fn touch<R>(hwnd: HWND, f: impl FnOnce(&mut Touch) -> R) -> Option<R> {
    with(owner(hwnd)?, |pane| f(&mut pane.touch))
}

fn tell(hwnd: HWND, event: InputEvent) {
    tell_all(hwnd, ShownInput::Event(event));
}

fn tell_all(hwnd: HWND, input: ShownInput) {
    if let Some(owner) = owner(hwnd) {
        with(owner, |pane| pane.tell(input));
    }
}

/// What is held in this one goes on beside it: from now on the mouse is not its own.
pub fn lose_mouse(hwnd: HWND) {
    let held = touch(hwnd, |touch| std::mem::take(&mut touch.buttons));
    if held.is_some_and(|held| !held.is_empty()) {
        // SAFETY: no pointers.
        let _ = unsafe { ReleaseCapture() };
    }
}

/// Nothing is down any more.
fn let_go(hwnd: HWND) {
    if let Some(owner) = owner(hwnd) {
        with(owner, |pane| {
            pane.touch = Touch::default();
            pane.tell(ShownInput::Release);
        });
    }
}

/// A place in the picture, which may be shown larger or smaller than it is.
/// With a button down the mouse can also be beside it.
fn place(hwnd: HWND, l: LPARAM) -> Option<(i32, i32)> {
    let size = with(owner(hwnd)?, |pane| pane.said.size)??;
    place_in(hwnd, size, point(l))
}

fn point(l: LPARAM) -> POINT {
    POINT {
        x: i32::from(l.0 as i16),
        y: i32::from((l.0 >> 16) as i16),
    }
}

/// The same for a picture of this size and a place seen from the corner of its window,
/// from any thread.
pub fn place_in(hwnd: HWND, (w, h): (u32, u32), at: POINT) -> Option<(i32, i32)> {
    let area = inside(hwnd)?;
    let place = |n: i32, shown: i32, size: u32| {
        let (shown, size) = (i64::from(shown.max(1)), i64::from(size));
        let at = (i64::from(n) * 2 + 1) * size / (2 * shown);
        at.clamp(0, size - 1) as i32
    };
    Some((place(at.x, area.right, w), place(at.y, area.bottom, h)))
}

fn inside(hwnd: HWND) -> Option<RECT> {
    let mut area = RECT::default();
    // SAFETY: a live variable.
    unsafe { GetClientRect(hwnd, &mut area) }.ok()?;
    Some(area)
}

/// How far a place is beside the picture.
fn beside(hwnd: HWND, l: LPARAM) -> i32 {
    let (at, area) = (point(l), inside(hwnd).unwrap_or_default());
    let out = |n: i32, shown: i32| (-n).max(n - shown + 1).max(0);
    out(at.x, area.right).max(out(at.y, area.bottom))
}

fn press(hwnd: HWND, button: MouseButton, l: LPARAM) {
    // SAFETY: a window of this thread. Until the button is up again, the mouse
    // is ours wherever it goes.
    unsafe {
        if GetFocus() != hwnd {
            let _ = SetFocus(Some(hwnd));
        }
        SetCapture(hwnd);
    }
    // One that went down elsewhere, as for Ctrl and a click.
    hold_modifiers(hwnd);
    let Some((x, y)) = place(hwnd, l) else {
        return;
    };
    touch(hwnd, |touch| {
        touch.buttons.retain(|held| *held != button);
        touch.buttons.push(button);
    });
    let down = true;
    tell(hwnd, InputEvent::MouseButton { button, down, x, y });
}

fn release(hwnd: HWND, button: MouseButton, l: LPARAM) {
    let about = touch(hwnd, |touch| {
        let known = touch.buttons.contains(&button);
        touch.buttons.retain(|held| *held != button);
        (known, touch.buttons.is_empty())
    });
    let Some((true, last)) = about else {
        // It went down somewhere else.
        return;
    };
    if last {
        // SAFETY: no pointers.
        let _ = unsafe { ReleaseCapture() };
    }
    if let Some((x, y)) = place(hwnd, l) {
        if beside(hwnd, l) > 0 {
            // Not let go of in the window, however near.
            tell_all(hwnd, ShownInput::Beside(PxPoint { x, y }));
        }
        let down = false;
        tell(hwnd, InputEvent::MouseButton { button, down, x, y });
    }
}

fn key(hwnd: HWND, msg: u32, vk: u16, l: LPARAM) -> Option<LRESULT> {
    if STAYS.iter().any(|keys| keys.contains(&vk)) {
        return None;
    }
    let down = [WM_KEYDOWN, WM_SYSKEYDOWN].contains(&msg);
    if vk == F4 && msg == WM_SYSKEYDOWN {
        // Closes this window, as everywhere, and not the program over there.
        if let Some(owner) = owner(hwnd) {
            // SAFETY: a message without pointers to a window of this thread.
            let _ = unsafe { PostMessageW(Some(owner), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        return Some(LRESULT(0));
    }
    let (scan, extended) = ((l.0 >> 16) as u16 & 0xFF, l.0 >> 24 & 1 == 1);
    // The scan code of Pause is also the one of another key.
    let scan = if vk == PAUSE { 0 } else { scan };
    note(hwnd, (vk, scan, extended), down);
    Some(LRESULT(0))
}

/// A key goes down or up.
fn note(hwnd: HWND, key: (u16, u16, bool), down: bool) {
    let (vk, scan_code, extended) = key;
    // Left and right have different scan codes, but not in every message
    // different names.
    let same = |held: &(u16, u16, bool)| (held.1, held.2) == (scan_code, extended);
    let first = touch(hwnd, |touch| {
        let first = touch.keys.is_empty();
        touch.keys.retain(|held| !same(held));
        if down {
            touch.keys.push(key);
        }
        first
    });
    if first == Some(true) && down {
        // SAFETY: a window of this thread.
        unsafe { SetTimer(Some(hwnd), STILL_DOWN, STILL_DOWN_MS, None) };
    }
    let event = InputEvent::Key {
        scan_code,
        vk,
        extended,
        down,
    };
    tell(hwnd, event);
}

/// Says which of the keys have gone up meanwhile.
fn still_down(hwnd: HWND) {
    let keys = touch(hwnd, |touch| touch.keys.clone()).unwrap_or_default();
    if keys.is_empty() {
        // SAFETY: a window of this thread.
        let _ = unsafe { KillTimer(Some(hwnd), STILL_DOWN) };
    }
    for key in keys {
        // SAFETY: a plain query. The highest bit says that it is down.
        if unsafe { GetAsyncKeyState(key.0.into()) } >= 0 {
            note(hwnd, key, false);
        }
    }
}

/// Shift, Ctrl and Alt may have gone down before the window had the focus.
fn hold_modifiers(hwnd: HWND) {
    for (vk, scan_code, extended) in MODIFIERS {
        // SAFETY: a plain query. The highest bit says that it is down.
        let down = unsafe { GetKeyState(vk.into()) } < 0;
        let same = |held: &(u16, u16, bool)| (held.1, held.2) == (scan_code, extended);
        if down && touch(hwnd, |touch| !touch.keys.iter().any(same)) == Some(true) {
            note(hwnd, (vk, scan_code, extended), true);
        }
    }
}

/// The cursor looks as it does over the original.
fn set_cursor(hwnd: HWND) {
    if let Some(shape) = owner(hwnd).and_then(|owner| with(owner, |pane| pane.said.cursor)) {
        // SAFETY: one of Windows' own cursors.
        unsafe { SetCursor(Some(cursor_of(shape))) };
    }
}

/// It looks different over there now. If the mouse rests over the picture,
/// Windows would not ask.
pub fn cursor_changed(hwnd: HWND) {
    let mut at = POINT::default();
    // SAFETY: a live variable and a plain query.
    let here = unsafe { GetCursorPos(&mut at).is_ok() && WindowFromPoint(at) == hwnd };
    if here {
        set_cursor(hwnd);
    }
}
