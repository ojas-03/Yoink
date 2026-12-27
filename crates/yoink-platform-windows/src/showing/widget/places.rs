//! Where a widget lies and how large it is, in pixels of the screen. Only
//! arithmetic.

use windows::Win32::Foundation::{POINT, RECT};

/// At 96 dpi: how wide a widget is, how high the row with the name is, and from
/// where on an edge of the screen attracts it.
pub const WIDE: i32 = 118;
pub const ROW: i32 = 26;
pub const NEAR: i32 = 28;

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
