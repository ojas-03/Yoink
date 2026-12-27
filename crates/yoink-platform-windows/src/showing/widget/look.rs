//! How a widget looks, but for the picture in it: Windows itself puts that there.

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DT_END_ELLIPSIS, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, EndPaint, HDC, PAINTSTRUCT, SRCCOPY, SelectObject,
    SetBkMode, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx, HICON};

use super::super::look::{fill, with_font, write};
use super::super::places::{height, scaled, width};
use super::window::Button;
use crate::input::canvas::Canvas;

const BACK: u32 = 0x1B1E26;
const WARM: u32 = 0x252935;
const TEXT: u32 = 0xFFFFFF;
const QUIET: u32 = 0x9AA2B4;
const ACCENT: u32 = 0x8AB4FF;

/// At 96 dpi: the icon of the program, the texts, and the icon that brings the
/// window back with its distance to the corner of the picture.
const ICON: i32 = 22;
const ICON_AWAY: i32 = 15;
/// The icon of the program when there is nothing else.
const TAB_ICON: i32 = 28;
const TITLE_PX: i32 = 13;
const LINE_PX: i32 = 12;
const BUTTON: i32 = 34;
const BUTTON_AWAY: i32 = 8;
const BUTTON_GAP: i32 = 6;

/// What is in the row below the picture.
#[derive(Debug)]
pub struct Row<'a> {
    pub icon: HICON,
    /// What the window calls itself.
    pub title: &'a str,
    /// Where it is, or what a click does.
    pub line: &'a str,
    /// The line is about what a click does.
    pub inviting: bool,
    /// Of 1: 1 when it is all that there is, and only its icon is to be seen until the
    /// mouse is on it.
    pub folded: f32,
    /// Its icon is on the right.
    pub icon_right: bool,
    /// What is left free on the left and on the right.
    pub margins: (i32, i32),
}

fn mix(a: u32, b: u32, way: f32) -> u32 {
    let part = |shift: u32| {
        let (a, b) = ((a >> shift & 0xFF) as f32, (b >> shift & 0xFF) as f32);
        ((a + (b - a) * way.clamp(0.0, 1.0)).round() as u32) << shift
    };
    part(16) | part(8) | part(0)
}

/// Paints all of a widget. The `row` at the bottom is `high` pixels high, and as
/// strong as it is to be seen, both less on the way. It is `warm` when the mouse
/// is over it.
pub fn paint(
    hwnd: HWND,
    inside: &RECT,
    high: i32,
    (strong, warm): (f32, f32),
    row: &Row<'_>,
    dpi: u32,
) {
    let back = mix(BACK, WARM, warm);
    let above = RECT {
        bottom: inside.bottom - high,
        ..*inside
    };
    let mut about = PAINTSTRUCT::default();
    // SAFETY: a context and a bitmap of our own, which are freed at the end. The
    // row is painted there first so that nothing flickers.
    unsafe {
        let to = BeginPaint(hwnd, &mut about);
        fill(to, &above, back);
        if high > 0 {
            let dc = CreateCompatibleDC(Some(to));
            let bitmap = CreateCompatibleBitmap(to, width(inside).max(1), high);
            let old = SelectObject(dc, bitmap.into());
            SetBkMode(dc, TRANSPARENT);
            let room = RECT {
                left: 0,
                top: 0,
                right: width(inside),
                bottom: high,
            };
            fill(dc, &room, back);
            draw_row(dc, &room, back, strong, row, dpi);
            let _ = BitBlt(
                to,
                0,
                above.bottom,
                width(inside),
                high,
                Some(dc),
                0,
                0,
                SRCCOPY,
            );
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
        }
        let _ = EndPaint(hwnd, &about);
    }
}

fn draw_row(dc: HDC, room: &RECT, back: u32, strong: f32, row: &Row<'_>, dpi: u32) {
    let s = |size| scaled(size, dpi);
    let room = RECT {
        left: room.left + row.margins.0,
        right: room.right - row.margins.1,
        ..*room
    };
    // In the middle of a tab that is as wide as it is high.
    let grown = ((TAB_ICON - ICON) as f32 * row.folded).round() as i32;
    let (size, middle) = (s(ICON + grown), height(&room) / 2);
    let beside = s(ICON_AWAY) - s(grown) / 2;
    let left = if row.icon_right {
        room.right - beside - size
    } else {
        room.left + beside
    };
    let place = (left, middle - size / 2);
    // SAFETY: a live context and an icon of another window or of Windows; without
    // one nothing is drawn.
    let _ = unsafe {
        DrawIconEx(
            dc, place.0, place.1, row.icon, size, size, 0, None, DI_NORMAL,
        )
    };
    let (icon, end) = (s(47) + s(grown) / 2, s(12));
    let sides = if row.icon_right {
        (room.left + end, room.right - icon)
    } else {
        (room.left + icon, room.right - end)
    };
    if sides.1 - sides.0 < s(8) {
        return;
    }
    // A name that comes out beside an icon does so softly.
    let out = (sides.1 - sides.0) as f32 / s(120) as f32;
    let strong = strong * if row.folded > 0.0 { out.min(1.0) } else { 1.0 };
    let line = |top: i32, high: i32| RECT {
        left: sides.0,
        top,
        right: sides.1,
        bottom: top + high,
    };
    let how = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    let half = s(18);
    with_font(dc, s(TITLE_PX), true, || {
        write(
            dc,
            row.title,
            line(middle - half, half),
            mix(back, TEXT, strong),
            how,
        );
    });
    with_font(dc, s(LINE_PX), false, || {
        let rgb = if row.inviting { ACCENT } else { QUIET };
        write(
            dc,
            row.line,
            line(middle, half),
            mix(back, rgb, strong),
            how,
        );
    });
}

/// Where a button is in a widget with this picture: the one that brings the window back
/// in the corner, and the other one beside it.
pub fn button_area(picture: &RECT, button: Button, dpi: u32) -> RECT {
    let (size, away) = (scaled(BUTTON, dpi), scaled(BUTTON_AWAY, dpi));
    let beside = match button {
        Button::Back => 0,
        Button::Fold => size + scaled(BUTTON_GAP, dpi),
    };
    let right = picture.right - away - beside;
    RECT {
        left: right - size,
        top: picture.top + away,
        right,
        bottom: picture.top + away + size,
    }
}

/// A button on its round ground, which is lighter when the mouse is on it. The one that
/// brings the window back has two arrows that point apart; the other one has a line, as
/// what makes a window small has everywhere.
pub fn button(button: Button, dpi: u32, (hot, held): (bool, bool)) -> Canvas {
    let size = scaled(BUTTON, dpi);
    let (side, unit) = (size as f32, size as f32 / 34.0);
    let mut canvas = Canvas::new(size, size);
    let (ground, ink) = match (hot, held) {
        (true, true) => (mix(ACCENT, BACK, 0.25), BACK),
        (true, false) => (ACCENT, BACK),
        _ => (BACK, TEXT),
    };
    let all = (0.0, 0.0, side, side);
    let half = side / 2.0;
    let round = 9.0 * unit;
    canvas.fill(all, ground, if hot { 1.0 } else { 0.88 }, 1.0, |x, y| {
        let (dx, dy) = (
            (x - half).abs() - half + round,
            (y - half).abs() - half + round,
        );
        dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - round
    });
    if button == Button::Fold {
        canvas.fill(all, ink, 1.0, 1.0, |x, y| {
            let (x, y) = (x / unit, y / unit);
            ((x - x.clamp(10.5, 23.5)).hypot(y - 17.0) - 0.9) * unit
        });
        return canvas;
    }
    // Each arrow is a line and the two of its head. The second is the first one
    // turned by half around the middle.
    let lines = [
        ((19.0, 15.0), (24.5, 9.5)),
        ((19.8, 9.5), (24.5, 9.5)),
        ((24.5, 9.5), (24.5, 14.2)),
    ];
    let away = |x: f32, y: f32| {
        let to_line = |((ax, ay), (bx, by)): ((f32, f32), (f32, f32))| {
            let (dx, dy) = (bx - ax, by - ay);
            let along = ((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy);
            let along = along.clamp(0.0, 1.0);
            (x - ax - along * dx).hypot(y - ay - along * dy)
        };
        lines.map(to_line).into_iter().fold(f32::MAX, f32::min)
    };
    canvas.fill(all, ink, 1.0, 1.0, |x, y| {
        let (x, y) = (x / unit, y / unit);
        (away(x, y).min(away(34.0 - x, 34.0 - y)) - 0.9) * unit
    });
    canvas
}

/// Whether a place is on the icon.
pub fn is_on(area: &RECT, at: POINT) -> bool {
    super::super::places::contains(area, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As text: where the icon has its ink.
    #[test]
    fn the_icon_is_two_arrows_that_point_apart() {
        let canvas = button(Button::Back, 96, (false, false));
        let ink = |x: i32, y: i32| canvas.at(x, y) & 0xFF > 0xC0;
        assert!(
            ink(24, 9) && ink(21, 12) && ink(24, 13),
            "to the upper right"
        );
        assert!(ink(9, 24) && ink(12, 21) && ink(9, 20), "to the lower left");
        assert!(!ink(17, 17) && !ink(9, 9) && !ink(24, 24));
        // Round corners, and a ground that lets a little through.
        assert_eq!(canvas.at(0, 0), 0);
        assert!((0xD0..0xFF).contains(&(canvas.at(17, 4) >> 24)));
        let large = button(Button::Back, 144, (true, false));
        assert_eq!(large.size(), (51, 51));
    }

    #[test]
    fn the_other_one_is_a_line() {
        let canvas = button(Button::Fold, 96, (false, false));
        let ink = |x: i32, y: i32| canvas.at(x, y) & 0xFF > 0x90;
        assert!(ink(12, 17) && ink(17, 17) && ink(22, 17));
        assert!(!ink(17, 13) && !ink(17, 21) && !ink(7, 17) && !ink(27, 17));
    }

    #[test]
    fn the_icon_is_in_the_corner_of_the_picture() {
        let picture = RECT {
            left: 0,
            top: 0,
            right: 236,
            bottom: 148,
        };
        let area = button_area(&picture, Button::Back, 96);
        assert_eq!((area.right, area.top), (228, 8));
        assert!(is_on(&area, POINT { x: 210, y: 20 }));
        assert!(!is_on(&area, POINT { x: 118, y: 74 }));
        let beside = button_area(&picture, Button::Fold, 96);
        assert_eq!((beside.right, beside.top), (area.left - 6, 8));
    }
}
