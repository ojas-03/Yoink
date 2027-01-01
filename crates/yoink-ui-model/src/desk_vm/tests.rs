#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use yoink_layout::PxRect;

use super::*;

fn device(n: u8) -> DeviceId {
    DeviceId([n; 32])
}

fn id(name: &str) -> MonitorId {
    MonitorId(name.to_owned())
}

/// An edge of PC `n`'s one screen, for links made by hand.
fn edge(n_device: DeviceId, side: Side) -> EdgeRef {
    EdgeRef {
        device: n_device,
        monitor: id("m"),
        side,
        span: Span::FULL,
    }
}

fn monitor(name: &str, left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
    Monitor {
        id: id(name),
        rect: PxRect {
            left,
            top,
            right,
            bottom,
        },
        scale_percent: 100,
        primary: left == 0 && top == 0,
    }
}

fn member(n: u8, monitors: Vec<Monitor>) -> DeskMember {
    DeskMember {
        device: device(n),
        name: format!("PC {n}"),
        online: true,
        monitors,
    }
}

/// PCs with one screen `m` of 1000 x 800 each.
fn plain(all: &[u8]) -> Vec<DeskMember> {
    let screen = || vec![monitor("m", 0, 0, 1_000, 800)];
    all.iter().map(|&n| member(n, screen())).collect()
}

/// A room hosted by PC 1, on which this is.
fn state(layout: Layout, members: Vec<DeskMember>) -> DeskState {
    DeskState {
        this_device: device(1),
        host: device(1),
        editable: true,
        layout,
        members,
    }
}

/// The PCs from left to right without a way between them, as the room has it when they
/// have only just come.
fn placing(all: &[u8]) -> Layout {
    let place = |(i, n): (usize, &u8)| {
        let x = i as f32 * 40.0;
        (device(*n), DiagramPoint { x, y: 0.0 })
    };
    Layout {
        revision: 3,
        links: Vec::new(),
        positions: all.iter().enumerate().map(place).collect(),
    }
}

/// The desk of the host with these PCs in the given order.
fn desk(members: Vec<DeskMember>) -> Desk {
    let order: Vec<u8> = members.iter().map(|m| m.device.0[0]).collect();
    let mut desk = Desk::default();
    desk.sync(&state(placing(&order), members));
    desk
}

/// What is sent now arrives in the room, and comes back from there.
fn sent(desk: &mut Desk) -> Layout {
    let change = desk.send().expect("something to send");
    assert_eq!(change.layout.revision, change.base_revision + 1);
    desk.sync(&state(change.layout.clone(), desk.members.clone()));
    assert_eq!(desk.send(), None, "nothing is sent twice");
    change.layout
}

fn row(desk: &Desk) -> Vec<u8> {
    desk.order.iter().map(|device| device.0[0]).collect()
}

/// The edges between `a` and `b`, in that order.
fn between(layout: &Layout, a: u8, b: u8) -> ((MonitorId, Side), (MonitorId, Side)) {
    let edge = |end: &EdgeRef| {
        assert_eq!(end.span, Span::FULL);
        (end.monitor.clone(), end.side)
    };
    let ends = |link: &Link| {
        [
            (link.a.device, edge(&link.a)),
            (link.b.device, edge(&link.b)),
        ]
    };
    for link in &layout.links {
        match ends(link) {
            [(x, first), (y, second)] if (x, y) == (device(a), device(b)) => {
                return (first, second);
            }
            [(x, first), (y, second)] if (x, y) == (device(b), device(a)) => {
                return (second, first);
            }
            _ => {}
        }
    }
    panic!("no way between {a} and {b}: {:?}", layout.links)
}

fn sides(layout: &Layout, a: u8, b: u8) -> (Side, Side) {
    let (first, second) = between(layout, a, b);
    (first.1, second.1)
}

const USUAL: (Side, Side) = (Side::Right, Side::Left);

/// Nobody has to save or confirm anything: neighbours are joined where they touch.
#[test]
fn neighbours_are_joined_by_themselves() {
    let mut desk = desk(plain(&[2, 1, 3]));
    assert!(desk.view().crossings.iter().all(|way| !way.active));
    let layout = sent(&mut desk);
    assert_eq!(layout.links.len(), 2);
    assert_eq!(sides(&layout, 2, 1), USUAL);
    assert_eq!(sides(&layout, 1, 3), USUAL);
    let view = desk.view();
    assert!(view.crossings.iter().all(|way| way.active));
    let about = "Between the right edge of PC 2 and the left edge of PC 1";
    assert_eq!(view.crossings[0].about, about);
}

/// The owner's desk: an external screen on the side where the others stand. However it
/// stands, the cursor leaves at its outer edge. (Up to alpha build 21 it was a strip of the
/// main screen above or below the external one, and the cursor could not leave.)
#[test]
fn the_cursor_leaves_at_the_outermost_screen() {
    for external in [
        monitor("ext", -1_920, 0, 0, 1_080),
        monitor("ext", -1_920, 200, 0, 1_400),
        monitor("ext", -2_560, 160, 0, 1_600),
        monitor("ext", -2_560, 0, 0, 1_600),
    ] {
        let host = vec![monitor("main", 0, 0, 2_560, 1_600), external];
        let mut members = plain(&[3, 2]);
        members.push(member(1, host));
        let layout = sent(&mut desk(members));
        let ext = (id("ext"), Side::Left);
        assert_eq!(between(&layout, 2, 1), ((id("m"), Side::Right), ext));
    }
    // Anywhere else it is nobody's business: the main screen's own edge is free.
    for external in [
        monitor("ext", 2_560, 0, 4_480, 1_080),
        monitor("ext", 0, -1_080, 1_920, 0),
        monitor("ext", -1_920, -1_080, 0, 0),
    ] {
        let host = vec![monitor("main", 0, 0, 2_560, 1_600), external];
        let mut members = plain(&[2]);
        members.push(member(1, host));
        let layout = sent(&mut desk(members));
        assert_eq!(between(&layout, 2, 1).1, (id("main"), Side::Left));
    }
}

/// A laptop is put into its dock and taken out of it again.
#[test]
fn a_screen_that_comes_or_goes_moves_the_way() {
    let mut desk = desk(plain(&[2, 1]));
    let mut layout = sent(&mut desk);
    assert_eq!(between(&layout, 2, 1).1, (id("m"), Side::Left));
    let mut docked = plain(&[2, 1]);
    docked[1].monitors.push(monitor("ext", -900, 0, 0, 800));
    desk.sync(&state(layout, docked));
    layout = sent(&mut desk);
    assert_eq!(between(&layout, 2, 1).1, (id("ext"), Side::Left));
    desk.sync(&state(layout, plain(&[2, 1])));
    layout = sent(&mut desk);
    assert_eq!(between(&layout, 2, 1).1, (id("m"), Side::Left));
}

/// Until it has said something about its screens there is no way to a PC, and one that it
/// had stays.
#[test]
fn a_pc_without_screens_is_left_alone() {
    let mut desk = desk(vec![plain(&[1]).remove(0), member(2, Vec::new())]);
    assert_eq!(desk.send(), None);
    assert!(desk.view().crossings.is_empty());
    desk.sync(&state(placing(&[1, 2]), plain(&[1, 2])));
    let layout = sent(&mut desk);
    let gone = vec![plain(&[1]).remove(0), member(2, Vec::new())];
    desk.sync(&state(layout.clone(), gone));
    assert_eq!(desk.send(), None);
    // Nor does it get lost when something else changes.
    let mut three = plain(&[1, 2, 3]);
    three[1].monitors.clear();
    desk.sync(&state(layout, three));
    desk.move_to(2, 0);
    assert_eq!(sides(&desk.send().unwrap().layout, 1, 2), USUAL);
}

#[test]
fn a_pc_goes_where_it_is_put() {
    for (from, to, expected) in [
        (0, 1, [2, 1, 3, 4]),
        (0, 3, [2, 3, 4, 1]),
        (3, 0, [4, 1, 2, 3]),
        (2, 1, [1, 3, 2, 4]),
        (1, 1, [1, 2, 3, 4]),
        (4, 0, [1, 2, 3, 4]),
        (0, 9, [2, 3, 4, 1]),
    ] {
        let mut desk = desk(plain(&[1, 2, 3, 4]));
        let before = sent(&mut desk);
        desk.move_to(from, to);
        assert_eq!(row(&desk), expected, "{from} to {to}");
        if expected == [1, 2, 3, 4] {
            assert_eq!(desk.send(), None);
            continue;
        }
        let layout = sent(&mut desk);
        assert_eq!(row(&desk), expected);
        assert_ne!(layout.links, before.links);
        for pair in expected.windows(2) {
            assert_eq!(sides(&layout, pair[0], pair[1]), USUAL);
        }
    }
}

/// Two PCs that stay neighbours keep the edges that were chosen for them.
#[test]
fn a_pair_keeps_its_edges_wherever_it_goes() {
    let mut desk = desk(plain(&[1, 2, 3]));
    desk.set_side(0, PairEnd::Left, Side::Top);
    desk.set_side(0, PairEnd::Right, Side::Bottom);
    let chosen = (Side::Top, Side::Bottom);
    assert_eq!(sides(&sent(&mut desk), 1, 2), chosen);
    desk.move_to(2, 0);
    let layout = sent(&mut desk);
    assert_eq!(row(&desk), [3, 1, 2]);
    assert_eq!(sides(&layout, 1, 2), chosen);
    assert_eq!(sides(&layout, 3, 1), USUAL);
    let about = "Between the upper edge of PC 1 and the lower edge of PC 2";
    assert_eq!(desk.view().crossings[1].about, about);
}

/// No edge leads to two PCs. Whoever chooses one that is in use gets it, and the other
/// neighbour gets the one that has become free.
#[test]
fn an_edge_in_use_is_exchanged() {
    let mut desk = desk(plain(&[1, 2, 3]));
    sent(&mut desk);
    // PC 2's way to PC 3 is moved to the left side, where its way to PC 1
    // already is. The way to PC 1 gives its side up and takes the one that
    // has become free — and both ends of each way keep facing one another.
    desk.set_side(1, PairEnd::Left, Side::Left);
    let layout = sent(&mut desk);
    assert_eq!(sides(&layout, 1, 2), (Side::Left, Side::Right));
    assert_eq!(sides(&layout, 2, 3), (Side::Left, Side::Right));
    // Back again, and everything is as it was.
    desk.set_side(1, PairEnd::Left, Side::Right);
    let layout = sent(&mut desk);
    assert_eq!(sides(&layout, 1, 2), USUAL);
    assert_eq!(sides(&layout, 2, 3), USUAL);
}

/// Only edges that work are offered, so there is nothing to choose wrongly.
#[test]
fn any_free_edge_can_be_chosen() {
    let two = vec![
        monitor("m", 0, 0, 1_000, 800),
        monitor("ext", 1_000, 0, 2_000, 800),
    ];
    let mut desk = desk(vec![plain(&[1]).remove(0), member(2, two)]);
    let offered = |desk: &Desk| {
        let end = desk.view().crossings.remove(0).right;
        (end.monitor, end.monitors)
    };
    assert_eq!(offered(&desk), (id("m"), Vec::new()));
    desk.set_side(0, PairEnd::Right, Side::Top);
    let both = vec![
        (id("m"), "Screen 1".to_owned()),
        (id("ext"), "Screen 2".to_owned()),
    ];
    assert_eq!(offered(&desk), (id("m"), both.clone()));
    desk.set_monitor(0, PairEnd::Right, id("ext"));
    assert_eq!(offered(&desk), (id("ext"), both));
    let layout = sent(&mut desk);
    assert_eq!(between(&layout, 1, 2).1, (id("ext"), Side::Top));
    // It is read as it was written.
    let mut other = Desk::default();
    other.sync(&state(layout, desk.members.clone()));
    assert_eq!(other.send(), None);
    assert_eq!(other.view(), desk.view());
}

/// A PC that comes back finds its place, and until then its neighbours are joined.
#[test]
fn a_pc_that_leaves_keeps_its_place() {
    let mut desk = desk(plain(&[1, 2, 3]));
    let layout = sent(&mut desk);
    desk.sync(&state(layout, plain(&[1, 3])));
    let layout = sent(&mut desk);
    assert_eq!((layout.links.len(), sides(&layout, 1, 3)), (1, USUAL));
    desk.sync(&state(layout, plain(&[1, 2, 3])));
    assert_eq!(row(&desk), [1, 2, 3]);
    let layout = sent(&mut desk);
    assert_eq!((sides(&layout, 1, 2), sides(&layout, 2, 3)), (USUAL, USUAL));
    assert_eq!(layout.links.len(), 2);
    // The last one has no neighbour on its other side: nothing changes when it goes.
    desk.sync(&state(layout.clone(), plain(&[1, 2])));
    assert_eq!(desk.send(), None);
    // There is room for five places in all, and those who are here come first.
    let mut layout = layout;
    for n in 4..=9 {
        let x = f32::from(n) * STEP;
        layout
            .positions
            .insert(device(n), DiagramPoint { x, y: 0.0 });
    }
    desk.sync(&state(layout, plain(&[1, 2, 9])));
    desk.move_to(2, 0);
    let places = desk.send().unwrap().layout.positions;
    assert_eq!(places.len(), MAX_ROOM_DEVICES);
    assert!([1, 2, 9].iter().all(|n| places.contains_key(&device(*n))));
}

/// Several changes one right after the other, and what the room said before it had them.
#[test]
fn an_old_answer_changes_nothing() {
    let mut desk = desk(plain(&[1, 2, 3]));
    let before = sent(&mut desk);
    desk.move_to(0, 2);
    let first = desk.send().unwrap();
    desk.move_to(0, 1);
    let second = desk.send().unwrap();
    assert_eq!(second.base_revision, first.layout.revision);
    for old in [before, first.layout] {
        desk.sync(&state(old, plain(&[1, 2, 3])));
        assert_eq!((row(&desk), desk.send()), (vec![3, 2, 1], None));
    }
    desk.sync(&state(second.layout, plain(&[1, 2, 3])));
    assert_eq!((row(&desk), desk.send()), (vec![3, 2, 1], None));
}

/// Somebody has come at the same moment, so the room refuses the change: it is sent again
/// on top of what is there now.
#[test]
fn a_change_that_was_too_late_is_sent_again() {
    let mut desk = desk(plain(&[1, 2]));
    let mut layout = sent(&mut desk);
    desk.move_to(0, 1);
    assert!(desk.send().is_some());
    layout.revision += 1;
    let place = DiagramPoint { x: 900.0, y: 0.0 };
    layout.positions.insert(device(3), place);
    desk.refused();
    desk.sync(&state(layout.clone(), plain(&[1, 2, 3])));
    assert_eq!(row(&desk), [2, 1, 3]);
    let again = desk.send().unwrap();
    assert_eq!(again.base_revision, layout.revision);
    assert_eq!(sides(&again.layout, 1, 3), USUAL);
    // If the room never takes it, it stays as it is there.
    let mut tries = 1;
    loop {
        desk.refused();
        desk.sync(&state(layout.clone(), plain(&[1, 2, 3])));
        if desk.send().is_none() {
            break;
        }
        tries += 1;
        assert!(tries < 20);
    }
    assert_eq!(row(&desk), [1, 2, 3]);
}

/// Whoever may not change it sees what the room has, also after having left another one
/// in which he had just changed something.
#[test]
fn others_follow_the_room() {
    let mut desk = desk(plain(&[1, 2]));
    let mut follows = state(placing(&[1, 2]), plain(&[1, 2]));
    sent(&mut desk);
    desk.move_to(0, 1);
    desk.send();
    follows.editable = false;
    follows.host = device(2);
    desk.sync(&follows);
    assert_eq!(row(&desk), [1, 2]);
    desk.move_to(0, 1);
    desk.set_side(0, PairEnd::Left, Side::Top);
    assert_eq!((row(&desk), desk.send()), (vec![1, 2], None));
    assert_eq!(desk.view().host.as_deref(), Some("PC 2"));
    follows.layout = placing(&[2, 1]);
    desk.sync(&follows);
    assert_eq!(row(&desk), [2, 1]);
}

/// It can be changed on every PC, but only one looks after what comes and goes by itself.
#[test]
fn another_pc_only_sends_what_was_done_there() {
    let mut desk = Desk::default();
    let mut there = state(placing(&[1, 2, 3]), plain(&[1, 2, 3]));
    there.host = device(2);
    desk.sync(&there);
    assert!(desk.view().editable && desk.view().host.is_none());
    assert_eq!(desk.send(), None);
    desk.move_to(2, 0);
    let change = desk.send().unwrap();
    assert_eq!(sides(&change.layout, 3, 1), USUAL);
    // The one that keeps it goes before it has answered: then the next one is asked.
    there.host = device(3);
    desk.sync(&there);
    assert_eq!(row(&desk), [3, 1, 2]);
    let base = desk.send().unwrap().base_revision;
    assert_eq!(base, there.layout.revision);
    // Refused, it is sent once more.
    desk.refused();
    there.layout.revision += 1;
    desk.sync(&there);
    assert_eq!(desk.send().unwrap().base_revision, base + 1);
    there.layout = change.layout;
    there.layout.revision = base + 2;
    desk.sync(&there);
    assert_eq!((row(&desk), desk.send()), (vec![3, 1, 2], None));
}

/// From the old editor: ways between PCs that are no neighbours go, the others keep their
/// number.
#[test]
fn ways_that_the_row_cannot_show_are_replaced() {
    let end = |n: u8, side| EdgeRef {
        device: device(n),
        monitor: id("m"),
        side,
        span: Span::FULL,
    };
    let link = |n, a, b| Link {
        id: LinkId(n),
        a,
        b,
        direction: Direction::Both,
    };
    let mut layout = placing(&[2, 1, 3]);
    layout.links = vec![
        link(9, end(3, Side::Top), end(1, Side::Bottom)),
        link(5, end(3, Side::Left), end(2, Side::Right)),
    ];
    let mut desk = Desk::default();
    desk.sync(&state(layout, plain(&[1, 2, 3])));
    assert_eq!(row(&desk), [2, 1, 3]);
    let layout = sent(&mut desk);
    assert_eq!(layout.links.len(), 2);
    assert_eq!(sides(&layout, 1, 3), (Side::Bottom, Side::Top));
    assert!(layout.links.iter().any(|link| link.id == LinkId(9)));
}

/// Screens are drawn as they stand and as large as they are to the eye.
#[test]
fn screens_to_scale() {
    let two = vec![
        monitor("m", 0, 0, 1_000, 800),
        monitor("ext", -1_000, 200, 0, 1_000),
    ];
    let mut members = vec![plain(&[1]).remove(0), member(2, two)];
    members[0].monitors[0].scale_percent = 200;
    members[0].online = false;
    let desk = desk(members);
    let [this, other] = &desk.view().pcs[..] else {
        panic!("two PCs");
    };
    assert!(this.is_self && !this.online && !other.is_self);
    assert_eq!(
        (this.size, other.size),
        ((500.0, 400.0), (2_000.0, 1_000.0))
    );
    let [main, ext] = &other.monitors[..] else {
        panic!("two screens");
    };
    assert_eq!((main.x, main.y, main.w, main.h), (0.5, 0.0, 0.5, 0.8));
    assert_eq!((ext.x, ext.y, ext.w, ext.h), (0.0, 0.2, 0.5, 0.8));
    assert_eq!((main.number, main.is_main), (1, true));
    assert_eq!((ext.number, ext.is_main), (2, false));
    assert_eq!(
        (&main.used[..], &ext.used[..]),
        (&[][..], &[Side::Left][..])
    );
    assert_eq!(this.monitors[0].used, [Side::Right]);
}

/// Two desks as in the room: the member wishes, the host takes it into the room, and
/// both hear of it. Neither may ever answer the other with what it just took over.
fn both() -> (Desk, Desk, Layout) {
    let start = placing(&[1, 2]);
    let host = {
        let mut desk = Desk::default();
        desk.sync(&state(start.clone(), plain(&[1, 2])));
        desk
    };
    let guest = {
        let mut desk = Desk::default();
        let mut there = state(start.clone(), plain(&[1, 2]));
        there.this_device = device(2);
        desk.sync(&there);
        desk
    };
    (host, guest, start)
}

/// What the room does with a wish: it becomes the layout, a step newer.
fn answer(host: &mut Desk, guest: &mut Desk, change: LayoutChange) -> Layout {
    let mut layout = change.layout;
    layout.revision = change.base_revision + 1;
    let there = state(layout.clone(), plain(&[1, 2]));
    host.sync(&there);
    let mut for_guest = state(layout.clone(), plain(&[1, 2]));
    for_guest.this_device = device(2);
    guest.sync(&for_guest);
    assert_eq!(host.send(), None, "the host answers with itself");
    assert_eq!(guest.send(), None, "the guest answers with itself");
    layout.revision = change.base_revision + 1;
    layout
}

/// What happened on the PCs: ends are chosen on one of them, fast enough that the
/// first answer is still under way when the second wish goes.
#[test]
fn fast_ends_are_not_answered_with_themselves() {
    let (mut host, mut guest, start) = both();
    // First the way there is made at all, then ends as in the test that failed.
    guest.set_side(0, PairEnd::Right, Side::Right);
    let first = guest.send().expect("the first wish");
    answer(&mut host, &mut guest, first);
    for (end, side) in [
        (PairEnd::Right, Side::Top),
        (PairEnd::Right, Side::Bottom),
        (PairEnd::Right, Side::Left),
        (PairEnd::Right, Side::Top),
        (PairEnd::Right, Side::Right),
        (PairEnd::Right, Side::Left),
    ] {
        guest.set_side(0, end, side);
        let wish = guest.send().expect("a wish");
        answer(&mut host, &mut guest, wish);
    }
    let _ = start;
}

/// What happened in the room test: the side that already is chosen is pressed once
/// more, after the answer is there. Then a change made on another PC comes in — and
/// nothing may be sent back for it.
#[test]
fn pressing_what_is_chosen_sends_nothing_ever() {
    let (mut host, mut guest, _) = both();
    // A real change on the guest is wished for and answered.
    guest.set_side(0, PairEnd::Right, Side::Top);
    let wish = guest.send().expect("the first wish");
    let layout = answer(&mut host, &mut guest, wish);
    assert_eq!(sides(&layout, 1, 2), (Side::Bottom, Side::Top));
    // The same side is pressed once more: nothing changes, nothing goes.
    guest.set_side(0, PairEnd::Right, Side::Top);
    assert_eq!(guest.send(), None, "no change, nothing to send");
    // Now the host's user chooses otherwise, and it comes in on the guest.
    host.set_side(0, PairEnd::Right, Side::Left);
    let wish = host.send().expect("the host's own");
    let mut there = state(wish.layout.clone(), plain(&[1, 2]));
    host.sync(&there);
    there.this_device = device(2);
    guest.sync(&there);
    assert_eq!(guest.send(), None, "the guest keeps what the room has");
    let crossing = guest.view().crossings.into_iter().next().expect("a way");
    assert_eq!(
        (crossing.left.side, crossing.right.side),
        (Side::Right, Side::Left)
    );
}

/// Dropping a PC where it already stands is not a change either.
#[test]
fn a_drop_where_it_stood_sends_nothing() {
    let mut desk = desk(plain(&[1, 2]));
    let _ = desk.send();
    desk.move_to(0, 0);
    assert_eq!(desk.send(), None);
}

/// Choosing a side turns the other end of the way around with it: the cursor
/// leaves one PC and arrives on the other going on in the same direction. A way
/// whose ends face the same way, or lie across one another, would lose it at
/// the far edge or hand it back at once.
#[test]
fn the_other_end_faces_it() {
    let mut desk = desk(plain(&[1, 2]));
    desk.set_side(0, PairEnd::Left, Side::Top);
    assert_eq!(sides(&sent(&mut desk), 1, 2), (Side::Top, Side::Bottom));
    desk.set_side(0, PairEnd::Right, Side::Right);
    assert_eq!(sides(&sent(&mut desk), 1, 2), (Side::Left, Side::Right));
}

/// What a room of an older version says is mended the same way on every PC as
/// it is read, so that the cursor cannot be lost any more.
#[test]
fn a_way_that_cannot_work_is_mended_as_it_is_read() {
    let mut layout = placing(&[1, 2]);
    layout.links.push(Link {
        id: LinkId(1),
        a: edge(device(1), Side::Right),
        b: edge(device(2), Side::Right),
        direction: Direction::Both,
    });
    let mut desk = Desk::default();
    desk.sync(&state(layout, plain(&[1, 2])));
    assert_eq!(sides(&sent(&mut desk), 1, 2), USUAL);
}

/// A state as PC 2 sees it, in a room that PC 1 hosts.
fn as_guest(layout: Layout, members: Vec<DeskMember>) -> DeskState {
    let mut there = state(layout, members);
    there.this_device = device(2);
    there
}

/// A guest changes the edges of its own PC only; the others are the host's to
/// change, or their owner's.
#[test]
fn only_ones_own_edges_can_be_changed() {
    let members = plain(&[1, 2, 3]);
    let mut guest = Desk::default();
    guest.sync(&as_guest(placing(&[1, 2, 3]), members.clone()));
    let sent = |guest: &mut Desk| {
        let change = guest.send().expect("something to send");
        guest.sync(&as_guest(change.layout.clone(), members.clone()));
        change.layout
    };
    // PC 2's own end of the way to PC 3 turns, and PC 3's end follows.
    guest.set_side(1, PairEnd::Left, Side::Top);
    assert_eq!(sides(&sent(&mut guest), 2, 3), (Side::Top, Side::Bottom));
    // PC 1's end of the way to PC 2 does not answer to PC 2: the choice is
    // refused before anything is marked changed at all.
    guest.set_side(0, PairEnd::Left, Side::Top);
    assert!(!guest.edited, "not its own, nothing changes");
    // And what is not its own is not its choice of screen either.
    guest.set_monitor(0, PairEnd::Left, id("m"));
    assert!(!guest.edited, "not its own, nothing changes");
    // What it is shown says why: its own end answers, the other does not.
    let way = &guest.view().crossings[0];
    assert_eq!(
        way.left.why_not.as_deref(),
        Some("Only PC 1 itself changes this edge — or the host")
    );
    assert_eq!(way.right.why_not, None);
}

/// The host can change every edge.
#[test]
fn the_host_can_change_every_edge() {
    let mut host = desk(plain(&[1, 2, 3]));
    host.set_side(0, PairEnd::Left, Side::Bottom);
    assert_eq!(sides(&sent(&mut host), 1, 2), (Side::Bottom, Side::Top));
}
