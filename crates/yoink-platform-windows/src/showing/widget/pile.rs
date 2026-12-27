//! Where the widgets lie: on one pile, like folders. Of each one behind the first the name
//! looks out above it. Under the mouse the pile spreads out, and if there is no room for all
//! of them the wheel goes through them. Only arithmetic.

use windows::Win32::Foundation::{POINT, RECT};
use yoink_platform::WidgetPlace;

use super::super::places::{height, scaled, width};
use super::places::{area, keep_in};

/// How far apart they lie, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Steps {
    /// On the pile, so much of each one behind the first is to be seen: the row with the
    /// name.
    pub strip: i32,
    /// The room between two that are spread out.
    pub gap: i32,
    /// So far those look out that wait at the ends then, as there is no room for them.
    pub peek: i32,
}

impl Steps {
    /// At this scaling.
    pub fn at(dpi: u32) -> Self {
        Self {
            strip: scaled(23, dpi),
            gap: scaled(6, dpi),
            peek: scaled(5, dpi),
        }
    }
}

/// So many look out behind the first one, and behind one at the end. The others lie exactly
/// behind the last of those.
pub const STRIPS: usize = 3;
const WAITING: usize = 2;

/// Where the pile lies: how far it is from the nearer side of the screen and from its
/// nearer end. So it stays in its corner whatever size it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub right: bool,
    pub x: i32,
    pub bottom: bool,
    pub y: i32,
}

/// Until somebody puts it somewhere else: at the bottom right, just above the taskbar.
impl Default for Place {
    fn default() -> Self {
        Self {
            right: true,
            x: 0,
            bottom: true,
            y: 0,
        }
    }
}

impl From<WidgetPlace> for Place {
    fn from(at: WidgetPlace) -> Self {
        let WidgetPlace {
            right,
            x,
            bottom,
            y,
        } = at;
        Self {
            right,
            x: x.max(0),
            bottom,
            y: y.max(0),
        }
    }
}

impl From<Place> for WidgetPlace {
    fn from(at: Place) -> Self {
        let Place {
            right,
            x,
            bottom,
            y,
        } = at;
        Self {
            right,
            x,
            bottom,
            y,
        }
    }
}

impl Place {
    /// The place of something that lies there.
    pub fn of(at: &RECT, screen: &RECT) -> Self {
        let right = at.left + at.right > screen.left + screen.right;
        let bottom = at.top + at.bottom > screen.top + screen.bottom;
        let x = if right {
            screen.right - at.right
        } else {
            at.left - screen.left
        };
        let y = if bottom {
            screen.bottom - at.bottom
        } else {
            at.top - screen.top
        };
        Self {
            right,
            x: x.max(0),
            bottom,
            y: y.max(0),
        }
    }

    /// What of this size lies there. All of it is on the screen.
    pub fn area(&self, size: (i32, i32), screen: &RECT) -> RECT {
        let corner = POINT {
            x: if self.right {
                screen.right - self.x - size.0
            } else {
                screen.left + self.x
            },
            y: if self.bottom {
                screen.bottom - self.y - size.1
            } else {
                screen.top + self.y
            },
        };
        area(keep_in(corner, size, screen), size)
    }
}

/// How one of them lies.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Card {
    pub at: RECT,
    /// How many lie on it.
    pub below: usize,
    /// Anything of it is to be seen.
    pub seen: bool,
}

/// The one that lies `below` so many others, the first of which is there. Up to `most` of
/// them look out, each by `step` more.
fn behind(first: &RECT, below: usize, step: i32, most: usize) -> Card {
    let by = step * below.min(most) as i32;
    Card {
        at: RECT {
            top: first.top + by,
            bottom: first.bottom + by,
            ..*first
        },
        below,
        seen: below <= most,
    }
}

/// How high all is that looks out behind the first of so many.
pub fn strips(count: usize, steps: Steps) -> i32 {
    count.saturating_sub(1).min(STRIPS) as i32 * steps.strip
}

/// All of them on the pile, the first one on top and lowest. Those behind are as large as
/// it.
pub fn closed(place: &Place, sizes: &[(i32, i32)], screen: &RECT, steps: Steps) -> Vec<Card> {
    let Some((wide, high)) = sizes.first() else {
        return Vec::new();
    };
    let above = strips(sizes.len(), steps);
    let whole = place.area((*wide, high + above), screen);
    let first = RECT {
        top: whole.top + above,
        ..whole
    };
    let all = 0..sizes.len();
    all.map(|below| behind(&first, below, -steps.strip, STRIPS))
        .collect()
}

/// All of them one above the other. The first one is the lowest, and stays where it is on the
/// pile if there is room for the others above it. If they are too many for the screen, `from`
/// is the one that begins: those before it lie behind it, and those after the last one that
/// has room behind that.
pub fn open(
    place: &Place,
    sizes: &[(i32, i32)],
    screen: &RECT,
    steps: Steps,
    from: usize,
) -> Vec<Card> {
    let on_pile = closed(place, sizes, screen, steps);
    let Some(first) = on_pile.first().map(|card| card.at) else {
        return on_pile;
    };
    let Steps { gap, peek, .. } = steps;
    let from = from.min(last_begin(sizes, screen, steps));
    let room = height(screen);
    let all = long(sizes, gap);
    // Those that lie behind the first and the last one need a little room too.
    let before = from.min(WAITING) as i32 * peek;
    let has_room = |until: &usize| {
        let after = (sizes.len() - until).min(WAITING) as i32 * peek;
        before + long(&sizes[from..*until], gap) + after <= room
    };
    let until = (from + 1..=sizes.len()).rev().find(has_room);
    let until = until.unwrap_or(from + 1);
    let mut low = if all <= room {
        first.bottom.max(screen.top + all)
    } else {
        screen.bottom - before
    };
    let one = |(_, high): &(i32, i32)| {
        let at = RECT {
            top: low - high,
            bottom: low,
            ..first
        };
        low -= high + gap;
        Card {
            at,
            below: 0,
            seen: true,
        }
    };
    let cards: Vec<Card> = sizes[from..until].iter().map(one).collect();
    let (lowest, highest) = (cards[0].at, cards[cards.len() - 1].at);
    let earlier = (1..=from).rev();
    let earlier = earlier.map(|n| behind(&lowest, n, peek, WAITING));
    let later = 1..=sizes.len() - until;
    let later = later.map(|n| behind(&highest, n, -peek, WAITING));
    earlier.chain(cards).chain(later).collect()
}

/// How long they are with the room between them.
fn long(sizes: &[(i32, i32)], gap: i32) -> i32 {
    let gaps = gap * (sizes.len() as i32 - 1).max(0);
    sizes.iter().map(|size| size.1).sum::<i32>() + gaps
}

/// The last one that can begin: from there on all of them have room.
pub fn last_begin(sizes: &[(i32, i32)], screen: &RECT, steps: Steps) -> usize {
    let fits = |from: &usize| {
        let before = (*from).min(WAITING) as i32 * steps.peek;
        before + long(&sizes[*from..], steps.gap) <= height(screen)
    };
    (0..sizes.len())
        .find(fits)
        .unwrap_or(sizes.len().max(1) - 1)
}

/// All that belongs to the pile when they lie there, with the room in between, and `around`
/// it.
pub fn whole(all: impl IntoIterator<Item = RECT>, around: i32) -> RECT {
    let all = all.into_iter().reduce(|a, b| RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    });
    all.filter(|all| width(all) > 0)
        .map_or(RECT::default(), |all| RECT {
            left: all.left - around,
            top: all.top - around,
            right: all.right + around,
            bottom: all.bottom + around,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: RECT = RECT {
        left: 100,
        top: 0,
        right: 2_020,
        bottom: 1_040,
    };
    const SIZES: [(i32, i32); 4] = [(118, 100), (118, 73), (118, 132), (118, 90)];
    const STEPS: Steps = Steps {
        strip: 23,
        gap: 6,
        peek: 5,
    };
    /// More than look out.
    const MANY: [(i32, i32); 6] = [
        (118, 100),
        (118, 73),
        (118, 132),
        (118, 90),
        (118, 80),
        (118, 120),
    ];

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn all_of(cards: &[Card], around: i32) -> RECT {
        whole(cards.iter().map(|card| card.at), around)
    }

    /// Whether they lie on each other.
    fn meets(a: &RECT, b: &RECT) -> bool {
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
    }

    fn on_screen(cards: &[Card], screen: &RECT) -> bool {
        let inside = |at: &RECT| {
            let across = at.left >= screen.left && at.right <= screen.right;
            across && at.top >= screen.top && at.bottom <= screen.bottom
        };
        cards.iter().all(|card| inside(&card.at))
    }

    #[test]
    fn it_begins_above_the_taskbar_on_the_right() {
        let at = Place::default().area(SIZES[0], &SCREEN);
        assert_eq!(at, rect(1_902, 940, 2_020, 1_040));
    }

    /// Wherever it was put, it stays there, whatever size the next one has.
    #[test]
    fn it_keeps_its_corner() {
        for (at, wanted) in [
            (rect(100, 0, 218, 100), (false, 0, false, 0)),
            (rect(100, 700, 218, 800), (false, 0, true, 240)),
            (rect(900, 0, 1_018, 100), (false, 800, false, 0)),
            (rect(1_902, 300, 2_020, 400), (true, 0, false, 300)),
            (rect(1_500, 600, 1_618, 700), (true, 402, true, 340)),
        ] {
            let place = Place::of(&at, &SCREEN);
            assert_eq!((place.right, place.x, place.bottom, place.y), wanted);
            assert_eq!(place.area((118, 100), &SCREEN), at);
            let larger = place.area((160, 140), &SCREEN);
            assert_eq!(larger.right == at.right, place.right);
            assert_eq!(larger.bottom == at.bottom, place.bottom);
        }
    }

    /// The first one is seen whole, and of three more the name looks out above it, whichever
    /// end of the screen the pile lies at. The others are not to be seen.
    #[test]
    fn on_the_pile_the_names_look_out() {
        for at in [
            rect(1_902, 940, 2_020, 1_040),
            rect(100, 0, 218, 100),
            rect(900, 0, 1_018, 100),
            rect(700, 380, 818, 480),
        ] {
            let place = Place::of(&at, &SCREEN);
            for count in 1..=MANY.len() {
                let cards = closed(&place, &MANY[..count], &SCREEN, STEPS);
                assert_eq!(cards.len(), count);
                assert!(on_screen(&cards, &SCREEN), "{cards:?}");
                let first = cards[0].at;
                assert_eq!((width(&first), height(&first)), MANY[0]);
                for (n, card) in cards.iter().enumerate() {
                    let up = n.min(STRIPS) as i32 * STEPS.strip;
                    let (top, bottom) = (first.top - up, first.bottom - up);
                    assert_eq!(card.at, rect(first.left, top, first.right, bottom));
                    assert_eq!((card.below, card.seen), (n, n <= STRIPS));
                }
                // All of it together lies in the corner.
                let whole = all_of(&cards, 0);
                assert_eq!(whole, place.area((118, height(&whole)), &SCREEN));
                assert_eq!(height(&whole), MANY[0].1 + strips(count, STEPS));
            }
        }
        assert!(closed(&Place::default(), &[], &SCREEN, STEPS).is_empty());
        assert_eq!([0, 1, 2, 9].map(|n| strips(n, STEPS)), [0, 0, 23, 69]);
        assert_eq!(Steps::at(96), STEPS);
    }

    /// Spread out none lies on another one, all are on the screen, and the first one stays
    /// where it is if there is room for the others above it.
    #[test]
    fn spread_out_all_are_seen() {
        for at in [
            rect(1_902, 940, 2_020, 1_040),
            rect(100, 0, 218, 100),
            rect(1_902, 500, 2_020, 600),
            rect(700, 420, 818, 520),
        ] {
            let place = Place::of(&at, &SCREEN);
            let on_pile = closed(&place, &SIZES, &SCREEN, STEPS);
            let cards = open(&place, &SIZES, &SCREEN, STEPS, 0);
            assert!(on_screen(&cards, &SCREEN), "{cards:?}");
            assert!(cards.iter().all(|card| card.below == 0));
            for (n, card) in cards.iter().enumerate() {
                let size = (width(&card.at), height(&card.at));
                assert_eq!(size, SIZES[n]);
                let others = cards.iter().skip(n + 1);
                assert!(others.clone().all(|other| !meets(&card.at, &other.at)));
            }
            // In the order in which they lie on the pile.
            assert!(cards.is_sorted_by(|a, b| a.at.top > b.at.top));
            assert_eq!(cards[0] == on_pile[0], at.top > 0);
        }
    }

    /// Further up there may not be room for all of them above the first one.
    #[test]
    fn it_moves_down_if_it_has_to() {
        let small = RECT {
            bottom: 460,
            ..SCREEN
        };
        let place = Place::of(&rect(100, 240, 218, 340), &small);
        assert!(place.bottom);
        let cards = open(&place, &SIZES, &small, STEPS, 0);
        assert!(on_screen(&cards, &small), "{cards:?}");
        assert!(cards.iter().all(|card| card.below == 0));
        assert_eq!(cards[3].at.top, small.top);
    }

    /// If there is no room for all, the wheel goes through them one by one. Those that
    /// wait lie at the ends.
    #[test]
    fn the_wheel_goes_through_many() {
        let small = RECT {
            bottom: 300,
            ..SCREEN
        };
        let last = last_begin(&SIZES, &small, STEPS);
        assert_eq!(last, 2);
        assert_eq!(last_begin(&SIZES, &SCREEN, STEPS), 0);
        assert_eq!(last_begin(&[], &SCREEN, STEPS), 0);
        for place in [Place::default(), Place::of(&rect(100, 0, 218, 100), &small)] {
            let mut seen = [false; 4];
            for from in 0..=last + 1 {
                let cards = open(&place, &SIZES, &small, STEPS, from);
                assert_eq!(cards.len(), 4);
                assert!(on_screen(&cards, &small), "{from}: {cards:?}");
                assert_eq!(cards[from.min(last)].below, 0);
                let whole: Vec<usize> = (0..4).filter(|n| cards[*n].below == 0).collect();
                for (n, card) in whole.iter().enumerate() {
                    seen[*card] = true;
                    let others = whole.iter().skip(n + 1);
                    let meets = |other: &usize| meets(&cards[*card].at, &cards[*other].at);
                    assert!(!others.copied().any(|other| meets(&other)));
                }
            }
            assert_eq!(seen, [true; 4]);
        }
    }

    /// Not even one has room on such a screen, and still there is one to be seen.
    #[test]
    fn a_tiny_screen_does_no_harm() {
        let tiny = RECT {
            bottom: 60,
            ..SCREEN
        };
        let cards = open(&Place::default(), &SIZES, &tiny, STEPS, 1);
        assert_eq!(cards.len(), 4);
        assert_eq!(cards.iter().filter(|card| card.below == 0).count(), 1);
        assert!(open(&Place::default(), &[], &SCREEN, STEPS, 0).is_empty());
    }

    #[test]
    fn the_room_between_them_belongs_to_it() {
        let cards = open(&Place::default(), &SIZES[..2], &SCREEN, STEPS, 0);
        let all = all_of(&cards, 8);
        assert_eq!(all, rect(1_894, 853, 2_028, 1_048));
        assert_eq!(all_of(&[], 8), RECT::default());
    }
}
