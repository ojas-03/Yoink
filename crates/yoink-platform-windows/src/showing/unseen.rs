//! Windows of other programs that are out of sight on this PC and go on drawing.
//!
//! Windows does not draw a window that is minimised or beyond the screen. It
//! does draw one whose opacity is 0, and neither a picture of that window alone
//! nor the small ones in the taskbar know about its opacity. At 0 the mouse goes
//! through to what lies behind, at 1 of 255 it gets to the window, though still
//! nobody can see it. Modern programs draw without a surface that Windows knows,
//! and then the opacity does not matter to the mouse: their windows have to be
//! marked as transparent for it. Above all others a window counts as visible, so
//! browsers do not stop either.
//!
//! How a window was before is written on the window itself. Whoever finds that
//! mark can give it back: this process, the guard that outlives it, or the next
//! Yoink (I10).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_HWNDPREV, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetLayeredWindowAttributes,
    GetPropW, GetWindow, GetWindowLongPtrW, GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST,
    IsHungAppWindow, IsWindowVisible, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, LWA_COLORKEY,
    RemovePropW, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SetLayeredWindowAttributes, SetPropW, SetWindowLongPtrW, SetWindowPos, WINDOW_EX_STYLE,
    WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};
use windows::core::{PCWSTR, Result, w};

use super::family::all_windows;
use super::stage::lock;
use crate::drag::is_drag_window;

const MARK: PCWSTR = w!("Yoink.Unseen");

/// Nothing is to be seen, and the mouse goes through.
pub const GONE: u8 = 0;
/// Nothing is to be seen either, but the mouse gets there.
pub const USABLE: u8 = 1;

/// How a window was before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Before {
    /// It had an opacity or a transparent colour of its own already.
    layered: bool,
    topmost: bool,
    /// The mouse went through it already.
    through: bool,
    flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS,
    alpha: u8,
    key: COLORREF,
}

impl Before {
    /// As one number, never 0: a mark holds no more.
    fn pack(self) -> isize {
        let flags = u64::from(self.flags.0 & 0b11);
        let bits = 1 | u64::from(self.layered) << 1 | u64::from(self.topmost) << 2 | flags << 3;
        let bits = bits | u64::from(self.through) << 5;
        (bits | u64::from(self.alpha) << 8 | u64::from(self.key.0) << 16) as isize
    }

    fn unpack(mark: isize) -> Self {
        let bits = mark as u64;
        Self {
            layered: bits & 2 != 0,
            topmost: bits & 4 != 0,
            through: bits & 32 != 0,
            flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS((bits >> 3 & 0b11) as u32),
            alpha: (bits >> 8) as u8,
            key: COLORREF((bits >> 16) as u32),
        }
    }
}

fn mark(hwnd: HWND) -> Option<Before> {
    // SAFETY: a plain query.
    let mark = unsafe { GetPropW(hwnd, MARK) }.0 as isize;
    (mark != 0).then(|| Before::unpack(mark))
}

fn style(hwnd: HWND) -> WINDOW_EX_STYLE {
    // SAFETY: a plain query.
    WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32)
}

/// The transparent colour, the opacity and which of the two counts. `None` when
/// the window has neither, or paints how much is to be seen of it by itself.
fn attributes(hwnd: HWND) -> Option<(COLORREF, u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS)> {
    let (mut key, mut alpha) = (COLORREF(0), 255u8);
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    let (to_key, to_alpha, to_flags) = (&raw mut key, &raw mut alpha, &raw mut flags);
    // SAFETY: live variables.
    unsafe { GetLayeredWindowAttributes(hwnd, Some(to_key), Some(to_alpha), Some(to_flags)) }
        .ok()?;
    Some((key, alpha, flags))
}

/// Whether it is a menu. Windows lets them fade in, and does for that what we do
/// here: whatever it says of them then is only for a moment.
fn is_menu(hwnd: HWND) -> bool {
    let mut name = [0u16; 8];
    // SAFETY: a live buffer that knows its length.
    let len = unsafe { GetClassNameW(hwnd, &mut name) };
    String::from_utf16_lossy(&name[..len.max(0) as usize]) == "#32768"
}

/// How it is now, before anything is changed. `None` when it paints by itself how
/// much is to be seen of it: that cannot be overruled.
fn now(hwnd: HWND) -> Option<Before> {
    let style = style(hwnd);
    let layered = style.contains(WS_EX_LAYERED) && !is_menu(hwnd);
    let (key, alpha, flags) = if layered {
        attributes(hwnd)?
    } else {
        (COLORREF(0), 255, LWA_ALPHA)
    };
    Some(Before {
        layered,
        topmost: style.contains(WS_EX_TOPMOST),
        through: style.contains(WS_EX_TRANSPARENT),
        flags,
        alpha,
        key,
    })
}

/// More windows than this do not lie above another one.
const MOST_ABOVE: usize = 500;

/// Whether we have taken it out of sight.
pub fn is_unseen(hwnd: HWND) -> bool {
    mark(hwnd).is_some()
}

/// Takes a window out of sight, or sees to it that it still is. On `top` it lies
/// above all others. `false` when that does not work with this one: then it is as
/// it was.
///
/// Waits for the program, so not for one that hangs.
pub fn hide(hwnd: HWND, opacity: u8, top: bool) -> bool {
    // SAFETY: a plain query.
    if unsafe { IsHungAppWindow(hwnd) }.as_bool() {
        return false;
    }
    let known = mark(hwnd);
    let Some(before) = known.or_else(|| now(hwnd)) else {
        return false;
    };
    let hidden = hide_from(hwnd, before, known.is_none(), opacity, top);
    if let Err(error) = &hidden {
        tracing::info!(%error, "a window cannot be taken out of sight");
        if known.is_none() {
            give_back(hwnd);
        }
    }
    hidden.is_ok()
}

fn hide_from(hwnd: HWND, before: Before, new: bool, opacity: u8, top: bool) -> Result<()> {
    // SAFETY: plain window calls, about a window that may be gone: then they
    // only give errors.
    unsafe {
        if new {
            // First of all, so that nothing is changed that nobody knows of.
            SetPropW(hwnd, MARK, Some(HANDLE(before.pack() as _)))?;
        }
        let style = style(hwnd);
        let wanted = wanted(style, before, opacity);
        if style != wanted {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted.0 as isize);
            if style.contains(WS_EX_TRANSPARENT) && !wanted.contains(WS_EX_TRANSPARENT) {
                let_in(hwnd);
            }
        }
        SetLayeredWindowAttributes(hwnd, before.key, opacity, before.flags | LWA_ALPHA)?;
        if top && !style.contains(WS_EX_TOPMOST) {
            order(hwnd, HWND_TOPMOST)?;
        }
    }
    Ok(())
}

/// The style that a window has to have while it is out of sight.
fn wanted(style: WINDOW_EX_STYLE, before: Before, opacity: u8) -> WINDOW_EX_STYLE {
    let through = style.contains(WS_EX_NOREDIRECTIONBITMAP) && opacity == GONE;
    if through || before.through {
        style | WS_EX_LAYERED | WS_EX_TRANSPARENT
    } else {
        (style | WS_EX_LAYERED) & !WS_EX_TRANSPARENT
    }
}

/// Whether the mouse gets to something that lies on it.
fn is_covered(hwnd: HWND) -> bool {
    let area = |hwnd: HWND| {
        let mut area = RECT::default();
        // SAFETY: a live variable.
        let known = unsafe { GetWindowRect(hwnd, &mut area) }.is_ok();
        known.then_some(area)
    };
    let Some(own) = area(hwnd) else {
        return false;
    };
    let through = WS_EX_LAYERED | WS_EX_TRANSPARENT;
    let mut next = hwnd;
    // The order may change meanwhile, so this comes to an end by itself.
    for _ in 0..MOST_ABOVE {
        // SAFETY: a plain query, also about a window that is gone.
        let Ok(above) = (unsafe { GetWindow(next, GW_HWNDPREV) }) else {
            return false;
        };
        next = above;
        // SAFETY: a plain query.
        let visible = unsafe { IsWindowVisible(above) }.as_bool() && !is_drag_window(above);
        let meets = |other: RECT| {
            let beside = other.left >= own.right || own.left >= other.right;
            !beside && other.top < own.bottom && own.top < other.bottom
        };
        if visible && !style(above).contains(through) && area(above).is_some_and(meets) {
            return true;
        }
    }
    false
}

/// Above all others that are always on top, if any of them lies on it. Never waits for
/// the program, so it may come up at any time after this.
pub fn raise(hwnd: HWND) {
    if mark(hwnd).is_some() && is_covered(hwnd) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        // SAFETY: a plain window call.
        let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
    }
}

/// The mouse has got to this window since then. As an integer: `HWND` is not `Send`.
static LET_IN: Mutex<Option<(isize, Instant)>> = Mutex::new(None);
/// Windows shows every change by then, also on a slow screen.
const SHOWN_AFTER: Duration = Duration::from_millis(50);

fn let_in(hwnd: HWND) {
    *lock(&LET_IN) = Some((hwnd.0 as isize, Instant::now()));
}

/// Whether the mouse has got to this window long enough for the wheel. Where that goes
/// is decided by what the screen shows, and a window that was let in only just now is
/// not there yet.
pub fn wheel_gets_there(hwnd: HWND) -> bool {
    let last = lock(&LET_IN);
    last.is_none_or(|(last, at)| last != hwnd.0 as isize || at.elapsed() >= SHOWN_AFTER)
}

/// Whether it is out of sight, and nobody uses it with the mouse or the keyboard.
pub fn rests(hwnd: HWND) -> bool {
    let closed = attributes(hwnd).is_some_and(|(_, alpha, _)| alpha == GONE);
    // SAFETY: a plain query.
    mark(hwnd).is_some() && closed && unsafe { GetForegroundWindow() } != hwnd
}

/// Changes only whether the mouse gets there, as far as that depends on the
/// opacity alone. Never waits for the program.
pub fn set_opacity(hwnd: HWND, opacity: u8) {
    if let Some(before) = mark(hwnd) {
        if opacity != GONE && attributes(hwnd).is_none_or(|(_, alpha, _)| alpha == GONE) {
            let_in(hwnd);
        }
        let flags = before.flags | LWA_ALPHA;
        // SAFETY: a plain window call.
        let _ = unsafe { SetLayeredWindowAttributes(hwnd, before.key, opacity, flags) };
    }
}

/// Whether anything of a window that is out of sight has come back by itself.
pub fn has_come_out(hwnd: HWND, opacity: u8, top: bool) -> bool {
    let style = style(hwnd);
    let as_told = |(_, alpha, flags): (COLORREF, u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS)| {
        flags.contains(LWA_ALPHA) && alpha == opacity
    };
    mark(hwnd).is_none_or(|before| style != wanted(style, before, opacity))
        || !attributes(hwnd).is_some_and(as_told)
        || top && !style.contains(WS_EX_TOPMOST)
}

/// Gives a window back as it was. Does nothing with others.
pub fn give_back(hwnd: HWND) {
    let Some(before) = mark(hwnd) else {
        return;
    };
    // SAFETY: plain window calls.
    unsafe {
        if before.layered {
            let _ = SetLayeredWindowAttributes(hwnd, before.key, before.alpha, before.flags);
        } else {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        let mut style = style(hwnd);
        for (flag, had) in [
            (WS_EX_LAYERED, before.layered),
            (WS_EX_TRANSPARENT, before.through),
        ] {
            style = if had { style | flag } else { style & !flag };
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style.0 as isize);
        if !before.layered {
            // Old programs only paint what they are asked for.
            let all = RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN;
            let _ = RedrawWindow(Some(hwnd), None, None, all);
        }
        if !before.topmost && style.contains(WS_EX_TOPMOST) {
            let _ = order(hwnd, HWND_NOTOPMOST);
        }
        // Last, so that whoever comes after a crash finds it.
        let _ = RemovePropW(hwnd, MARK);
    }
}

/// Gives back all windows of this desktop that are out of sight, whoever did that.
pub fn give_all_back() -> usize {
    let mut all = all_windows();
    all.retain(|hwnd| is_unseen(*hwnd));
    for hwnd in &all {
        give_back(*hwnd);
    }
    all.len()
}

fn order(hwnd: HWND, after: HWND) -> Result<()> {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    // SAFETY: a plain window call.
    unsafe { SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, flags) }
}

/// A colour of its own never gets lost.
const _: () = assert!(LWA_COLORKEY.0 | LWA_ALPHA.0 == 0b11);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_holds_all_there_is_to_know() {
        for bits in 0..8 {
            for (flags, alpha, key) in [(0, 0, 0), (1, 255, 0xFFFFFF), (2, 200, 0x123456)] {
                let before = Before {
                    layered: bits & 1 != 0,
                    topmost: bits & 2 != 0,
                    through: bits & 4 != 0,
                    flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS(flags),
                    alpha,
                    key: COLORREF(key),
                };
                let mark = before.pack();
                assert_ne!(mark, 0);
                assert_eq!(Before::unpack(mark), before);
            }
        }
    }
}
