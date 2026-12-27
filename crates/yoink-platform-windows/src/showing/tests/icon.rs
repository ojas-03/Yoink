//! Widgets that are only icons at an edge of the screen, with the real mouse.

use windows::Win32::Foundation::RECT;
use yoink_layout::Side;
use yoink_platform::{AwayWindows as _, Return, Used};

use super::away::{area_of, button, id, new, wait_arrived, widgets, window, work_area};
use super::pull::{Button, Hand, go, point};
use super::*;
use crate::showing::unseen::is_unseen;

/// Where the button that makes an icon of a widget is, once it is to be seen.
fn fold_button() -> RECT {
    soon("the button", || button("fold", true).is_some());
    std::thread::sleep(Duration::from_millis(200));
    area_of(button("fold", true).unwrap())
}

fn middle(at: RECT) -> (i32, i32) {
    ((at.left + at.right) / 2, (at.top + at.bottom) / 2)
}

fn click(at: (i32, i32)) {
    point(at.0, at.1);
    drop(Button::down());
}

/// Waits until it has not moved for a moment.
fn still(widget: HWND) -> RECT {
    let mut last = area_of(widget);
    loop {
        std::thread::sleep(Duration::from_millis(120));
        let now = area_of(widget);
        if now == last {
            return now;
        }
        last = now;
    }
}

/// Where an icon is: which edge of the screen it touches, and how far down or along.
fn edge_of(at: RECT) -> (Side, i32) {
    let work = work_area();
    match at {
        _ if at.left <= work.left => (Side::Left, at.top),
        _ if at.right >= work.right => (Side::Right, at.top),
        _ if at.top <= work.top => (Side::Top, at.left),
        _ => panic!("not at an edge: {at:?}"),
    }
}

/// A widget that has just been made an icon, and where it was before.
fn folded(widget: HWND) -> RECT {
    let before = area_of(widget);
    let (x, y) = middle(before);
    point(x, y);
    click(middle(fold_button()));
    point(400, 700);
    soon("an icon", || {
        area_of(widget).bottom - area_of(widget).top < 100
    });
    still(widget);
    before
}

/// The button on the widget makes an icon of it, at the right edge. With the mouse over
/// that its name comes out, and a click opens the widget where it was.
#[test]
#[ignore = "opens windows"]
fn a_click_opens_it_again() {
    let _hand = Hand;
    let window = window();
    let mut away = new();
    away.leave(id(&window), "OTHER", Side::Left);
    let widget = wait_arrived(1);
    let before = folded(widget);
    let at = area_of(widget);
    assert_eq!(edge_of(at).0, Side::Right);
    let work = work_area();
    let (high, seen) = (at.bottom - at.top, work.right - at.left);
    assert_eq!(high, seen, "as wide as it is high, but for what is outside");
    let (x, y) = (work.right - high / 2, middle(at).1);
    point(x, y);
    soon("the name", || {
        let now = area_of(widget);
        now.right - now.left > 180 && now.right == at.right && now.top == at.top
    });
    point(400, 700);
    soon("only the icon", || area_of(widget) == at);
    click((x, y));
    point(400, 700);
    soon("the widget", || area_of(widget) == before);
    assert!(is_unseen(window.hwnd()));
}

/// It can be drawn along the left, the upper and the right edge, wherever the mouse goes.
/// It never leaves them, and never comes to the lower one. The next one goes to the
/// same place, and not on it.
#[test]
#[ignore = "opens windows"]
fn it_is_remembered_where_it_was() {
    let _hand = Hand;
    let windows = [window(), window()];
    let mut away = new();
    away.leave(id(&windows[0]), "OTHER", Side::Right);
    let widget = wait_arrived(1);
    folded(widget);
    let (work, high) = (work_area(), area_of(widget).bottom - area_of(widget).top);
    let mut from = (work.right - high / 2, middle(area_of(widget)).1);
    point(from.0, from.1);
    let held = Button::down();
    let mut drag = |x: i32, y: i32| {
        go(from, (x, y));
        from = (x, y);
        edge_of(still(widget))
    };
    let half = high / 2;
    assert_eq!(drag(work.right - 300, 500), (Side::Right, 500 - half));
    let (side, along) = drag(1_000, 200);
    assert!(
        side == Side::Top && (along - 1_000 + half).abs() <= 1,
        "{along}"
    );
    assert_eq!(drag(120, 400), (Side::Left, 400 - half));
    let (side, down) = drag(300, work.bottom + 40);
    assert!(side == Side::Left && down + high < work.bottom, "{down}");
    assert_eq!(drag(60, 600), (Side::Left, 600 - half));
    drop(held);
    point(900, 700);
    assert_eq!(edge_of(still(widget)), (Side::Left, 600 - half));

    away.leave(id(&windows[1]), "OTHER", Side::Right);
    soon("both", || widgets().len() == 2);
    let second = widgets().into_iter().find(|w| *w != widget).unwrap();
    still(second);
    folded(second);
    let (side, down) = edge_of(area_of(second));
    assert_eq!(side, Side::Left);
    let apart = (down - 600 + half).abs();
    assert!(apart >= high && apart < 2 * high, "{apart}");
}

/// The window comes back from there as from a widget.
#[test]
#[ignore = "opens windows"]
fn a_window_comes_home_from_an_icon() {
    let _hand = Hand;
    let window = window();
    window.show(50);
    let before = area_of(window.hwnd());
    let mut away = new();
    for how in [Return::OnTop, Return::InFront] {
        away.leave(id(&window), "OTHER", Side::Right);
        folded(wait_arrived(1));
        away.come_back(id(&window), how);
        soon("home", || !is_unseen(window.hwnd()) && widgets().is_empty());
        assert_eq!(area_of(window.hwnd()), before);
    }
}

/// Whoever uses the window from afar gets to all of it, though widgets lie above it here.
/// Only the own mouse gets to those.
#[test]
#[ignore = "opens windows"]
fn a_widget_is_not_in_the_way() {
    let _hand = Hand;
    let (work, window) = (work_area(), window());
    let (w, h) = (work.right - work.left, work.bottom - work.top);
    let flags = SWP_NOACTIVATE | SWP_NOZORDER;
    // SAFETY: our own window.
    unsafe { SetWindowPos(window.hwnd(), None, 0, 0, w, h, flags) }.unwrap();
    let mut away = new();
    away.leave(id(&window), "OTHER", Side::Right);
    let widget = wait_arrived(1);
    let (x, y) = middle(area_of(widget));
    let reached = || WinWindowCatalog.mouse_reaches(id(&window), PxPoint { x, y });
    for _ in 0..3 {
        assert!(!reached());
        away.set_used(id(&window), Used::All);
        soon("it gets there", reached);
        away.set_used(id(&window), Used::Keys);
        soon("the widget is there again", || !reached());
    }
}
