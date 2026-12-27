//! Where a widget lies and how large it is, in pixels of the screen. Only
//! arithmetic.

use windows::Win32::Foundation::{POINT, RECT};
use yoink_layout::Side;

/// At 96 dpi: how wide a widget is, how high the row with the name is, and from
/// where on an edge of the screen attracts it.
pub const WIDE: i32 = 236;
pub const ROW: i32 = 52;
pub const NEAR: i32 = 28;
/// Between two widgets.
pub const GAP: i32 = 10;
/// So many rows of them, one behind the other.
const ROWS: i32 = 4;

/// How high the picture of a window with these sides is in a widget. Very wide
/// or high ones do not fill it.
pub fn picture_height(wide: i32, (w, h): (i32, i32)) -> i32 {
    let high = i64::from(wide) * i64::from(h.max(1)) / i64::from(w.max(1));
    (high as i32).clamp(wide * 2 / 5, wide * 9 / 10)
}

/// An area of this size with its upper left corner at `at`.
pub fn area(at: POINT, (w, h): (i32, i32)) -> RECT {
    RECT {
        left: at.x,
        top: at.y,
        right: at.x + w,
        bottom: at.y + h,
    }
}

/// Jumps to an edge that is `near`. Sideways and up or down by themselves, so
/// that it finds into the corners too.
pub fn stick(at: POINT, (w, h): (i32, i32), screen: &RECT, near: i32) -> POINT {
    let to = |at: i32, from: i32, until: i32| {
        let nearer = if (at - until).abs() < (at - from).abs() {
            until
        } else {
            from
        };
        if (at - nearer).abs() <= near {
            nearer
        } else {
            at
        }
    };
    POINT {
        x: to(at.x, screen.left, screen.right - w),
        y: to(at.y, screen.top, screen.bottom - h),
    }
}

/// The nearest place at which all of it is on the screen.
pub fn keep_in(at: POINT, (w, h): (i32, i32), screen: &RECT) -> POINT {
    POINT {
        x: at.x.min(screen.right - w).max(screen.left),
        y: at.y.min(screen.bottom - h).max(screen.top),
    }
}

/// Where a widget is once it has another size or the screen has. One that lies at
/// an edge stays there.
pub fn resized(at: &RECT, size: (i32, i32), screen: &RECT) -> RECT {
    let corner = POINT {
        x: if at.right == screen.right {
            screen.right - size.0
        } else {
            at.left
        },
        y: if at.bottom == screen.bottom {
            screen.bottom - size.1
        } else {
            at.top
        },
    };
    area(keep_in(corner, size, screen), size)
}

/// Where a new one goes: to this side of the screen, beside what it comes from,
/// and on none of the others. If there is no room along the side any more, it
/// goes into the next row.
pub fn place_new(
    from: &RECT,
    size: (i32, i32),
    screen: &RECT,
    side: Side,
    (gap, others): (i32, &[RECT]),
) -> POINT {
    let (w, h) = size;
    let upright = matches!(side, Side::Left | Side::Right);
    let at = |row: i32, along: i32| {
        let (x, y) = match side {
            Side::Left => (screen.left + row * (w + gap), along),
            Side::Right => (screen.right - w - row * (w + gap), along),
            Side::Top => (along, screen.top + row * (h + gap)),
            Side::Bottom => (along, screen.bottom - h - row * (h + gap)),
        };
        POINT { x, y }
    };
    let middle = if upright {
        (from.top + from.bottom - h) / 2
    } else {
        (from.left + from.right - w) / 2
    };
    let wanted = keep_in(at(0, middle), size, screen);
    let middle = if upright { wanted.y } else { wanted.x };
    let beside = others.iter().flat_map(|other| {
        if upright {
            [other.top - gap - h, other.bottom + gap]
        } else {
            [other.left - gap - w, other.right + gap]
        }
    });
    let along: Vec<i32> = std::iter::once(middle).chain(beside).collect();
    let free = |at: &POINT| {
        let here = area(*at, size);
        keep_in(*at, size, screen) == *at && !others.iter().any(|other| meets(&here, other))
    };
    let far = |at: &POINT| (at.x - wanted.x).abs() + (at.y - wanted.y).abs();
    let in_row = |row: i32| {
        let places = along.iter().map(|along| at(row, *along)).filter(free);
        places.min_by_key(far)
    };
    (0..ROWS).find_map(in_row).unwrap_or(wanted)
}

/// Whether they lie on each other.
pub fn meets(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// On the way from one place to another, of 1.
pub fn between(from: &RECT, to: &RECT, way: f32) -> RECT {
    let at = |a: i32, b: i32| a + ((b - a) as f32 * way).round() as i32;
    RECT {
        left: at(from.left, to.left),
        top: at(from.top, to.top),
        right: at(from.right, to.right),
        bottom: at(from.bottom, to.bottom),
    }
}

/// Fast at first, and soft at the end.
pub fn softly(time: f32) -> f32 {
    1.0 - (1.0 - time.clamp(0.0, 1.0)).powi(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: RECT = RECT {
        left: 0,
        top: 0,
        right: 1_920,
        bottom: 1_040,
    };
    const SIZE: (i32, i32) = (236, 200);

    fn at(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn near_an_edge_it_sticks() {
        let stuck = |x, y| stick(at(x, y), SIZE, &SCREEN, NEAR);
        assert_eq!(stuck(500, 400), at(500, 400));
        assert_eq!(stuck(27, 400), at(0, 400));
        assert_eq!(stuck(-28, 400), at(0, 400));
        assert_eq!(stuck(29, 400), at(29, 400), "far enough away");
        assert_eq!(stuck(1_660, 400), at(1_684, 400));
        assert_eq!(stuck(1_700, 400), at(1_684, 400));
        assert_eq!(stuck(500, 820), at(500, 840));
        assert_eq!(stuck(1_670, 15), at(1_684, 0), "a corner");
    }

    /// A screen that is hardly larger than it: the nearer edge wins.
    #[test]
    fn between_two_edges_the_nearer_one_wins() {
        let narrow = RECT {
            right: 250,
            ..SCREEN
        };
        assert_eq!(stick(at(3, 500), SIZE, &narrow, NEAR).x, 0);
        assert_eq!(stick(at(12, 500), SIZE, &narrow, NEAR).x, 14);
    }

    #[test]
    fn it_never_leaves_the_screen() {
        let kept = |x, y| keep_in(at(x, y), SIZE, &SCREEN);
        assert_eq!(kept(-500, 2_000), at(0, 840));
        assert_eq!(kept(5_000, -10), at(1_684, 0));
        assert_eq!(kept(300, 300), at(300, 300));
        let left = RECT {
            left: -1_280,
            top: 200,
            right: 0,
            bottom: 920,
        };
        assert_eq!(keep_in(at(-1_400, 100), SIZE, &left), at(-1_280, 200));
        // Larger than the screen: at least its upper left part is there.
        assert_eq!(keep_in(at(50, 50), (3_000, 3_000), &SCREEN), at(0, 0));
    }

    #[test]
    fn it_stays_at_its_edge_when_it_grows() {
        let (large, small) = ((236, 260), (236, 150));
        let corner = area(at(1_684, 840), SIZE);
        assert_eq!(
            resized(&corner, large, &SCREEN),
            area(at(1_684, 780), large)
        );
        assert_eq!(
            resized(&corner, small, &SCREEN),
            area(at(1_684, 890), small)
        );
        let free = area(at(500, 300), SIZE);
        assert_eq!(resized(&free, large, &SCREEN), area(at(500, 300), large));
        // The taskbar comes up below it.
        let less = RECT {
            bottom: 1_000,
            ..SCREEN
        };
        assert_eq!(resized(&corner, SIZE, &less), area(at(1_684, 800), SIZE));
    }

    #[test]
    fn widgets_do_not_lie_on_each_other() {
        let window = area(at(400, 300), (800, 600));
        let mut all: Vec<RECT> = Vec::new();
        let new = |side, all: &[RECT]| place_new(&window, SIZE, &SCREEN, side, (GAP, all));
        let first = new(Side::Right, &all);
        assert_eq!(first, at(1_684, 500), "beside the window");
        for _ in 0..4 {
            let next = area(new(Side::Right, &all), SIZE);
            assert_eq!(next.right, SCREEN.right);
            assert!(!all.iter().any(|other| meets(&next, other)), "{all:?}");
            all.push(next);
        }
        // There is no room for a fifth one there.
        assert_eq!(new(Side::Right, &all), at(1_684 - 236 - GAP, 500));
        let full = [area(at(0, 0), (1_920, 1_040))];
        assert_eq!(new(Side::Right, &full), first, "nowhere");
        assert_eq!(new(Side::Left, &all), at(0, 500));
        let below = area(new(Side::Bottom, &[]), SIZE);
        assert_eq!((below.left, below.bottom), (682, SCREEN.bottom));
        assert_eq!(new(Side::Bottom, &[below]).x, 682 - 236 - GAP);
    }

    /// The widget of a window that lies half beyond the screen is on it.
    #[test]
    fn a_new_one_is_on_the_screen() {
        let window = area(at(-300, -200), (400, 300));
        let new = place_new(&window, SIZE, &SCREEN, Side::Left, (GAP, &[]));
        assert_eq!(new, at(0, 0));
    }

    #[test]
    fn a_picture_keeps_its_shape() {
        assert_eq!(picture_height(236, (1_600, 1_000)), 147);
        assert_eq!(picture_height(236, (3_000, 200)), 94);
        assert_eq!(picture_height(236, (300, 2_000)), 212);
        assert_eq!(picture_height(236, (0, 0)), 212, "nothing does no harm");
    }

    #[test]
    fn a_way_begins_and_ends_where_it_should() {
        let (a, b) = (area(at(0, 0), (800, 600)), area(at(1_684, 500), SIZE));
        assert_eq!(between(&a, &b, softly(0.0)), a);
        assert_eq!(between(&a, &b, softly(1.0)), b);
        assert_eq!(between(&a, &b, softly(7.0)), b);
        assert!(softly(0.5) > 0.5);
    }
}
