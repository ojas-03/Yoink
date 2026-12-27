//! Windows in the hand: real ones, moved by Windows itself with a real button.

use windows::Win32::Foundation::RECT;
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, HWND_NOTOPMOST, IsZoomed, SW_SHOWMAXIMIZED, SWP_FRAMECHANGED, SetCursorPos,
    ShowWindowAsync, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use yoink_layout::Side;
use yoink_platform::{AwayEvent, AwayWindows as _, Return, Used};

use super::away::{area_of, id, new, wait_arrived, widgets, work_area};
use super::*;
use crate::input::left_button;
use crate::showing::unseen::is_unseen;
use crate::showing::{hold, reach};

/// A window with a title bar, as programs have them, and with the keyboard.
fn framed(x: i32, y: i32, width: i32, height: i32) -> Painted {
    // SAFETY: a plain setting, as in `each`.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let window = Painted::new(x, y, width, height);
    let style = (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize;
    // SAFETY: our own window.
    unsafe {
        SetWindowLongPtrW(window.hwnd(), GWL_EXSTYLE, 0);
        SetWindowLongPtrW(window.hwnd(), GWL_STYLE, style);
        let flags = SWP_NOACTIVATE | SWP_FRAMECHANGED;
        SetWindowPos(
            window.hwnd(),
            Some(HWND_NOTOPMOST),
            x,
            y,
            width,
            height,
            flags,
        )
        .unwrap();
    }
    window.show(120);
    reach::raise(window.hwnd());
    soon("in front", || reach::keys_reach(window.hwnd()));
    window
}

/// The tests after this one do not expect the cursor in their windows.
pub struct Hand;

impl Drop for Hand {
    fn drop(&mut self) {
        point(2, 2);
    }
}

pub fn point(x: i32, y: i32) {
    // SAFETY: a plain call.
    unsafe { SetCursorPos(x, y) }.unwrap();
    std::thread::sleep(Duration::from_millis(15));
}

/// The hand goes there, in some steps.
pub fn go(from: (i32, i32), to: (i32, i32)) {
    for step in 1..=8 {
        let part = |a: i32, b: i32| a + (b - a) * step / 8;
        point(part(from.0, to.0), part(from.1, to.1));
    }
}

/// The button is released at the end, whatever happens.
pub struct Button;

impl Button {
    pub fn down() -> Self {
        left_button(true).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        Self
    }
}

impl Drop for Button {
    fn drop(&mut self) {
        let _ = left_button(false);
        std::thread::sleep(Duration::from_millis(60));
    }
}

/// The middle of the title bar.
fn bar_of(hwnd: HWND) -> (i32, i32) {
    let whole = area_of(hwnd);
    let (x, y) = hold::title_bar(hwnd, 500).unwrap();
    (whole.left + x, whole.top + y)
}

fn holds(hwnd: HWND, x: i32, y: i32) -> bool {
    let at = area_of(hwnd);
    (at.left..at.right).contains(&x) && (at.top..at.top + 60).contains(&y)
}

#[track_caller]
fn wait_inside(hwnd: HWND) {
    let screen = work_area();
    let is_inside = || {
        let at = frame(hwnd).unwrap();
        at.left >= screen.left
            && at.top >= screen.top
            && at.right <= screen.right
            && at.bottom <= screen.bottom
    };
    soon("all of it on the screen", is_inside);
    std::thread::sleep(Duration::from_millis(60));
    assert!(is_inside(), "and it stays there");
}

#[track_caller]
fn heard(events: &async_channel::Receiver<AwayEvent>, wanted: AwayEvent) {
    soon("the event", || events.try_recv() == Ok(wanted));
}

/// Windows says which window is moved and where it is held, and Escape ends it as if
/// nothing had been. A window that is made larger is not moved.
#[test]
#[ignore = "opens windows"]
fn a_moved_window_goes_back() {
    let _hand = Hand;
    let window = framed(300, 200, 600, 400);
    let (hwnd, before) = (window.hwnd(), area_of(window.hwnd()));
    let (x, y) = bar_of(hwnd);
    point(x, y);
    assert_eq!(hold::moved(0), None);
    let button = Button::down();
    go((x, y), (x + 400, y + 300));
    soon("moves", || area_of(hwnd).left > before.left + 300);
    let (moved, grip) = hold::moved(0).unwrap();
    assert_eq!(moved, hwnd);
    assert!((470..530).contains(&grip), "{grip}");
    hold::stop_moving(0);
    soon("back", || {
        !hold::is_in_loop(hwnd) && area_of(hwnd) == before
    });
    // The hand goes on with the button down, and nothing moves.
    go((x + 400, y + 300), (x + 200, y + 200));
    assert_eq!(area_of(hwnd), before);
    drop(button);

    let edge = frame(hwnd).unwrap();
    point(edge.right + 2, edge.top + 200);
    let button = Button::down();
    go(
        (edge.right + 2, edge.top + 200),
        (edge.right + 90, edge.top + 200),
    );
    soon("larger", || area_of(hwnd).right > before.right + 40);
    assert!(hold::is_in_loop(hwnd));
    assert_eq!(hold::moved(0), None);
    drop(button);
}

/// The window of another PC comes under the cursor by its bar, moves with it, and lies
/// on the screen with all of it once it is let go of.
#[test]
#[ignore = "opens windows"]
fn a_picture_comes_into_the_hand() {
    let _hand = Hand;
    let seen = Seen::new("In the hand");
    let screen = work_area();
    let (x, y) = (700, 400);
    point(x, y);
    seen.shown.take_in_hand((800, 500), 250);
    let events = seen.stage.events();
    soon("comes", || {
        events.try_recv() == Ok(ShownEvent::InHand(ShownId(7)))
    });
    // It follows the cursor already.
    let hwnd = seen.wait();
    for (x, y) in [(900, 600), (x, y)] {
        point(x, y);
        soon("at hand", || seen.stage.is_at_hand(ShownId(7)));
        assert!(holds(hwnd, x, y));
    }
    let button = Button::down();
    let first = area_of(hwnd);
    assert!(holds(hwnd, x, y), "{first:?}");
    go((x, y), (x + 200, y + 100));
    soon("follows", || {
        let now = area_of(hwnd);
        (now.left - first.left - 200).abs() < 5 && (now.top - first.top - 100).abs() < 5
    });
    assert_eq!(
        seen.stage.moved().map(|m| m.window),
        Some(ShownId(7)),
        "it can be pulled on"
    );
    // The first picture comes meanwhile.
    let picture = fields(800, 500, 0);
    seen.shown.paint(&picture, &all_of(&picture));
    std::thread::sleep(Duration::from_millis(100));
    let (now, wide) = (area_of(hwnd), first.right - first.left);
    assert!((now.left - first.left - 200).abs() < 5 && now.right - now.left == wide);
    let corner = (screen.right - 20, screen.bottom - 200);
    go((x + 200, y + 100), corner);
    drop(button);
    wait_inside(hwnd);
    assert!(
        area_of(hwnd).left > screen.right - 900,
        "but not further in"
    );
}

/// Now and then Windows loses the press on its way. Then the window follows the hand all
/// the same, until that lets go. Here the button is down somewhere else.
#[test]
#[ignore = "opens windows"]
fn a_lost_press_does_no_harm() {
    let _hand = Hand;
    let window = framed(300, 200, 600, 400);
    let hwnd = window.hwnd();
    let mut away = new();
    away.leave(id(&window), "OTHER", Side::Right);
    wait_arrived(1);
    let seen = Seen::new("Lost");
    let screen = work_area();
    let follows = |hwnd: HWND, from: (i32, i32), to: (i32, i32)| {
        soon("comes", || holds(hwnd, from.0, from.1));
        std::thread::sleep(Duration::from_millis(40));
        go(from, to);
        soon("follows", || holds(hwnd, to.0, to.1));
        // Longer than a window waits for a press.
        std::thread::sleep(Duration::from_millis(1_100));
        assert!(holds(hwnd, to.0, to.1));
    };
    let (from, to) = ((900, 700), (screen.right - 20, 400));
    point(from.0, from.1);
    let button = Button::down();
    seen.shown.take_in_hand((800, 500), 250);
    let pane = seen.wait();
    follows(pane, from, to);
    drop(button);
    wait_inside(pane);
    let lies = area_of(pane);
    go(to, from);
    assert_eq!(area_of(pane), lies);
    drop(seen);

    let button = Button::down();
    away.come_back(id(&window), Return::InHand(300));
    follows(hwnd, from, to);
    drop(button);
    wait_inside(hwnd);
    let lies = area_of(hwnd);
    go(to, from);
    assert_eq!(area_of(hwnd), lies);
}

/// Thrown: the button is up again as soon as it was pressed. All of it still comes
/// onto the screen.
#[test]
#[ignore = "opens windows"]
fn a_thrown_picture_lies_on_the_screen() {
    let _hand = Hand;
    let seen = Seen::new("Thrown");
    let events = seen.stage.events();
    let screen = work_area();
    let (x, y) = (screen.right - 60, screen.bottom - 200);
    point(x, y);
    seen.shown.take_in_hand((800, 500), 250);
    soon("comes", || {
        events.try_recv() == Ok(ShownEvent::InHand(ShownId(7)))
    });
    let hwnd = seen.wait();
    soon("at hand", || seen.stage.is_at_hand(ShownId(7)));
    left_button(true).unwrap();
    left_button(false).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    wait_inside(hwnd);
    assert_eq!(seen.stage.moved(), None);
}

/// Let go of before it is there, it lies where that was.
#[test]
#[ignore = "opens windows"]
fn a_picture_lies_where_it_was_let_go() {
    let _hand = Hand;
    let seen = Seen::new("Let go");
    point(200, 200);
    let at = PxPoint { x: 900, y: 500 };
    seen.shown.put_down((800, 500), 250, at);
    let hwnd = seen.wait();
    assert!(holds(hwnd, at.x, at.y));
    wait_inside(hwnd);
    let picture = fields(800, 500, 0);
    seen.shown.paint(&picture, &all_of(&picture));
    std::thread::sleep(Duration::from_millis(150));
    assert!(holds(hwnd, at.x, at.y), "it stays there");
    assert_eq!(seen.stage.moved(), None);
}

/// A window of this PC comes home in the hand.
#[test]
#[ignore = "opens windows"]
fn a_window_comes_home_in_the_hand() {
    let _hand = Hand;
    let window = framed(300, 200, 600, 400);
    let hwnd = window.hwnd();
    let mut away = new();
    let events = away.events();
    away.leave(id(&window), "OTHER", Side::Right);
    heard(&events, AwayEvent::Left(id(&window)));
    wait_arrived(1);
    assert!(is_unseen(hwnd));
    let (x, y) = (1_000, 600);
    point(x, y);
    away.come_back(id(&window), Return::InHand(300));
    heard(&events, AwayEvent::InHand(id(&window)));
    soon("at hand", || away.is_at_hand(id(&window)));
    let button = Button::down();
    assert!(!is_unseen(hwnd) && holds(hwnd, x, y));
    let first = area_of(hwnd);
    go((x, y), (x + 150, y - 200));
    soon("follows", || {
        (area_of(hwnd).left - first.left - 150).abs() < 5
    });
    go((x + 150, y - 200), (5, 300));
    drop(button);
    wait_inside(hwnd);
    soon("no widget", || widgets().is_empty());
}

/// Let go of before it was in the hand, it stays there and follows nobody.
#[test]
#[ignore = "opens windows"]
fn a_window_that_was_let_go_of_stays() {
    let _hand = Hand;
    let window = framed(300, 200, 600, 400);
    let hwnd = window.hwnd();
    let mut away = new();
    let events = away.events();
    away.leave(id(&window), "OTHER", Side::Right);
    wait_arrived(1);
    point(1_000, 600);
    away.come_back(id(&window), Return::InHand(300));
    away.let_go(id(&window));
    soon("here", || {
        events.try_recv() == Ok(AwayEvent::InHand(id(&window)))
    });
    std::thread::sleep(Duration::from_millis(60));
    let first = area_of(hwnd);
    go((1_000, 600), (300, 300));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(area_of(hwnd), first);
    assert!(!is_unseen(hwnd) && first.left > 700);
}

/// Whatever has moved it meanwhile, a window that is sent back lies where it was. One
/// that lay half beyond the screen lies on it.
#[test]
#[ignore = "opens windows"]
fn sent_back_it_is_where_it_was() {
    let _hand = Hand;
    let screen = work_area();
    let mut away = new();
    for (x, y) in [(300, 200), (screen.right - 300, screen.bottom - 150)] {
        let window = framed(x, y, 600, 400);
        let (hwnd, before) = (window.hwnd(), area_of(window.hwnd()));
        away.leave(id(&window), "OTHER", Side::Right);
        wait_arrived(1);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        // SAFETY: our own window.
        unsafe { SetWindowPos(hwnd, None, 1_300, 800, 700, 500, flags) }.unwrap();
        away.come_back(id(&window), Return::OnTop);
        soon("here", || !is_unseen(hwnd) && widgets().is_empty());
        if x == 300 {
            assert_eq!(area_of(hwnd), before);
        } else {
            wait_inside(hwnd);
            let now = area_of(hwnd);
            assert_eq!((now.right - now.left, now.bottom - now.top), (600, 400));
        }
    }
}

/// Pulled off the whole screen it is as large in the hand as Windows makes it, and
/// also over there. When it comes back it fills the screen again.
#[test]
#[ignore = "opens windows"]
fn it_fills_the_screen_again() {
    let _hand = Hand;
    let window = framed(300, 200, 600, 400);
    let hwnd = window.hwnd();
    // SAFETY: our own window.
    let zoomed = || unsafe { IsZoomed(hwnd) }.as_bool();
    // SAFETY: as above.
    let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWMAXIMIZED) };
    soon("large", zoomed);
    let before = area_of(hwnd);
    let mut away = new();
    let events = away.events();
    let (x, y) = bar_of(hwnd);
    point(x, y);
    let button = Button::down();
    go((x, y), (x + 300, y + 200));
    soon("smaller", || !zoomed());
    let pulled = area_of(hwnd);
    away.leave(id(&window), "OTHER", Side::Right);
    heard(&events, AwayEvent::Left(id(&window)));
    assert!(is_unseen(hwnd));
    // Windows may have ended the moving already, as the keyboard has gone on.
    hold::stop_moving(0);
    drop(button);
    let size = |at: RECT| (at.right - at.left, at.bottom - at.top);
    soon("as large as in the hand", || {
        !zoomed() && size(area_of(hwnd)) == size(pulled)
    });
    wait_arrived(1);
    away.come_back(id(&window), Return::OnTop);
    soon("here", || !is_unseen(hwnd) && widgets().is_empty());
    assert!(zoomed());
    assert_eq!(area_of(hwnd), before);
}

/// While it is used from afar its own title bar can be taken. That is told, and a
/// simple click on it is nothing special.
#[test]
#[ignore = "opens windows"]
fn its_own_bar_is_told() {
    let _hand = Hand;
    let window = framed(300, 200, 600, 400);
    let (hwnd, before) = (window.hwnd(), area_of(window.hwnd()));
    let mut away = new();
    let events = away.events();
    away.leave(id(&window), "OTHER", Side::Right);
    wait_arrived(1);
    away.set_used(id(&window), Used::All);
    reach::raise(hwnd);
    let (x, y) = bar_of(hwnd);
    point(x, y);
    soon("the mouse gets there", || {
        reach::mouse_reaches(hwnd, PxPoint { x, y })
    });
    let taken = || {
        let mut all = std::iter::from_fn(|| events.try_recv().ok());
        all.any(|event| event == AwayEvent::Moved(id(&window)))
    };
    drop(Button::down());
    println!("a simple click counts as moving: {}", taken());
    assert_eq!(area_of(hwnd), before);
    // Two of them right after each other would mean something else.
    std::thread::sleep(Duration::from_millis(700));
    let button = Button::down();
    go((x, y), (x + 100, y + 60));
    soon("told", taken);
    hold::stop_moving(0);
    soon("as before", || area_of(hwnd) == before);
    drop(button);
    away.set_used(id(&window), Used::No);
    away.come_back(id(&window), Return::InFront);
    soon("here", || !is_unseen(hwnd));
}
