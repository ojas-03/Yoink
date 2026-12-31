//! Where things are in a window that shows one of another PC. Only numbers.

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{WMSZ_BOTTOM, WMSZ_TOP, WMSZ_TOPLEFT, WMSZ_TOPRIGHT};

/// All sizes are for 96 dpi.
const BAR_H: i32 = 30;
const PAD: i32 = 10;
const BUTTON_PAD: i32 = 12;
const MINIMIZE_W: i32 = 40;
/// The least room for the picture.
pub const LEAST: (i32, i32) = (240, 120);

/// `size` at this scaling.
pub fn scaled(size: i32, dpi: u32) -> i32 {
    (size * dpi as i32 + 48) / 96
}

pub fn width(area: &RECT) -> i32 {
    area.right - area.left
}

pub fn height(area: &RECT) -> i32 {
    area.bottom - area.top
}

pub fn contains(area: &RECT, at: POINT) -> bool {
    (area.left..area.right).contains(&at.x) && (area.top..area.bottom).contains(&at.y)
}

/// The bar at the top of a window and what is in it.
#[derive(Debug, Clone, Copy)]
pub struct Bar {
    pub all: RECT,
    pub text: RECT,
    pub minimize: RECT,
    pub send_back: RECT,
}

impl Bar {
    /// For a window whose inside is this wide, with a label of `label` pixels
    /// on its button.
    pub fn new(wide: i32, label: i32, dpi: u32) -> Self {
        let (high, pad) = (scaled(BAR_H, dpi), scaled(PAD, dpi));
        let part = |left: i32, right: i32| RECT {
            left,
            top: 0,
            right,
            bottom: high,
        };
        let send_back = part(wide - label - 2 * scaled(BUTTON_PAD, dpi), wide);
        let minimize = part(send_back.left - scaled(MINIMIZE_W, dpi), send_back.left);
        Self {
            all: part(0, wide),
            text: part(pad, (minimize.left - pad).max(pad)),
            minimize,
            send_back,
        }
    }
}

/// `picture` with its proportions, as large as fits into the middle of `area`.
pub fn fitted((w, h): (u32, u32), area: &RECT) -> RECT {
    let (room_w, room_h) = (
        i64::from(width(area).max(1)),
        i64::from(height(area).max(1)),
    );
    let (w, h) = (i64::from(w.max(1)), i64::from(h.max(1)));
    let (fit_w, fit_h) = if room_w * h <= room_h * w {
        (room_w, ((room_w * h + w / 2) / w).max(1))
    } else {
        (((room_h * w + h / 2) / h).max(1), room_h)
    };
    let left = area.left + ((room_w - fit_w) / 2) as i32;
    let top = area.top + ((room_h - fit_h) / 2) as i32;
    RECT {
        left,
        top,
        right: left + fit_w as i32,
        bottom: top + fit_h as i32,
    }
}

/// How many times as large as it is a picture fits into the `room`.
pub fn largest((w, h): (u32, u32), room: (i32, i32)) -> f64 {
    let (w, h) = (f64::from(w.max(1)), f64::from(h.max(1)));
    (f64::from(room.0) / w).min(f64::from(room.1) / h)
}

/// `scale` times this size, in whole pixels.
pub fn times((w, h): (u32, u32), scale: f64) -> (i32, i32) {
    let side = |side: u32| ((f64::from(side) * scale).round() as i32).max(1);
    (side(w), side(h))
}

/// So much a picture may be stretched to fill its place: nobody sees that.
const STRETCH: i32 = 3;

/// Where a picture goes whose window can have any size, `scale` times as large as it is.
/// While it `waits` for one that is as large as `area` it is cut off at its edges, or
/// there is something free. If none comes, it is made to fit: a larger one always, and a
/// smaller one if it is to `fill` that.
pub fn laid(size: (u32, u32), scale: f64, area: &RECT, waits: bool, fill: bool) -> RECT {
    let (w, h) = times(size, scale);
    let off = ((width(area) - w).abs(), (height(area) - h).abs());
    let exact = off == (0, 0) || scale != 1.0 && off.0 <= STRETCH && off.1 <= STRETCH;
    let fits = w <= width(area) && h <= height(area);
    let corner = (area.left, area.top);
    let (left, top) = match (waits, fits && (scale == 1.0 || !fill)) {
        _ if exact => return *area,
        (true, _) => corner,
        (false, true) => (
            corner.0 + (width(area) - w) / 2,
            corner.1 + (height(area) - h) / 2,
        ),
        (false, false) => return fitted(size, area),
    };
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

/// How large a picture is shown: `scale` times its size, but never larger than
/// there is `room`, nor too small to use.
pub fn shown_size((w, h): (u32, u32), scale: f64, room: (i32, i32)) -> (i32, i32) {
    let scale = scale.min(largest((w, h), room));
    let (w, h) = (f64::from(w.max(1)), f64::from(h.max(1)));
    let size = |side: f64, least: i32| ((side * scale).round() as i32).max(least);
    (size(w, LEAST.0), size(h, LEAST.1))
}

/// While the user drags an edge or a corner of the window: keeps the
/// proportions of the picture. `around` is what the window has besides it.
pub fn keep_shape(window: &mut RECT, edge: u32, around: (i32, i32), (w, h): (u32, u32)) {
    let (w, h) = (i64::from(w.max(1)), i64::from(h.max(1)));
    let inner_w = i64::from((width(window) - around.0).max(1));
    let inner_h = i64::from((height(window) - around.1).max(1));
    if [WMSZ_TOP, WMSZ_BOTTOM].contains(&edge) {
        window.right = window.left + around.0 + (inner_h * w / h) as i32;
        return;
    }
    let high = around.1 + (inner_w * h / w) as i32;
    if [WMSZ_TOPLEFT, WMSZ_TOPRIGHT].contains(&edge) {
        window.top = window.bottom - high;
    } else {
        window.bottom = window.top + high;
    }
}

/// Moves `window` so that it lies within `area`, as far as it fits.
pub fn within(window: &mut RECT, area: &RECT) {
    let x = (area.right - window.right)
        .min(0)
        .max(area.left - window.left);
    let y = (area.bottom - window.bottom)
        .min(0)
        .max(area.top - window.top);
    window.left += x;
    window.right += x;
    window.top += y;
    window.bottom += y;
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        WMSZ_BOTTOMLEFT, WMSZ_BOTTOMRIGHT, WMSZ_LEFT, WMSZ_RIGHT,
    };

    use super::*;

    fn area(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_picture_keeps_its_proportions_wherever_it_is() {
        let room = area(0, 30, 800, 630);
        assert_eq!(fitted((400, 300), &room), area(0, 30, 800, 630));
        assert_eq!(fitted((800, 100), &room), area(0, 280, 800, 380));
        assert_eq!(fitted((100, 600), &room), area(350, 30, 450, 630));
        // Nothing to fit into, as while a window is minimised.
        assert_eq!(fitted((400, 300), &area(0, 30, 0, 0)), area(0, 30, 1, 31));
    }

    #[test]
    fn it_opens_pixel_for_pixel_if_there_is_room() {
        assert_eq!(shown_size((1400, 820), 1.0, (1900, 1000)), (1400, 820));
        assert_eq!(shown_size((2480, 1460), 1.0, (1900, 1000)), (1699, 1000));
        assert_eq!(shown_size((1000, 500), 0.5, (1900, 1000)), (500, 250));
        assert_eq!(shown_size((60, 20), 1.0, (1900, 1000)), LEAST);
    }

    /// From a screen with 144 dots per inch to one with 109, and back.
    #[test]
    fn what_is_scaled_fills_its_place() {
        for (there, here) in [(144.0, 109.0), (109.0, 144.0), (96.0, 96.0), (120.0, 168.0)] {
            let scale: f64 = here / there;
            for side in 200..1_500u32 {
                let place = area(0, 30, side as i32, 30 + side as i32 / 2);
                let room = (side, side / 2);
                // The other PC is asked for this, and may be off by one.
                let asked = times(room, 1.0 / scale);
                for off in [0, 1] {
                    let size = (asked.0 as u32 + off, asked.1 as u32);
                    let at = laid(size, scale, &place, false, true);
                    assert!(at == place || scale == 1.0 && off == 1, "{side}: {at:?}");
                }
            }
        }
    }

    #[test]
    fn while_it_waits_it_keeps_its_scale() {
        let place = area(5, 30, 805, 630);
        // Too large, then too small.
        for size in [(1_000, 700), (400, 200)] {
            for scale in [1.0, 0.5, 1.5] {
                let (w, h) = times(size, scale);
                let at = laid(size, scale, &place, true, true);
                assert_eq!(at, area(5, 30, 5 + w, 30 + h));
            }
        }
    }

    /// A program that does not take the size: all of it is to be seen, as large as there
    /// is room. Without another scale it stays exact if it fits.
    #[test]
    fn a_stubborn_one_is_made_to_fit() {
        let place = area(0, 30, 800, 630);
        let laid = |size, scale, fill| laid(size, scale, &place, false, fill);
        assert_eq!(laid((1_600, 1_200), 1.0, false), place);
        assert_eq!(laid((1_000, 500), 1.3, false), area(0, 130, 800, 530));
        assert_eq!(laid((200, 100), 1.3, true), area(0, 130, 800, 530));
        assert_eq!(laid((200, 100), 1.0, true), area(300, 280, 500, 380));
        assert_eq!(laid((200, 100), 1.5, false), area(250, 255, 550, 405));
    }

    #[test]
    fn dragging_an_edge_keeps_the_shape() {
        let (around, picture) = ((16, 38), (400, 200));
        let start = area(100, 100, 100 + 416, 100 + 238);
        for (edge, moved, wanted) in [
            (
                WMSZ_RIGHT,
                area(100, 100, 716, 338),
                area(100, 100, 716, 438),
            ),
            (
                WMSZ_LEFT,
                area(300, 100, 516, 338),
                area(300, 100, 516, 238),
            ),
            (
                WMSZ_BOTTOM,
                area(100, 100, 516, 438),
                area(100, 100, 716, 438),
            ),
            (WMSZ_TOP, area(100, 0, 516, 338), area(100, 0, 716, 338)),
            (
                WMSZ_BOTTOMRIGHT,
                area(100, 100, 716, 900),
                area(100, 100, 716, 438),
            ),
            (
                WMSZ_TOPLEFT,
                area(300, 50, 516, 338),
                area(300, 200, 516, 338),
            ),
            (
                WMSZ_TOPRIGHT,
                area(100, 50, 716, 338),
                area(100, 0, 716, 338),
            ),
            (
                WMSZ_BOTTOMLEFT,
                area(300, 100, 516, 400),
                area(300, 100, 516, 238),
            ),
        ] {
            let mut window = moved;
            keep_shape(&mut window, edge, around, picture);
            assert_eq!(window, wanted, "edge {edge}, from {start:?}");
        }
    }

    #[test]
    fn a_window_stays_on_the_screen() {
        let screen = area(0, 0, 1000, 700);
        for (window, wanted) in [
            (area(100, 100, 300, 300), area(100, 100, 300, 300)),
            (area(900, 600, 1100, 800), area(800, 500, 1000, 700)),
            (area(-50, -20, 150, 80), area(0, 0, 200, 100)),
            // Larger than the screen: its top left corner counts.
            (area(50, 50, 1500, 900), area(0, 0, 1450, 850)),
        ] {
            let mut moved = window;
            within(&mut moved, &screen);
            assert_eq!(moved, wanted);
        }
    }

    #[test]
    fn the_bar_has_room_for_its_buttons() {
        for dpi in [96, 144, 192] {
            let bar = Bar::new(scaled(600, dpi), scaled(60, dpi), dpi);
            assert_eq!(bar.send_back.right, bar.all.right);
            assert_eq!(bar.minimize.right, bar.send_back.left);
            assert!(bar.text.right < bar.minimize.left && width(&bar.text) > 0);
        }
        // Too narrow for a name.
        assert_eq!(width(&Bar::new(100, 60, 96).text), 0);
    }
}
