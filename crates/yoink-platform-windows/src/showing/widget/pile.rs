//! Where the widgets lie: on one pile, like papers. Under the mouse it spreads out, and if
//! there is no room for all of them the wheel goes through them. Only arithmetic.

use windows::Win32::Foundation::{POINT, RECT};
use yoink_platform::WidgetPlace;

use super::super::places::{height, width};
use super::places::{area, keep_in};

/// At 96 dpi: how far those behind the first one look out, each a little more, and the
/// room between two that are spread out.
pub const PEEK: i32 = 5;
pub const GAP: i32 = 6;
/// So many look out. The others lie exactly behind the last of them.
pub const SEEN: usize = 2;

/// Where the first one of the pile lies: how far it is from the nearer side of the screen
/// and from its nearer end. So it stays in its corner whatever size it has.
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
    /// How many lie on it, up to [`SEEN`] and one more: that one is not to be seen.
    pub below: usize,
}

fn moved(at: &RECT, x: i32, y: i32) -> RECT {
    RECT {
        left: at.left + x,
        top: at.top + y,
        right: at.right + x,
        bottom: at.bottom + y,
    }
}

/// The one that lies `below` so many others on a pile whose first one is there. It looks
/// out towards the middle of the screen, so never beyond an edge.
fn behind(first: &RECT, below: usize, (x, y): (i32, i32)) -> Card {
    let by = below.min(SEEN) as i32;
    Card {
        at: moved(first, x * by, y * by),
        below: below.min(SEEN + 1),
    }
}

/// All of them on the pile, the first one on top. Those behind are as large as it.
pub fn closed(place: &Place, sizes: &[(i32, i32)], screen: &RECT, peek: i32) -> Vec<Card> {
    let Some(first) = sizes.first().map(|size| place.area(*size, screen)) else {
        return Vec::new();
    };
    let x = if place.right { -peek } else { peek };
    let y = if place.bottom { -peek } else { peek };
    let all = 0..sizes.len();
    all.map(|below| behind(&first, below, (x, y))).collect()
}

/// All of them side by side, from the place of the pile to the middle of the screen, the
/// first one nearest to that place. If they are too many, `from` is the one that begins:
/// those before it lie behind it, and those after the last one that has room behind that.
pub fn open(
    place: &Place,
    sizes: &[(i32, i32)],
    screen: &RECT,
    (gap, peek): (i32, i32),
    from: usize,
) -> Vec<Card> {
    let from = from.min(last_begin(sizes, screen, (gap, peek)));
    let room = height(screen);
    let all = long(sizes, gap);
    // Those that lie behind the first and the last one need a little room too.
    let before = from.min(SEEN) as i32 * peek;
    let until = (from..=sizes.len())
        .rev()
        .find(|until| {
            let after = (sizes.len() - until).min(SEEN) as i32 * peek;
            before + long(&sizes[from..*until], gap) + after <= room
        })
        .unwrap_or(from)
        .max(from + 1);
    let Some(shown) = sizes.get(from..until) else {
        return Vec::new();
    };
    // How far the first one is from its end of the screen.
    let away = if all <= room {
        place.y.min(room - all)
    } else {
        before
    };
    let mut cards = Vec::new();
    let mut next = away;
    for size in shown {
        let spot = Place { y: next, ..*place };
        let at = spot.area(*size, screen);
        cards.push(Card { at, below: 0 });
        next += size.1 + gap;
    }
    let inwards = if place.bottom { -peek } else { peek };
    let (first, last) = (cards[0].at, cards[cards.len() - 1].at);
    let earlier = (1..=from).rev().map(|n| behind(&first, n, (0, -inwards)));
    let later = (1..=sizes.len() - until).map(|n| behind(&last, n, (0, inwards)));
    earlier.chain(cards).chain(later).collect()
}

/// How long they are with the room between them.
fn long(sizes: &[(i32, i32)], gap: i32) -> i32 {
    let gaps = gap * (sizes.len() as i32 - 1).max(0);
    sizes.iter().map(|size| size.1).sum::<i32>() + gaps
}

/// The last one that can begin: from there on all of them have room.
pub fn last_begin(sizes: &[(i32, i32)], screen: &RECT, (gap, peek): (i32, i32)) -> usize {
    let fits = |from: &usize| {
        let before = (*from).min(SEEN) as i32 * peek;
        before + long(&sizes[*from..], gap) <= height(screen)
    };
    (0..sizes.len())
        .find(fits)
        .unwrap_or(sizes.len().max(1) - 1)
}

/// All that belongs to the pile as it lies there, with the room in between, and `around` it.
pub fn whole(cards: &[Card], around: i32) -> RECT {
    let all = cards.iter().map(|card| card.at);
    let all = all.reduce(|a, b| RECT {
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
    const ROOM: (i32, i32) = (GAP, PEEK);

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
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

    /// The first one is seen whole, and two more look out behind it, towards the middle of
    /// the screen. A fourth one is not to be seen.
    #[test]
    fn on_the_pile_a_few_look_out() {
        for place in [
            Place::default(),
            Place::of(&rect(100, 0, 218, 100), &SCREEN),
            Place::of(&rect(900, 0, 1_018, 100), &SCREEN),
        ] {
            let cards = closed(&place, &SIZES, &SCREEN, PEEK);
            assert_eq!(cards[0].at, place.area(SIZES[0], &SCREEN));
            let below: Vec<usize> = cards.iter().map(|card| card.below).collect();
            assert_eq!(below, [0, 1, 2, 3]);
            assert_eq!(cards[3].at, cards[2].at);
            assert!(on_screen(&cards, &SCREEN));
            for (n, card) in cards[..3].iter().enumerate() {
                let by = n as i32 * PEEK;
                let x = if place.right { -by } else { by };
                let y = if place.bottom { -by } else { by };
                assert_eq!(card.at, moved(&cards[0].at, x, y));
            }
        }
        assert!(closed(&Place::default(), &[], &SCREEN, PEEK).is_empty());
    }

    /// Spread out none lies on another one, all are on the screen, and the first one stays
    /// where it is if there is room.
    #[test]
    fn spread_out_all_are_seen() {
        for at in [
            rect(1_902, 940, 2_020, 1_040),
            rect(100, 0, 218, 100),
            rect(1_902, 500, 2_020, 600),
            rect(700, 380, 818, 480),
        ] {
            let place = Place::of(&at, &SCREEN);
            let cards = open(&place, &SIZES, &SCREEN, ROOM, 0);
            assert!(on_screen(&cards, &SCREEN), "{cards:?}");
            assert!(cards.iter().all(|card| card.below == 0));
            for (n, card) in cards.iter().enumerate() {
                let size = (width(&card.at), height(&card.at));
                assert_eq!(size, SIZES[n]);
                let others = cards.iter().skip(n + 1);
                assert!(others.clone().all(|other| !meets(&card.at, &other.at)));
            }
            assert_eq!(cards[0].at, at);
            // The next ones go towards the middle.
            assert_eq!(cards[1].at.top < at.top, place.bottom);
        }
    }

    /// Near the middle there may not be room for all of them on that side.
    #[test]
    fn it_moves_up_if_it_has_to() {
        let small = RECT {
            bottom: 460,
            ..SCREEN
        };
        let place = Place::of(&rect(100, 240, 218, 340), &small);
        assert!(place.bottom);
        let cards = open(&place, &SIZES, &small, ROOM, 0);
        assert!(on_screen(&cards, &small), "{cards:?}");
        assert!(cards.iter().all(|card| card.below == 0));
    }

    /// If there is no room for all, the wheel goes through them one by one. Those that
    /// wait lie at the ends.
    #[test]
    fn the_wheel_goes_through_many() {
        let small = RECT {
            bottom: 300,
            ..SCREEN
        };
        let last = last_begin(&SIZES, &small, ROOM);
        assert_eq!(last, 2);
        assert_eq!(last_begin(&SIZES, &SCREEN, ROOM), 0);
        assert_eq!(last_begin(&[], &SCREEN, ROOM), 0);
        for place in [Place::default(), Place::of(&rect(100, 0, 218, 100), &small)] {
            let mut seen = [false; 4];
            for from in 0..=last + 1 {
                let cards = open(&place, &SIZES, &small, ROOM, from);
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
        let cards = open(&Place::default(), &SIZES, &tiny, ROOM, 1);
        assert_eq!(cards.len(), 4);
        assert_eq!(cards.iter().filter(|card| card.below == 0).count(), 1);
        assert!(open(&Place::default(), &[], &SCREEN, ROOM, 0).is_empty());
    }

    #[test]
    fn the_room_between_them_belongs_to_it() {
        let cards = open(&Place::default(), &SIZES[..2], &SCREEN, ROOM, 0);
        let all = whole(&cards, 8);
        assert_eq!(all, rect(1_894, 853, 2_028, 1_048));
        assert_eq!(whole(&[], 8), RECT::default());
    }
}
