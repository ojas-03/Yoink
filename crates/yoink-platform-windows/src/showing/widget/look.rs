//! How a widget looks, but for the picture in it: Windows itself puts that there.

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, EndPaint, GdiFlush, HDC, PAINTSTRUCT,
    SRCCOPY, SelectObject, SetBkMode, TRANSPARENT,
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
/// How much of the colour of its program a row has, and how much lighter it is with the
/// mouse on it.
const TINT: f32 = 0.45;
const WARMER: f32 = 0.08;

/// At 96 dpi, on a widget: the icon of its program and how far that is from the side, the
/// room between things in the row, and its text.
const ICON: i32 = 16;
const ICON_AWAY: i32 = 6;
const ROOM: i32 = 5;
const TEXT_PX: i32 = 11;
/// The same on an icon at the edge, where there is room for two lines beside it.
const TAB_ICON: i32 = 28;
const TAB_ICON_AWAY: i32 = 12;
const TAB_TEXT: i32 = 50;
const TITLE_PX: i32 = 13;
const LINE_PX: i32 = 12;
/// The number of those that lie behind it.
const MORE: i32 = 18;
const MORE_PX: i32 = 10;
/// The buttons on the picture, and how far they are from its corner and from each other.
const BUTTON: i32 = 24;
const BUTTON_AWAY: i32 = 5;
const BUTTON_GAP: i32 = 4;

/// What the text in the row is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    /// Something besides.
    Quiet,
    /// What a click does.
    Inviting,
}

impl Tone {
    /// On this ground, which may have any colour.
    fn color(self, ground: u32) -> u32 {
        match self {
            Self::Plain | Self::Inviting => TEXT,
            Self::Quiet => mix(ground, TEXT, 0.72),
        }
    }
}

/// What is in the row above the picture.
#[derive(Debug)]
pub struct Row<'a> {
    pub icon: HICON,
    /// The row has a touch of this colour.
    pub tint: Option<u32>,
    /// What the window calls itself, or something about it.
    pub text: &'a str,
    pub tone: Tone,
    /// Where it is, if there is room for a second line.
    pub line: &'a str,
    /// So many more lie behind it.
    pub more: usize,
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

/// The colour that stands out in an icon, as strong as in any other. `None` for one that
/// has only shades of gray.
pub fn tint_of(icon: HICON) -> Option<u32> {
    const SIDE: i32 = 24;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIDE,
            biHeight: -SIDE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: a context and a bitmap of our own, freed at the end. Its pixels, which begin
    // as black, are read before that. The icon is of another window or of Windows.
    let pixels = unsafe {
        let dc = CreateCompatibleDC(None);
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let pixels = bitmap.ok().map(|bitmap| {
            let old = SelectObject(dc, bitmap.into());
            let _ = DrawIconEx(dc, 0, 0, icon, SIDE, SIDE, 0, None, DI_NORMAL);
            let _ = GdiFlush();
            let count = (SIDE * SIDE) as usize;
            let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), count).to_vec();
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap.into());
            pixels
        });
        let _ = DeleteDC(dc);
        pixels?
    };
    strongest(&pixels)
}

/// Of all hues the one that has the most of it, made as bright as any. The more a colour is
/// away from gray, the more it counts.
fn strongest(pixels: &[u32]) -> Option<u32> {
    /// Less than this in all of an icon is a trace of colour, and does not count.
    const TRACE: f32 = 0.03;
    const BRIGHT: f32 = 215.0;
    const HUES: usize = 12;
    // Of each hue the sum of its colours, and how much there is of it.
    let mut hues = [([0.0f32; 3], 0.0f32); HUES];
    for pixel in pixels {
        let rgb = [16, 8, 0].map(|shift| (pixel >> shift & 0xFF) as f32);
        let [r, g, b] = rgb;
        let (most, least) = (r.max(g).max(b), r.min(g).min(b));
        let far = most - least;
        if far <= 0.0 {
            continue;
        }
        let around = match most {
            _ if most == r => ((g - b) / far).rem_euclid(6.0),
            _ if most == g => (b - r) / far + 2.0,
            _ => (r - g) / far + 4.0,
        };
        let hue = (around * HUES as f32 / 6.0).round() as usize % HUES;
        let weight = far / 255.0;
        let (sum, all) = &mut hues[hue];
        *all += weight;
        for (sum, part) in sum.iter_mut().zip(rgb) {
            *sum += part * weight;
        }
    }
    let (sum, weight) = hues.into_iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
    let most = sum.iter().fold(0.0f32, |a, b| b.max(a));
    if weight < TRACE * pixels.len() as f32 || most <= 0.0 {
        return None;
    }
    let part = |n: usize| (sum[n] / most * BRIGHT).round() as u32;
    Some(part(0) << 16 | part(1) << 8 | part(2))
}

/// Paints all of a widget. The `row` on top is `high` pixels high, and as strong as it is
/// to be seen, both less on the way. It is `warm` when the mouse is over it.
pub fn paint(
    hwnd: HWND,
    inside: &RECT,
    high: i32,
    (strong, warm): (f32, f32),
    row: &Row<'_>,
    dpi: u32,
) {
    let back = mix(BACK, WARM, warm);
    let below = RECT {
        top: inside.top + high,
        ..*inside
    };
    // An icon at the edge stands for all of them, so it has the colour of none.
    let tint = TINT * (1.0 - row.folded);
    let label = row
        .tint
        .map_or(mix(BACK, WARM, 1.0), |rgb| mix(BACK, rgb, tint));
    let label = mix(mix(label, back, row.folded), TEXT, WARMER * warm);
    let mut about = PAINTSTRUCT::default();
    // SAFETY: a context and a bitmap of our own, which are freed at the end. The
    // row is painted there first so that nothing flickers.
    unsafe {
        let to = BeginPaint(hwnd, &mut about);
        fill(to, &below, back);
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
            fill(dc, &room, label);
            draw_row(dc, &room, label, strong, row, dpi);
            let _ = BitBlt(to, 0, 0, width(inside), high, Some(dc), 0, 0, SRCCOPY);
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
    // From a small one before the name to one in the middle of a square.
    let part = |a: i32, b: i32| a + ((b - a) as f32 * row.folded).round() as i32;
    let (size, beside) = (s(part(ICON, TAB_ICON)), s(part(ICON_AWAY, TAB_ICON_AWAY)));
    let middle = height(&room) / 2;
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
    let is_tab = row.folded > 0.5;
    let line = |(left, right): (i32, i32), top: i32, high: i32| RECT {
        left,
        top,
        right,
        bottom: top + high,
    };
    let how = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    let more = (row.more > 0).then(|| format!("+{}", row.more));
    if !is_tab {
        let behind = if more.is_some() { s(MORE) } else { 0 };
        let end = room.right - s(ICON_AWAY);
        let sides = (room.left + s(ICON_AWAY + ICON + ROOM), end - behind);
        let whole = |sides| line(sides, 0, height(&room));
        with_font(dc, s(TEXT_PX), true, || {
            let color = mix(back, row.tone.color(back), strong);
            write(dc, row.text, whole(sides), color, how);
        });
        if let Some(more) = more {
            with_font(dc, s(TEXT_PX), true, || {
                let color = mix(back, TEXT, strong);
                write(dc, &more, whole((end - behind, end)), color, how | DT_RIGHT);
            });
        }
        return;
    }
    if let Some(more) = more {
        // At the lower inner corner of the icon.
        let left = left + size - s(MORE - ROOM);
        let at = line((left, left + s(MORE)), middle + s(ROOM), s(MORE - ROOM));
        fill(dc, &at, back);
        with_font(dc, s(MORE_PX), true, || {
            write(dc, &more, at, mix(back, ACCENT, strong), how | DT_CENTER);
        });
    }
    let (icon, end) = (s(TAB_TEXT), s(ICON_AWAY * 2));
    let sides = if row.icon_right {
        (room.left + end, room.right - icon)
    } else {
        (room.left + icon, room.right - end)
    };
    if sides.1 - sides.0 < s(8) {
        return;
    }
    // A name that comes out beside the icon does so softly.
    let strong = strong * ((sides.1 - sides.0) as f32 / s(120) as f32).min(1.0);
    let half = s(18);
    with_font(dc, s(TITLE_PX), true, || {
        let color = mix(back, row.tone.color(back), strong);
        write(dc, row.text, line(sides, middle - half, half), color, how);
    });
    with_font(dc, s(LINE_PX), false, || {
        let color = mix(back, QUIET, strong);
        write(dc, row.line, line(sides, middle, half), color, how);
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
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// At this scaling a button has 34 pixels, as many as the places below count.
    const DPI: u32 = 136;

    /// As text: where the icon has its ink.
    #[test]
    fn the_icon_is_two_arrows_that_point_apart() {
        let canvas = button(Button::Back, DPI, (false, false));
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
        assert_eq!(large.size(), (36, 36));
    }

    /// A yellow folder is yellow though most of its icon is white, and a gray one has no
    /// colour, nor one with a single red dot.
    #[test]
    fn a_row_has_the_colour_of_the_icon() {
        let white = 0xFF_FFFF;
        let folder = [[white; 70].as_slice(), &[0xFF_C83D; 30]].concat();
        let rgb = strongest(&folder).unwrap();
        let [r, g, b] = [16, 8, 0].map(|shift| rgb >> shift & 0xFF);
        assert_eq!(r, 215);
        assert!((150..190).contains(&g) && b < 70, "{rgb:06X}");
        // Of several the one with the most of it, and no mixture of them.
        let many = [
            [0xE0_3020; 40].as_slice(),
            &[0x20_A040; 30],
            &[0xF0_C000; 30],
        ]
        .concat();
        let rgb = strongest(&many).unwrap();
        assert!(rgb >> 16 == 215 && rgb >> 8 & 0xFF < 60, "{rgb:06X}");
        // A dark one is as bright.
        assert_eq!(strongest(&[0x00_2050; 100]).unwrap() & 0xFF, 215);
        let dot = [[0x80_8080; 99].as_slice(), &[0xFF_0000; 1]].concat();
        for gray in [&[0x80_8080; 100][..], &[0; 100], &[white; 100], &dot] {
            assert_eq!(strongest(gray), None);
        }
    }

    #[test]
    fn the_other_one_is_a_line() {
        let canvas = button(Button::Fold, DPI, (false, false));
        let ink = |x: i32, y: i32| canvas.at(x, y) & 0xFF > 0x90;
        assert!(ink(12, 17) && ink(17, 17) && ink(22, 17));
        assert!(!ink(17, 13) && !ink(17, 21) && !ink(7, 17) && !ink(27, 17));
    }

    #[test]
    fn the_icon_is_in_the_corner_of_the_picture() {
        let picture = RECT {
            left: 0,
            top: 0,
            right: 118,
            bottom: 74,
        };
        let area = button_area(&picture, Button::Back, 96);
        assert_eq!((area.right, area.top), (113, 5));
        assert!(is_on(&area, POINT { x: 100, y: 16 }));
        assert!(!is_on(&area, POINT { x: 59, y: 37 }));
        let beside = button_area(&picture, Button::Fold, 96);
        assert_eq!((beside.right, beside.top), (area.left - 4, 5));
        assert!(beside.left > 0, "both have room");
    }
}
