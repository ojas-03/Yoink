//! How a window that shows one of another PC looks, but for the picture.

use std::cell::Cell;

use windows::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DRAW_TEXT_FORMAT,
    DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FillRect, GetStockObject, GetTextExtentPoint32W, HDC, HFONT,
    NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT, RoundRect, SRCCOPY, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::core::w;

use super::places::{Bar, height, scaled, width};
use crate::look::Look;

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
    /// Said at the end of the bar: why it cannot be used.
    pub note: Option<&'a str>,
    /// Instead of a picture.
    pub message: Option<String>,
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

/// The same with round corners.
fn fill_round(dc: HDC, area: &RECT, rgb: u32, radius: i32) {
    // SAFETY: the brush is taken out of `dc` before it is deleted; the pen is one
    // of Windows' own.
    unsafe {
        let brush = CreateSolidBrush(color(rgb));
        let old = SelectObject(dc, brush.into());
        let pen = SelectObject(dc, GetStockObject(NULL_PEN));
        // Without a pen the last column and row stay empty.
        let (right, bottom) = (area.right + 1, area.bottom + 1);
        let _ = RoundRect(
            dc,
            area.left,
            area.top,
            right,
            bottom,
            2 * radius,
            2 * radius,
        );
        SelectObject(dc, pen);
        SelectObject(dc, old);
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
    let (bar, dpi, look) = (&face.bar, face.dpi, Look::now());
    fill(dc, &face.inside, look.ground);
    fill(dc, &bar.all, look.raised);
    // A hairline parts the casing from the window inside it.
    let thin = scaled(1, dpi).max(1);
    let edge = RECT {
        left: bar.all.left,
        top: bar.all.bottom - thin,
        right: bar.all.right,
        bottom: bar.all.bottom,
    };
    fill(dc, &edge, look.ground);
    let line = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    let (px, mut rest) = (scaled(TEXT_PX, dpi), bar.text);
    // Where the window is from, in small quiet letters. Never bright or fat: it is
    // a fact about the window, not a link and not its name — that one the window
    // shows itself, right below.
    with_font(dc, px, false, || {
        let from = format!("From {}", face.from);
        write(dc, &from, rest, look.quiet, line);
        if let Some(note) = face.note {
            let wide = text_width(dc, note);
            let left = (rest.right - wide).max(rest.left);
            write(dc, note, RECT { left, ..rest }, look.accent, line);
            rest.right = left - scaled(12, dpi);
        }
        // At rest, with the mouse over it, and pressed.
        let under = |button, [calm, hot, held]: [u32; 3]| match (face.hot, face.held) {
            (Some(over), Some(down)) if over == button && down == button => held,
            (Some(over), None) if over == button => hot,
            _ => calm,
        };
        let minimize = under(Button::Minimize, [look.raised, look.hot, look.held]);
        fill(dc, &bar.minimize, minimize);
        // Send back is a button, and looks like one: a soft ground under its label.
        let tight = RECT {
            left: bar.send_back.left + scaled(2, dpi),
            top: bar.send_back.top + scaled(4, dpi),
            right: bar.send_back.right - scaled(2, dpi),
            bottom: bar.send_back.bottom - scaled(4, dpi),
        };
        let send_back = under(Button::SendBack, [look.hot, look.held, look.hot]);
        fill_round(dc, &tight, send_back, scaled(4, dpi));
        write(dc, LABEL, bar.send_back, look.text, line | DT_CENTER);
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
    fill(dc, &dash, look.text);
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
            look.quiet,
            DT_CENTER | DT_WORDBREAK,
        );
    });
}
