//! Windows that go on from the PC that shows them to a third one. The PC in between has
//! no part in them any more.

use yoink_platform::{InputEvent, InputInjector as _, Return, ShownId, WindowId};

use super::drag::{UP, buttons, cross_to, feel, move_by, press, release};
use super::windows::{allow_windows, look, only, open, show, troubles, wait_gone, wait_shown};
use super::*;
use crate::contract::WindowTrouble;

/// The right edge of `b`'s screen, the left one of `c`'s.
const NEXT: i32 = 3_840;
const SIZE: (u32, u32) = (300, 200);

/// Three PCs in a row, and a window of the first one that the second one shows.
fn on_the_next() -> ([Device; 3], WindowId, ShownId) {
    let (a, b, c) = three_in_a_row();
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    let id = wait_shown(&b, &look(0)).id;
    wait_for(|| a.input().away.gone().pop());
    ([a, b, c], window, id)
}

/// The mouse of `whose` takes the window on `b` by its bar.
fn take([a, b, c]: &[Device; 3], whose: usize, id: ShownId) {
    match whose {
        0 => cross_to(a, b),
        1 => feel(b, InputEvent::MouseMove { x: 3_000, y: 500 }),
        _ => {
            feel(c, InputEvent::MouseMove { x: NEXT, y: 500 });
            move_by(c, -60);
            c.wait(|s| s.control == ControlState::Controlling(b.id()));
            b.wait(|s| s.control == ControlState::ControlledBy(c.id()));
        }
    }
    press([a, b, c][whose]);
    if whose != 1 {
        wait_for(|| holds(b).then_some(()));
    }
    b.input().stage.drag(id, 250);
}

/// It moves on over the edge to `c`.
fn go_on([a, b, c]: &[Device; 3], whose: usize) {
    match whose {
        0 => {
            move_by(a, 1_900);
            move_by(a, 100);
            a.wait(|s| s.control == ControlState::Controlling(c.id()));
        }
        1 => {
            let (x, y) = (NEXT - 1, 500);
            feel(b, InputEvent::MouseMove { x, y });
            move_by(b, 60);
            b.wait(|s| s.control == ControlState::Controlling(c.id()));
        }
        _ => {
            move_by(c, -80);
            move_by(c, 400);
            c.wait(|s| s.control == ControlState::Local);
        }
    }
}

fn holds(device: &Device) -> bool {
    !device.input().injector.held().buttons.is_empty()
}

/// Whether Yoink has pressed and not released a button there, wherever the hand is.
#[track_caller]
fn wait_let_go(device: &Device) {
    wait_for(|| (!holds(device)).then_some(()));
}

#[track_caller]
fn in_hand(device: &Device) {
    let open = || device.input().stage.open_ones().into_iter();
    wait_for(|| open().find(|shown| shown.hand == Some((SIZE, 250))));
}

/// It goes straight from its own PC to the third one, whoever's mouse it is. On the one
/// in between nothing of it is left, and what it looks like from now on does not get
/// there.
#[test]
fn it_goes_on_to_the_next_pc() {
    for whose in 0..3 {
        let (all, window, id) = on_the_next();
        let [a, b, c] = &all;
        take(&all, whose, id);
        go_on(&all, whose);
        in_hand(c);
        wait_shown(c, &look(0));
        wait_gone(b);
        assert_eq!(*buttons(b).last().unwrap(), UP, "{whose}");
        assert!(!holds(b));
        assert_eq!(only(a).peer, c.id());
        assert_eq!(only(c).peer, a.id());
        assert_eq!(a.input().away.gone()[0].id, window);
        assert_eq!(a.input().away.returns(), [], "it was never home");
        release([a, b, c][whose]);
        wait_let_go(c);
        a.input().windows.paint(window, look(1));
        wait_shown(c, &look(1));
        assert!(b.input().stage.open_ones().is_empty());
        for device in &all {
            assert_eq!(troubles(device), [], "{whose}");
        }
    }
}

/// A window of the PC in between itself, taken there by the mouse of the first one.
#[test]
fn a_window_of_the_middle_goes_to_the_last() {
    let (a, b, c) = three_in_a_row();
    let window = open(&b, 1, "Letter");
    let all = [a, b, c];
    let [a, b, c] = &all;
    cross_to(a, b);
    press(a);
    wait_for(|| holds(b).then_some(()));
    b.input().windows.drag(window, 250);
    go_on(&all, 0);
    in_hand(c);
    wait_shown(c, &look(0));
    assert_eq!((only(b).peer, only(c).peer), (c.id(), b.id()));
    assert_eq!(a.snap().windows, [], "it only holds the mouse");
    release(a);
    wait_let_go(c);
}

/// The PC of the window decides who gets it. If that one may not, it comes home.
#[test]
fn a_pc_that_may_not_have_it_sends_it_home() {
    let (all, window, id) = on_the_next();
    let [a, b, c] = &all;
    allow_windows(a, c, false);
    take(&all, 1, id);
    go_on(&all, 1);
    wait_gone(b);
    a.wait(|s| s.windows.is_empty());
    let returns = || a.input().away.returns();
    wait_for(|| (returns() == [(window, Return::OnTop)]).then_some(()));
    assert_eq!(troubles(a), [WindowTrouble::NotAllowed]);
    release(b);
    let_it_settle();
    assert!(c.input().stage.open_ones().is_empty());
    assert!(all.iter().all(|device| !holds(device)));
}

/// With as many windows on their way as there may be, one of them can still go on.
#[test]
fn it_goes_on_with_all_places_taken() {
    let (all, _, id) = on_the_next();
    let [a, b, c] = &all;
    for n in 2..=4 {
        let window = open(a, n, "Another");
        show(a, window, b);
    }
    b.wait(|s| s.windows.len() == 4);
    take(&all, 1, id);
    go_on(&all, 1);
    in_hand(c);
    a.wait(|s| s.windows.iter().filter(|w| w.peer == c.id()).count() == 1);
    b.wait(|s| s.windows.len() == 3);
    assert_eq!(a.input().away.returns(), []);
    release(b);
    wait_let_go(c);
}

/// Thrown over the edge, it lies there once it has come.
#[test]
fn let_go_of_on_the_way_it_lies_there() {
    let (all, _, id) = on_the_next();
    let [a, b, c] = &all;
    c.input().stage.be_slow();
    take(&all, 1, id);
    go_on(&all, 1);
    release(b);
    let lies = || c.input().stage.open_ones().pop()?.lies_at;
    let at = wait_for(lies);
    assert!((NEXT..NEXT + 200).contains(&at.x), "{at:?}");
    wait_gone(b);
    assert_eq!(only(a).peer, c.id());
    let_it_settle();
    assert!(all.iter().all(|device| !holds(device)));
}
