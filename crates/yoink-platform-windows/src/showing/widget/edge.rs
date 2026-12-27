//! The way that an icon takes along the edges of a screen: up the left one, along the
//! upper one and down the right one, but never to the lower one. Only arithmetic.

use windows::Win32::Foundation::{POINT, RECT};
use yoink_layout::Side;

use super::super::places::{height, width};

/// At 96 dpi: the sides of an icon.
pub const TAB: i32 = 52;
/// How much of it lies beyond the edge, so that only its inner corners are round.
pub const BEYOND: i32 = 12;
/// Between two of them, and to the lower edge.
pub const GAP: i32 = 10;

/// The way around a screen for icons of one size. A place on it is how far it is from
/// the lower end of the left edge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Way {
    pub screen: RECT,
    pub size: i32,
    pub gap: i32,
}

impl Way {
    /// How long one side of it is, and the upper edge.
    fn up(&self) -> i32 {
        (height(&self.screen) - self.size - self.gap).max(0)
    }

    fn across(&self) -> i32 {
        (width(&self.screen) - self.size).max(0)
    }

    pub fn end(&self) -> i32 {
        2 * self.up() + self.across()
    }

    /// At which edge a place is, and the upper left corner of an icon there.
    pub fn at(&self, place: i32) -> (Side, POINT) {
        let (up, across) = (self.up(), self.across());
        let place = place.clamp(0, self.end());
        let RECT { left, top, .. } = self.screen;
        if place < up {
            let y = top + up - place;
            (Side::Left, POINT { x: left, y })
        } else if place <= up + across {
            let x = left + place - up;
            (Side::Top, POINT { x, y: top })
        } else {
            let (x, y) = (left + across, top + place - up - across);
            (Side::Right, POINT { x, y })
        }
    }

    /// The place at this edge that is nearest to an icon with its middle there.
    pub fn at_edge(&self, side: Side, middle: POINT) -> i32 {
        let (up, across) = (self.up(), self.across());
        let down = (middle.y - self.size / 2 - self.screen.top).clamp(0, up);
        let along = (middle.x - self.size / 2 - self.screen.left).clamp(0, across);
        match side {
            Side::Left => up - down,
            Side::Top => up + along,
            Side::Right | Side::Bottom => up + across + down,
        }
    }

    /// The place that is nearest to an icon with its middle there. It changes to another
    /// edge only when that is clearly nearer than the one where it is `now`: in the
    /// middle of the screen it would jump to and fro otherwise.
    pub fn nearest(&self, middle: POINT, now: i32) -> i32 {
        let half = self.size / 2;
        let far = |side: Side| {
            let (_, corner) = self.at(self.at_edge(side, middle));
            let (x, y) = (corner.x + half - middle.x, corner.y + half - middle.y);
            f64::from(x).hypot(f64::from(y))
        };
        let (here, _) = self.at(now);
        let others = [Side::Left, Side::Top, Side::Right].map(|side| (side, far(side)));
        let best = others.into_iter().min_by(|a, b| a.1.total_cmp(&b.1));
        let side = match best {
            Some((side, best)) if best < far(here) * 0.8 => side,
            _ => here,
        };
        self.at_edge(side, middle)
    }

    /// The place nearest to this one that is on none of the `others`. If all of it is
    /// full, it is this one.
    pub fn free(&self, wanted: i32, others: &[i32]) -> i32 {
        let wanted = wanted.clamp(0, self.end());
        let apart = self.size + self.gap;
        let is_free = |place: &i32| {
            let (_, at) = self.at(*place);
            let clear = |other: &i32| {
                let (_, other) = self.at(*other);
                (at.x - other.x).abs().max((at.y - other.y).abs()) >= apart
            };
            others.iter().all(clear)
        };
        let far = |place: &i32| (place - wanted).abs();
        let beside = others.iter().flat_map(|other| {
            // Around a corner it is farther than along an edge.
            [apart, 2 * apart].map(|by| [other - by, other + by])
        });
        let beside = beside
            .flatten()
            .filter(|place| (0..=self.end()).contains(place));
        let all = std::iter::once(wanted).chain(beside).filter(is_free);
        all.min_by_key(far).unwrap_or(wanted)
    }

    /// An icon at this place that is `wide`, and with `beyond` pixels of it outside the
    /// screen. It grows to the inside; at the upper edge to where there is room.
    pub fn area(&self, place: i32, wide: i32, beyond: i32) -> RECT {
        let (side, at) = self.at(place);
        let (right, bottom) = (at.x + self.size, at.y + self.size);
        let (left, right, top) = match side {
            Side::Left => (at.x - beyond, at.x + wide, at.y),
            Side::Right | Side::Bottom => (right - wide, right + beyond, at.y),
            Side::Top if self.grows_right(place) => (at.x, at.x + wide, at.y - beyond),
            Side::Top => (right - wide, right, at.y - beyond),
        };
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Whether the name comes out to the right of the icon.
    pub fn grows_right(&self, place: i32) -> bool {
        let (side, at) = self.at(place);
        let middle = (self.screen.left + self.screen.right) / 2;
        side == Side::Left || side == Side::Top && at.x + self.size / 2 < middle
    }
}

/// One step of the way to another place. Along the edge it is there at once; around a
/// corner, or from one side to the other, it glides.
pub fn glide(from: f32, to: i32, passed: f32) -> f32 {
    /// Pixels in a second.
    const FASTEST: f32 = 14_000.0;
    let most = FASTEST * passed.clamp(0.004, 0.02);
    from + (to as f32 - from).clamp(-most, most)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAY: Way = Way {
        screen: RECT {
            left: 100,
            top: 0,
            right: 2_020,
            bottom: 1_040,
        },
        size: 52,
        gap: 10,
    };
    const UP: i32 = 1_040 - 52 - 10;
    const ACROSS: i32 = 1_920 - 52;

    fn at(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn the_way_along_the_edges() {
        assert_eq!(WAY.at(0), (Side::Left, at(100, UP)));
        assert_eq!(WAY.at(UP - 1), (Side::Left, at(100, 1)));
        assert_eq!(WAY.at(UP), (Side::Top, at(100, 0)));
        assert_eq!(WAY.at(UP + ACROSS), (Side::Top, at(1_968, 0)));
        assert_eq!(WAY.at(UP + ACROSS + 300), (Side::Right, at(1_968, 300)));
        assert_eq!(WAY.at(WAY.end() + 50), (Side::Right, at(1_968, UP)));
        // Without a jump anywhere: a pixel of the way is a pixel on the screen.
        for place in 0..WAY.end() {
            let ((_, a), (_, b)) = (WAY.at(place), WAY.at(place + 1));
            assert_eq!((a.x - b.x).abs() + (a.y - b.y).abs(), 1, "{place}");
        }
    }

    #[test]
    fn it_follows_the_mouse_as_far_as_the_edges_go() {
        let right = UP + ACROSS;
        assert_eq!(WAY.nearest(at(1_994, 426), right), right + 400);
        // The mouse may go anywhere: it stays at its edge, beside it.
        assert_eq!(WAY.nearest(at(1_500, 626), right + 400), right + 600);
        // Clearly nearer to the upper edge, and then to the left one.
        assert_eq!(WAY.nearest(at(1_300, 90), right + 64), UP + 1_174);
        assert_eq!(WAY.nearest(at(130, 526), UP + 40), UP - 500);
        // Where all are as far away it is undecided, so nothing changes.
        assert_eq!(WAY.nearest(at(1_050, 926), right + 500), right + 900);
        assert_eq!(WAY.nearest(at(1_070, 926), UP - 500), UP - 900);
    }

    #[test]
    fn never_at_the_lower_edge() {
        let right = UP + ACROSS;
        for x in (100..2_020).step_by(40) {
            for y in [1_000, 1_039, 1_500] {
                for now in [0, UP + 900, right + 500] {
                    let (side, corner) = WAY.at(WAY.nearest(at(x, y), now));
                    assert_ne!(side, Side::Bottom);
                    assert!(corner.y + 52 + 10 <= 1_040, "{x} {y}");
                }
            }
        }
    }

    #[test]
    fn icons_do_not_lie_on_each_other() {
        let wanted = UP + ACROSS + 300;
        let mut all = vec![];
        for _ in 0..12 {
            all.push(WAY.free(wanted, &all));
        }
        assert_eq!(all[..3], [wanted, wanted - 62, wanted + 62]);
        // Also around a corner.
        all.push(WAY.free(UP + ACROSS, &all));
        all.push(WAY.free(UP, &all));
        all.push(WAY.free(UP - 5, &all));
        for (n, a) in all.iter().enumerate() {
            for b in &all[n + 1..] {
                let ((_, a), (_, b)) = (WAY.at(*a), WAY.at(*b));
                let apart = (a.x - b.x).abs().max((a.y - b.y).abs());
                assert!(apart >= 62, "{all:?}");
            }
        }
    }

    #[test]
    fn it_grows_to_the_inside() {
        let area = |place, wide| {
            let RECT {
                left,
                top,
                right,
                bottom,
            } = WAY.area(place, wide, 12);
            (left, top, right, bottom)
        };
        assert_eq!(area(UP - 300, 52), (88, 300, 152, 352));
        assert_eq!(area(UP - 300, 236), (88, 300, 336, 352));
        let right = UP + ACROSS + 300;
        assert_eq!(area(right, 52), (1_968, 300, 2_032, 352));
        assert_eq!(area(right, 236), (1_784, 300, 2_032, 352));
        assert_eq!(area(UP + 200, 236), (300, -12, 536, 52));
        assert_eq!(area(UP + 1_800, 236), (1_716, -12, 1_952, 52));
    }

    #[test]
    fn a_long_way_takes_a_moment() {
        assert_eq!(glide(500.0, 560, 0.016), 560.0);
        let mut place = 0.0;
        let steps = (0..100).take_while(|_| {
            place = glide(place, 1_500, 0.016);
            place < 1_500.0
        });
        assert!((4..10).contains(&steps.count()));
    }
}
