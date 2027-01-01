//! Showing a window of this PC on another one (phase 6).

mod asked;
mod captured;
mod card;
mod catalog;
mod family;
mod film;
mod hold;
mod home;
mod inhand;
mod look;
mod pane;
mod places;
mod reach;
mod scale;
mod sight;
mod stage;
mod surface;
#[cfg(test)]
mod tests;
mod thumbnails;
mod touch;
mod unseen;
mod veil;
mod widget;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, InternalGetWindowText, IsIconic, IsWindow,
};
use yoink_platform::{WindowGone, WindowView};

use card::Card;
use family::{Source, Whole};

pub use catalog::WinWindowCatalog;
pub use thumbnails::{Preview, icon_preview, thumbnail};
pub use stage::WinWindowStage;
pub use veil::give_back_when_alone;
pub use widget::WinAwayWindows;

/// Longer titles are cut.
const TITLE_MAX: usize = 512;

/// Begins to take pictures of a window and all that belongs to it.
fn view(hwnd: HWND) -> Result<Box<dyn WindowView>, WindowGone> {
    Ok(Box::new(Whole::new(hwnd, source(hwnd, None)?)?))
}

/// Begins to take pictures of a single window, the best way that works for it.
fn source(hwnd: HWND, card: Option<Card>) -> Result<Box<dyn Source>, WindowGone> {
    if unseen::is_unseen(hwnd) && !captured::may_go_without_border() {
        return Ok(Box::new(asked::Asked::new(hwnd)?));
    }
    match captured::Captured::new(hwnd, card) {
        Ok(source) => Ok(Box::new(source)),
        Err(WindowGone::Closed) => Err(WindowGone::Closed),
        Err(WindowGone::Refused) => Ok(Box::new(asked::Asked::new(hwnd)?)),
    }
}

/// What a window calls itself. Does not wait for its program: it may hang.
fn title(hwnd: HWND) -> String {
    let mut text = [0u16; TITLE_MAX];
    // SAFETY: a live buffer that knows its length.
    let len = unsafe { InternalGetWindowText(hwnd, &mut text) };
    String::from_utf16_lossy(&text[..len.max(0) as usize])
}

/// Whether it is a window that shows one of another PC.
pub fn is_pane(hwnd: HWND) -> bool {
    let mut name = [0u16; 32];
    // SAFETY: a live buffer that knows its length, and a constant text.
    unsafe {
        let len = GetClassNameW(hwnd, &mut name).max(0) as usize;
        name[..len] == *pane::PANE.as_wide()
    }
}

fn is_open(hwnd: HWND) -> bool {
    // SAFETY: a plain query, also about a window that is gone.
    unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

fn is_minimized(hwnd: HWND) -> bool {
    // SAFETY: as above.
    unsafe { IsIconic(hwnd) }.as_bool()
}

/// Where the frame that one sees is on the screen.
fn frame(hwnd: HWND) -> Option<RECT> {
    let mut seen = RECT::default();
    let size = size_of_val(&seen) as u32;
    // SAFETY: a live variable of the size that is told.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut seen).cast(),
            size,
        )
    }
    .ok()?;
    Some(seen)
}
