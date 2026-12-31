//! Several widgets on one pile, with the real mouse.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_MOUSEWHEEL, WindowFromPoint};
use yoink_platform::{
    AwayEvent, AwayWindows as _, CursorPresenter as _, InputHeartbeat as _, Return, WidgetPlace,
};

use super::away::{area_of, button, id, new, of_kind, wait_arrived, widgets, work_area};
use super::pull::{Button, Hand, go, point};
use super::*;
use crate::input::{WinCursorPresenter, WinInputHeartbeat};
use crate::showing::unseen::is_unseen;
use crate::showing::widget::WinAwayWindows;

/// Four windows that have left one after the other.
fn four() -> ([Painted; 4], WinAwayWindows) {
    let windows = [0, 1, 2, 3].map(|n| Painted::new(300 + 40 * n, 200, 400, 300 - 40 * n));
    let mut away = new();
    for (n, window) in windows.iter().enumerate() {
        window.show(60 + 40 * n as u8);
        away.leave(id(window), "OTHER");
        wait_arrived(n + 1);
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

/// Waits until they are spread out, and rest.
#[track_caller]
fn opened(closed: &[RECT]) -> Vec<RECT> {
    let apart = || {
        let now: Vec<RECT> = widgets().into_iter().map(area_of).collect();
        now.len() == closed.len() && !meet(&now[0], &now[1])
    };
    soon("spread out", apart);
    still(closed.len())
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

/// They lie one behind the other at the bottom right, just above the taskbar. The first one
/// is seen whole, and of the others the row with the name, each above the one before it.
#[test]
#[ignore = "opens windows"]
fn they_lie_on_one_pile() {
    let _hand = Hand;
    far_away();
    let (windows, mut away) = four();
    let (work, all) = (work_area(), still(4));
    assert_eq!((all[0].right, all[0].bottom), (work.right, work.bottom));
    let step = all[0].top - all[1].top;
    assert!((20..50).contains(&step), "{step}");
    for (n, at) in all.iter().enumerate() {
        let up = n as i32 * step;
        assert_eq!((at.left, at.top), (all[0].left, all[0].top - up));
    }
    // No more than that look out.
    let more = [(), ()].map(|()| Painted::new(300, 200, 400, 300));
    for window in &more {
        away.leave(id(window), "OTHER");
    }
    soon("away", || {
        more.iter().all(|window| is_unseen(window.hwnd()))
    });
    let now = still(4);
    assert_eq!(now[0].bottom, work.bottom);
    let even = |pair: &[RECT]| pair[0].top - pair[1].top == step;
    assert!(now.windows(2).all(even), "{now:?}");
    for window in &more {
        away.come_back(id(window), Return::OnTop);
    }
    // One from the middle goes home, and the pile closes again.
    soon("home", || {
        !more.iter().any(|window| is_unseen(window.hwnd()))
    });
    assert_eq!(still(4), all);
    away.come_back(id(&windows[1]), Return::OnTop);
    let rest = still(3);
    assert_eq!(rest[..3], all[..3]);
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
    let (events, closed) = (away.events(), still(4));
    let first = middle(&closed[0]);
    go((900, 900), first);
    let open = opened(&closed);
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
    let closed = still(4);
    let (x, y) = middle(&closed[0]);
    go((900, 900), (x, y));
    let open = opened(&closed);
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
    soon("together again", || {
        widgets()
            .into_iter()
            .map(area_of)
            .eq(closed.iter().copied())
    });
}

/// All of them go along with the one in the hand, and stay where that was put, also for
/// those that come later.
#[test]
#[ignore = "opens windows"]
fn it_stays_where_it_was_put() {
    let _hand = Hand;
    far_away();
    let (windows, mut away) = four();
    let (work, closed) = (work_area(), still(4));
    let from = middle(&closed[0]);
    point(from.0, from.1);
    let held = Button::down();
    // To the upper edge: all of them stay on the screen.
    go(from, (900, work.top + 20));
    assert_eq!(still(4)[3].top, work.top);
    // Low enough for all of them to fit above each other there.
    let high = closed[0].bottom - closed[0].top;
    let to = (work.left + 70, work.top + 5 * high);
    go((900, work.top + 20), to);
    let there = still(4);
    assert!(there.iter().all(|at| at.left == work.left));
    drop(held);
    let wanted = WidgetPlace {
        right: false,
        x: 0,
        bottom: false,
        y: there[3].top - work.top,
    };
    let events = away.events();
    soon("said", || {
        events.try_recv() == Ok(AwayEvent::Placed(wanted))
    });
    // It does not spread out in the hand of whoever has only just put it there.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(still(4), there);
    far_away();
    assert_eq!(still(4), there);
    point(to.0, to.1);
    assert_eq!(opened(&there)[0], there[0]);
    far_away();
    for window in &windows {
        away.come_back(id(window), Return::OnTop);
    }
    soon("none", || widgets().is_empty());
    away.leave(id(&windows[0]), "OTHER");
    wait_arrived(1);
    let again = area_of(widgets()[0]);
    assert_eq!((again.left, again.top), (there[3].left, there[3].top));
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
    let (work, closed) = (work_area(), still(4));
    let first = middle(&closed[0]);
    go((900, 900), first);
    opened(&closed);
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
    let there = still(4);
    assert_eq!((there[3].top, there[3].left), (work.top, icon.left));
}

/// There are more than the screen has room for. The wheel goes through them, and at the end
/// each one was to be seen whole: none of those that wait lies on it.
#[test]
#[ignore = "opens windows"]
fn the_wheel_goes_through_all_of_them() {
    let _hand = Hand;
    far_away();
    let windows: Vec<Painted> = (0..11).map(|_| Painted::new(300, 200, 400, 300)).collect();
    let mut away = new();
    let all = || of_kind("Yoink.Widget", false);
    let mut cards: Vec<HWND> = Vec::new();
    for window in &windows {
        away.leave(id(window), "OTHER");
        soon("one more", || all().len() > cards.len());
        cards.extend(all().into_iter().find(|hwnd| !cards.contains(hwnd)));
    }
    soon("away", || windows.iter().all(|w| is_unseen(w.hwnd())));
    let on = middle(&still(4)[0]);
    go((900, 900), on);
    soon("spread out", || widgets().len() > 6);
    let mut whole = Vec::new();
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(350));
        let on_top = |hwnd: &HWND| {
            let (x, y) = middle(&area_of(*hwnd));
            // SAFETY: a plain query.
            unsafe { WindowFromPoint(POINT { x, y }) == *hwnd }
        };
        let seen: Vec<HWND> = widgets().into_iter().filter(on_top).collect();
        assert!(seen.len() >= 6, "{}", seen.len());
        for (n, a) in seen.iter().enumerate() {
            let alone = |b: &HWND| !meet(&area_of(*a), &area_of(*b));
            assert!(seen[n + 1..].iter().all(alone));
        }
        // One after the other, as they have left.
        let place = |hwnd: &HWND| cards.iter().position(|card| card == hwnd);
        let mut places: Vec<usize> = seen.iter().filter_map(place).collect();
        places.sort_unstable();
        assert!(
            places.windows(2).all(|two| two[1] == two[0] + 1),
            "{places:?}"
        );
        whole.extend(places);
        let (up, at) = (WPARAM(120 << 16), LPARAM(((on.1 << 16) | on.0) as isize));
        // SAFETY: a message without pointers, to a window that is there.
        unsafe { SendMessageW(widgets()[0], WM_MOUSEWHEEL, Some(up), Some(at)) };
    }
    whole.sort_unstable();
    whole.dedup();
    assert_eq!(whole.len(), windows.len());
}

/// The icon is where the pile was: at its upper end in the upper half of the screen, however
/// many look out there.
#[test]
#[ignore = "opens windows"]
fn the_icon_is_where_the_pile_was() {
    let _hand = Hand;
    far_away();
    let (_windows, _away) = four();
    let (work, closed) = (work_area(), still(4));
    let from = middle(&closed[0]);
    point(from.0, from.1);
    let held = Button::down();
    let to = (work.left + 70, 300);
    go(from, to);
    let there = still(4);
    drop(held);
    assert!(there[3].top > work.top + 60 && there[0].bottom < work.bottom / 2 + 100);
    far_away();
    point(to.0, to.1);
    opened(&there);
    soon("its button", || button("fold", true).is_some());
    std::thread::sleep(Duration::from_millis(200));
    let (x, y) = middle(&area_of(button("fold", true).unwrap()));
    point(x, y);
    drop(Button::down());
    far_away();
    let icon = still(1)[0];
    assert!((icon.top - there[3].top).abs() <= 2, "{icon:?} {there:?}");
}
