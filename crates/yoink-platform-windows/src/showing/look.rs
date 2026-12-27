//! How a window that shows one of another PC looks, but for the picture.

use std::cell::Cell;

use windows::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DRAW_TEXT_FORMAT,
    DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FillRect, GetTextExtentPoint32W, HDC, HFONT,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::core::w;

use super::places::{Bar, height, scaled, width};

const BAR: u32 = 0x20232B;
const BACK: u32 = 0x16181E;
const HOT: u32 = 0x343946;
const HELD: u32 = 0x454B5B;
const TEXT: u32 = 0xFFFFFF;
const QUIET: u32 = 0x9AA2B4;
const ACCENT: u32 = 0x8AB4FF;
/// At 96 dpi.
const TEXT_PX: i32 = 13;
const MESSAGE_PX: i32 = 16;
const LABEL: &str = "Send back";

/// A button in the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Minimize,
    SendBack,
}

/// What there is to paint.
#[derive(Debug)]
pub struct Face<'a> {
    pub bar: Bar,
    pub inside: RECT,
    pub dpi: u32,
    /// The PC the window is from.
    pub from: &'a str,
    pub title: &'a str,
    /// Said at the end of the bar: why it cannot be used.
    pub note: Option<&'a str>,
    /// Instead of a picture.
    pub message: Option<String>,
    pub active: bool,
    pub hot: Option<Button>,
    pub held: Option<Button>,
}

fn color(rgb: u32) -> COLORREF {
    let [b, g, r, _] = rgb.to_le_bytes();
    COLORREF(u32::from_le_bytes([r, g, b, 0]))
}

/// Text of this height, for as long as `f` runs.
pub fn with_font<R>(dc: HDC, px: i32, bold: bool, f: impl FnOnce() -> R) -> R {
    // SAFETY: the font is taken out of `dc` before it is deleted. Without one,
    // Windows uses its own.
    unsafe {
        let font: HFONT = CreateFontW(
            -px,
            0,
            0,
            0,
            if bold { 600 } else { 400 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old = SelectObject(dc, font.into());
        let out = f();
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
        out
    }
}

fn text_width(dc: HDC, text: &str) -> i32 {
    let (text, mut size): (Vec<u16>, _) = (text.encode_utf16().collect(), SIZE::default());
    // SAFETY: live variables.
    let _ = unsafe { GetTextExtentPoint32W(dc, &text, &mut size) };
    size.cx
}

/// How wide the label of the button is.
pub fn label_width(dpi: u32) -> i32 {
    thread_local! {
        static LAST: Cell<(u32, i32)> = const { Cell::new((0, 0)) };
    }
    let (known, wide) = LAST.get();
    if known == dpi {
        return wide;
    }
    // SAFETY: a context of our own.
    let wide = unsafe {
        let dc = CreateCompatibleDC(None);
        let px = scaled(TEXT_PX, dpi);
        let wide = with_font(dc, px, false, || text_width(dc, LABEL));
        let _ = DeleteDC(dc);
        wide
    };
    LAST.set((dpi, wide));
    wide
}

/// Fills an area with a colour.
pub fn fill(dc: HDC, area: &RECT, rgb: u32) {
    // SAFETY: the brush lives until it has been used.
    unsafe {
        let brush = CreateSolidBrush(color(rgb));
        FillRect(dc, area, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// Writes a text into an area.
pub fn write(dc: HDC, text: &str, area: RECT, rgb: u32, how: DRAW_TEXT_FORMAT) {
    let (mut text, mut area): (Vec<u16>, _) = (text.encode_utf16().collect(), area);
    if text.is_empty() {
        return;
    }
    // SAFETY: live variables; nothing is added to the text.
    unsafe {
        SetTextColor(dc, color(rgb));
        DrawTextW(dc, &mut text, &mut area, how | DT_NOPREFIX);
    }
}

/// Paints all of the window but the picture.
pub fn paint(hwnd: HWND, face: &Face<'_>) {
    let all = face.inside;
    let mut about = PAINTSTRUCT::default();
    // SAFETY: a context and a bitmap of our own, which are freed at the end. It
    // is painted there first so that nothing flickers.
    unsafe {
        let to = BeginPaint(hwnd, &mut about);
        let dc = CreateCompatibleDC(Some(to));
        let bitmap = CreateCompatibleBitmap(to, width(&all).max(1), height(&all).max(1));
        let old = SelectObject(dc, bitmap.into());
        SetBkMode(dc, TRANSPARENT);
        draw(dc, face);
        let _ = BitBlt(to, 0, 0, width(&all), height(&all), Some(dc), 0, 0, SRCCOPY);
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        let _ = EndPaint(hwnd, &about);
    }
}

fn draw(dc: HDC, face: &Face<'_>) {
    let (bar, dpi) = (&face.bar, face.dpi);
    fill(dc, &face.inside, BACK);
    fill(dc, &bar.all, BAR);
    let line = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    let (px, mut rest) = (scaled(TEXT_PX, dpi), bar.text);
    // Names of PCs are short, those of windows are not.
    with_font(dc, px, true, || {
        write(
            dc,
            face.from,
            rest,
            if face.active { ACCENT } else { QUIET },
            line,
        );
        rest.left += text_width(dc, face.from) + scaled(8, dpi);
    });
    with_font(dc, px, false, || {
        if let Some(note) = face.note {
            let wide = text_width(dc, note);
            let left = (rest.right - wide).max(rest.left);
            write(dc, note, RECT { left, ..rest }, ACCENT, line);
            rest.right = left - scaled(12, dpi);
        }
        if rest.left < rest.right {
            write(
                dc,
                face.title,
                rest,
                if face.active { TEXT } else { QUIET },
                line,
            );
        }
        for (button, area) in [
            (Button::Minimize, bar.minimize),
            (Button::SendBack, bar.send_back),
        ] {
            if face.held == Some(button) && face.hot == Some(button) {
                fill(dc, &area, HELD);
            } else if face.hot == Some(button) && face.held.is_none() {
                fill(dc, &area, HOT);
            }
        }
        write(dc, LABEL, bar.send_back, TEXT, line | DT_CENTER);
    });
    let (half, thin) = (scaled(5, dpi), scaled(1, dpi).max(1));
    let (x, y) = (
        (bar.minimize.left + bar.minimize.right) / 2,
        (bar.minimize.top + bar.minimize.bottom) / 2,
    );
    let dash = RECT {
        left: x - half,
        top: y,
        right: x + half,
        bottom: y + thin,
    };
    fill(dc, &dash, TEXT);
    let Some(message) = &face.message else {
        return;
    };
    with_font(dc, scaled(MESSAGE_PX, dpi), false, || {
        let room = RECT {
            left: face.inside.left + scaled(24, dpi),
            top: bar.all.bottom,
            right: face.inside.right - scaled(24, dpi),
            bottom: face.inside.bottom,
        };
        // Broken into lines there is no middle, so it is found by hand.
        let lines = (text_width(dc, message) / width(&room).max(1) + 1).min(4);
        let top = room.top + (height(&room) - lines * scaled(MESSAGE_PX + 6, dpi)) / 2;
        write(
            dc,
            message,
            RECT { top, ..room },
            QUIET,
            DT_CENTER | DT_WORDBREAK,
        );
    });
}
