//! Several widgets on one pile, with the real mouse.

use windows::Win32::Foundation::RECT;
use yoink_platform::{
    AwayEvent, AwayWindows as _, CursorPresenter as _, InputHeartbeat as _, Return, WidgetPlace,
};

use super::away::{area_of, button, id, new, wait_arrived, widgets, work_area};
use super::pull::{Button, Hand, go, point};
use super::*;
use crate::input::{WinCursorPresenter, WinInputHeartbeat};
use crate::showing::widget::WinAwayWindows;

/// Four windows that have left one after the other.
fn four() -> ([Painted; 4], WinAwayWindows) {
    let windows = [0, 1, 2, 3].map(|n| Painted::new(300 + 40 * n, 200, 400, 300 - 40 * n));
    let mut away = new();
    for (n, window) in windows.iter().enumerate() {
        window.show(60 + 40 * n as u8);
        away.leave(id(window), "OTHER");
        // Three at most look out.
        wait_arrived(3.min(n + 1));
    }
    (windows, away)
}

/// Waits until none of them moves any more. The first one on the pile is the first one.
#[track_caller]
fn still(count: usize) -> Vec<RECT> {
    let now = || -> Vec<RECT> { widgets().into_iter().map(area_of).collect() };
    for _ in 0..200 {
        if now().len() == count {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(now().len(), count, "{:?}", now());
    loop {
        let before = now();
        std::thread::sleep(Duration::from_millis(120));
        if now() == before {
            return before;
        }
    }
}

fn middle(at: &RECT) -> (i32, i32) {
    ((at.left + at.right) / 2, (at.top + at.bottom) / 2)
}

fn meet(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// Where the mouse disturbs nothing.
fn far_away() {
    point(500, 900);
}

/// They lie one behind the other at the bottom right, just above the taskbar, and only the
/// first one is seen whole.
#[test]
#[ignore = "opens windows"]
fn they_lie_on_one_pile() {
    let _hand = Hand;
    far_away();
    let (windows, mut away) = four();
    let (work, all) = (work_area(), still(3));
    assert_eq!((all[0].right, all[0].bottom), (work.right, work.bottom));
    for (n, at) in all.iter().enumerate() {
        let by = [all[0].left - at.left, all[0].top - at.top];
        assert!(by[0] == by[1] && (4 * n as i32..=9 * n as i32).contains(&by[0]));
    }
    // One from the middle goes home, and the pile closes again.
    away.come_back(id(&windows[1]), Return::OnTop);
    let rest = still(3);
    assert_eq!(rest[0], all[0]);
    away.come_back(id(&windows[3]), Return::OnTop);
    let rest = still(2);
    assert_eq!((rest[0].right, rest[0].bottom), (work.right, work.bottom));
}

/// Under the mouse all of them are seen, also while that is between two of them. Each one
/// has its own buttons.
#[test]
#[ignore = "opens windows"]
fn under_the_mouse_it_spreads_out() {
    let _hand = Hand;
    far_away();
    let (windows, mut away) = four();
    let (events, closed) = (away.events(), still(3));
    let first = middle(&closed[0]);
    go((900, 900), first);
    let open = still(4);
    assert_eq!(open[0], closed[0], "the first one stays where it is");
    for (n, a) in open.iter().enumerate() {
        assert!(!open[n + 1..].iter().any(|b| meet(a, b)), "{open:?}");
        assert!(a.top >= work_area().top && a.right == work_area().right);
    }
    // Nothing is there between two of them.
    point(first.0, open[1].bottom + 2);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(still(4), open);
    while events.try_recv().is_ok() {}
    // The third one is the second window.
    let third = middle(&open[2]);
    go((first.0, open[1].bottom + 2), third);
    soon("its button", || button("back", true).is_some());
    std::thread::sleep(Duration::from_millis(200));
    let (x, y) = middle(&area_of(button("back", true).unwrap()));
    assert!(open[2].left < x && x < open[2].right && open[2].top < y && y < open[2].bottom);
    point(x, y);
    drop(Button::down());
    soon("wanted", || {
        events.try_recv() == Ok(AwayEvent::Wanted(id(&windows[1])))
    });
    away.come_back(id(&windows[1]), Return::OnTop);
    let three = still(3);
    assert_eq!(three[..2], open[..2]);
    far_away();
    soon("together again", || {
        let at = widgets().into_iter().map(area_of);
        at.last().is_some_and(|last| meet(&last, &open[0]))
    });
    assert_eq!(still(3)[0], open[0]);
}

/// The cursor is at work for somebody from afar, and its own user still has it on the pile:
/// a picture of it is there. So the pile stays as he sees it.
#[test]
#[ignore = "opens windows"]
fn it_stays_open_while_the_cursor_is_lent() {
    let _hand = Hand;
    far_away();
    let (_windows, _away) = four();
    let (x, y) = middle(&still(3)[0]);
    go((900, 900), (x, y));
    let open = still(4);
    let mut cursor = WinCursorPresenter::new();
    let engine = WinInputHeartbeat;
    engine.beat();
    cursor.lend(Some(PxPoint { x, y })).unwrap();
    far_away();
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(75));
        engine.beat();
    }
    assert_eq!(still(4), open);
    cursor.take_back(Some(PxPoint { x: 500, y: 900 })).unwrap();
    assert_eq!(still(3)[0], open[0]);
}

/// All of them go along with the one in the hand, and stay where that was put, also for
/// those that come later.
#[test]
#[ignore = "opens windows"]
fn it_stays_where_it_was_put() {
    let _hand = Hand;
    far_away();
    let (windows, mut away) = four();
    let (work, closed) = (work_area(), still(3));
    let from = middle(&closed[0]);
    point(from.0, from.1);
    let held = Button::down();
    let to = (work.left + 70, 400);
    go(from, to);
    let there = still(3);
    assert_eq!(there[0].left, work.left);
    assert!(there[1].left > work.left, "they look out to the inside");
    drop(held);
    let wanted = WidgetPlace {
        right: false,
        x: 0,
        bottom: false,
        y: there[0].top - work.top,
    };
    let events = away.events();
    soon("said", || {
        events.try_recv() == Ok(AwayEvent::Placed(wanted))
    });
    // It does not spread out in the hand of whoever has only just put it there.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(still(3), there);
    far_away();
    assert_eq!(still(3), there);
    point(to.0, to.1);
    assert_eq!(still(4)[0], there[0]);
    far_away();
    for window in &windows {
        away.come_back(id(window), Return::OnTop);
    }
    soon("none", || widgets().is_empty());
    away.leave(id(&windows[0]), "OTHER");
    wait_arrived(1);
    let again = area_of(widgets()[0]);
    assert_eq!((again.left, again.top), (there[0].left, there[0].top));
    // The next Yoink is told where that was.
    drop(away);
    let mut away = new();
    away.put_widgets(wanted);
    away.leave(id(&windows[0]), "OTHER");
    wait_arrived(1);
    assert_eq!(area_of(widgets()[0]), again);
}

/// One icon stands for all of them, and opens the pile where somebody has put it.
#[test]
#[ignore = "opens windows"]
fn one_icon_stands_for_all() {
    let _hand = Hand;
    far_away();
    let (windows, mut away) = four();
    let (work, closed) = (work_area(), still(3));
    let first = middle(&closed[0]);
    go((900, 900), first);
    still(4);
    soon("its button", || button("fold", true).is_some());
    std::thread::sleep(Duration::from_millis(200));
    let (x, y) = middle(&area_of(button("fold", true).unwrap()));
    point(x, y);
    drop(Button::down());
    far_away();
    let icon = still(1)[0];
    assert!(icon.right >= work.right && icon.bottom - icon.top < 80);
    assert!((work.bottom - icon.bottom) < 20, "just above the taskbar");
    // A window that leaves now goes there as well.
    away.come_back(id(&windows[0]), Return::OnTop);
    away.leave(id(&windows[0]), "OTHER");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(still(1)[0], icon);
    let on_it = (work.right - 20, middle(&icon).1);
    point(on_it.0, on_it.1);
    let held = Button::down();
    go(on_it, (900, 10));
    drop(held);
    far_away();
    let icon = still(1)[0];
    assert!(icon.top <= work.top && (icon.left - 900).abs() < 60);
    let on_it = (middle(&icon).0, work.top + 20);
    point(on_it.0, on_it.1);
    drop(Button::down());
    far_away();
    let there = still(3);
    assert_eq!((there[0].top, there[0].left), (work.top, icon.left));
}
