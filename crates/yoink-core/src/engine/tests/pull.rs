//! Windows pulled from PC to PC with the mouse: engines with real connections.
//! The hands, the windows and the screens are made up.

use yoink_platform::{
    AwayEvent, CaptureEvent, InputEvent, InputInjector as _, Return, ShownInput,
    WindowCatalog as _, WindowId,
};
use yoink_testkit::windows::Shown;

use super::drag::{
    DOWN, EDGE, UP, buttons, cross_home, cross_to, escape, move_by, press, push_out, release,
};
use super::windows::{
    act, allow_windows, button, in_use, look, only, open, show, troubles, wait_done, wait_gone,
    wait_shown,
};
use super::*;
use crate::contract::WindowTrouble;

/// As large as [`look`].
const SIZE: (u32, u32) = (300, 200);

/// The only window that `device` shows, once this is so.
#[track_caller]
fn shown(device: &Device, is_so: impl Fn(&Shown) -> bool) -> Shown {
    wait_for(|| device.input().stage.open_ones().into_iter().find(&is_so))
}

#[track_caller]
fn in_hand(device: &Device, grip: u16) -> Shown {
    shown(device, |shown| shown.hand == Some((SIZE, grip)))
}

/// Waits until this window of `device` is home, and says how it came.
#[track_caller]
fn home(device: &Device, window: WindowId) -> Return {
    let away = &device.input().away;
    wait_for(|| {
        let gone = away.gone().iter().any(|gone| gone.id == window);
        let mut returns = away.returns().into_iter().rev();
        let back = returns.find(|(id, _)| *id == window);
        back.filter(|_| !gone).map(|(_, how)| how)
    })
}

/// Whether Yoink itself holds a button down on `device`.
fn holds(device: &Device) -> bool {
    !device.input().injector.held().buttons.is_empty()
}

fn stopped(device: &Device) -> u32 {
    device.input().windows.stopped()
}

/// It leaves its own screen, and lies in the hand over there until the button is
/// released.
#[test]
fn a_window_goes_over_the_edge() {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    assert_eq!(stopped(&a), 1, "it is not moved here any more");
    assert_eq!(buttons(&a), [UP]);
    assert_eq!(a.input().away.gone()[0].id, window);
    in_hand(&b, 250);
    wait_for(|| holds(&b).then_some(()));
    assert_eq!(buttons(&b), [DOWN]);
    wait_shown(&b, &look(0));
    release(&a);
    wait_for(|| (buttons(&b) == [DOWN, UP]).then_some(()));
    cross_home(&a, &b);
    assert_eq!(a.input().away.returns(), []);
    assert_eq!((a.snap().windows.len(), b.snap().windows.len()), (1, 1));
}

/// Reaching over, taking a window there and bringing it home. The hand is here
/// then, so its own release is enough.
#[test]
fn a_window_is_pulled_home() {
    let (a, b) = input_room();
    let window = open(&b, 1, "Letter");
    cross_to(&a, &b);
    press(&a);
    wait_for(|| holds(&b).then_some(()));
    b.input().windows.drag(window, 600);
    cross_home(&a, &b);
    assert_eq!(stopped(&b), 1);
    assert_eq!(buttons(&b), [DOWN, UP]);
    in_hand(&a, 600);
    assert_eq!(b.input().away.gone()[0].id, window);
    wait_for(|| (buttons(&a) == [DOWN]).then_some(()));
    a.clock.advance(Duration::from_millis(200));
    release(&a);
    let_it_settle();
    assert_eq!(buttons(&a), [DOWN]);
    assert!(!holds(&a));
    assert_eq!(a.input().stage.open_ones()[0].lies_at, None);
}

/// The picture of a window is pulled to where the window is from: it comes home in
/// the hand, whoever's hand that is.
#[test]
fn it_is_pulled_back() {
    for own in [true, false] {
        let (a, b) = input_room();
        // The mouse is that of `a`, and the window is from `from`.
        let (from, to) = if own { (&a, &b) } else { (&b, &a) };
        let window = open(from, 1, "Letter");
        show(from, window, to);
        let there = wait_shown(to, &look(0));
        wait_for(|| from.input().away.gone().pop());
        if own {
            cross_to(&a, &b);
        }
        press(&a);
        to.input().stage.drag(there.id, 400);
        if own {
            cross_home(&a, &b);
        } else {
            cross_to(&a, &b);
        }
        assert_eq!(home(from, window), Return::InHand(400));
        assert_eq!(*buttons(to).last().unwrap(), UP);
        wait_gone(to);
        from.wait(|s| s.windows.is_empty());
        if own {
            wait_for(|| (buttons(&a) == [DOWN]).then_some(()));
            a.clock.advance(Duration::from_millis(200));
            release(&a);
            let_it_settle();
            assert_eq!(buttons(&a), [DOWN]);
        } else {
            wait_for(|| holds(&b).then_some(()));
            release(&a);
            wait_for(|| (buttons(&b).last() == Some(&UP)).then_some(()));
        }
        assert!(!holds(&a) && !holds(&b));
        assert_eq!((troubles(&a), troubles(&b)), (vec![], vec![]));
    }
}

/// Out and home again without letting go: it is as if it had never been there.
#[test]
fn pulled_back_it_lies_where_it_is_let_go() {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    in_hand(&b, 250);
    cross_home(&a, &b);
    assert_eq!(home(&a, window), Return::InHand(250));
    wait_gone(&b);
    wait_for(|| (!holds(&b)).then_some(()));
    // And out once more, now that Windows moves it here again.
    a.input().windows.drag(window, 300);
    cross_to(&a, &b);
    in_hand(&b, 300);
    release(&a);
    wait_for(|| (!holds(&b)).then_some(()));
    assert_eq!(b.snap().windows.len(), 1);
}

/// The hand of `a` takes a window of `a` through `b` and lets it go on `c`.
#[test]
fn over_two_edges() {
    let (a, b, c) = three_in_a_row();
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    in_hand(&b, 250);
    move_by(&a, 1_900);
    move_by(&a, 100);
    a.wait(|s| s.control == ControlState::Controlling(c.id()));
    in_hand(&c, 250);
    wait_gone(&b);
    assert_eq!(a.input().away.returns(), [], "it was never home");
    release(&a);
    wait_for(|| (!holds(&c)).then_some(()));
    assert_eq!(only(&a).peer, c.id());
}

/// The hand may be faster than the window.
#[test]
fn let_go_of_early_it_lies_there() {
    let (a, b) = input_room();
    b.input().stage.be_slow();
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    let there = in_hand(&b, 250);
    release(&a);
    let lies = shown(&b, |shown| shown.lies_at.is_some());
    assert!((0..200).contains(&(lies.lies_at.unwrap().x - EDGE)));
    // It had just come: nobody presses anything any more.
    b.input().stage.hand_over(there.id);
    let_it_settle();
    assert_eq!(buttons(&b), []);

    // The same at home, where the hand is.
    a.input().away.be_slow();
    press(&a);
    b.input().stage.drag(there.id, 250);
    cross_home(&a, &b);
    home(&a, window);
    release(&a);
    wait_for(|| (a.input().away.were_let_go() == [window]).then_some(()));
    let before = buttons(&a);
    a.input().away.tell(AwayEvent::InHand(window));
    let_it_settle();
    assert_eq!(buttons(&a), before);
}

/// The hand goes on while the window comes. Nothing but its bar is ever pressed, and
/// a release at the same moment is not lost.
#[test]
fn only_the_window_is_pressed() {
    let (a, b) = input_room();
    b.input().stage.set_beside(true);
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    in_hand(&b, 250);
    let_it_settle();
    assert_eq!(buttons(&b), []);
    b.input().stage.set_beside(false);
    wait_for(|| (buttons(&b) == [DOWN]).then_some(()));
    assert!(holds(&b));
    // Home again, where the hand releases it in the same moment as Yoink presses.
    cross_home(&a, &b);
    wait_for(|| (buttons(&a).last() == Some(&DOWN)).then_some(()));
    release(&a);
    wait_for(|| (buttons(&a).last() == Some(&UP)).then_some(()));
    assert!(!holds(&a) && !holds(&b));
}

/// Thrown over the edge, with the button up before the window has left: it goes all the
/// same, and lies where the cursor arrives.
#[test]
fn thrown_over_the_edge_it_lies_there() {
    let (a, b) = input_room();
    a.input().away.be_slow();
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    push_out(&a);
    wait_for(|| a.input().away.gone().pop());
    release(&a);
    let_it_settle();
    a.input().away.tell(AwayEvent::Left(window));
    a.wait(|s| s.control == ControlState::Controlling(b.id()));
    let lies = shown(&b, |shown| shown.lies_at.is_some());
    assert!((0..200).contains(&(lies.lies_at.unwrap().x - EDGE)));
    assert_eq!(lies.hand, Some((SIZE, 250)));
    assert!(!holds(&a) && !holds(&b));

    // The same the other way round: taken there and thrown home.
    let other = open(&b, 2, "Notes");
    b.input().away.be_slow();
    press(&a);
    b.input().windows.drag(other, 250);
    move_by(&a, 80);
    move_by(&a, -400);
    wait_for(|| b.input().away.gone().pop());
    release(&a);
    let_it_settle();
    b.input().away.tell(AwayEvent::Left(other));
    a.wait(|s| s.control == ControlState::Local);
    let lies = shown(&a, |shown| shown.lies_at.is_some());
    assert_eq!(lies.hand, Some((SIZE, 250)));
    assert!(!holds(&a) && !holds(&b));
}

/// What may not go stays, and so does the cursor. It is said once, however long he
/// pushes.
#[test]
fn a_window_that_may_not_go_stays() {
    let (a, b) = input_room();
    allow_windows(&a, &b, false);
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    for _ in 0..4 {
        push_out(&a);
        a.clock.advance(Duration::from_millis(100));
    }
    wait_for(|| (troubles(&a) == [WindowTrouble::NotAllowed]).then_some(()));
    assert_eq!(a.snap().control, ControlState::Local);
    assert_eq!((stopped(&a), buttons(&a)), (0, vec![]));
    assert_eq!(a.input().away.gone(), []);
    release(&a);
    a.input().windows.stop_moving();

    // The other PC does not want it. The cursor is there already, and the window
    // comes back.
    allow_windows(&a, &b, true);
    allow_windows(&b, &a, false);
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    assert_eq!(home(&a, window), Return::Behind);
    wait_for(|| troubles(&a).contains(&WindowTrouble::Refused).then_some(()));
    release(&a);
    let_it_settle();
    assert_eq!(buttons(&b), []);
}

/// A Yoink that does not know of this gets no windows this way, and the hotkey still
/// works.
#[test]
fn an_older_yoink_gets_no_windows_by_hand() {
    let a = Device::spawn_with_input("old-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
    let b = Device::spawn_with_input("old-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
    b.send(Command::SetCapabilities(Capabilities(0b1111_1111)));
    a.send(Command::CreateRoom {
        name: "Desk".into(),
    });
    a.wait(|s| s.room == RoomState::Hosting);
    linked_room(&a, &b);
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    push_out(&a);
    wait_for(|| (troubles(&a) == [WindowTrouble::OldVersion]).then_some(()));
    assert_eq!(a.snap().control, ControlState::Local);
    release(&a);
    show(&a, window, &b);
    wait_shown(&b, &look(0));
}

/// Who wants to see his windows on both PCs can pull them too: they just stay.
#[test]
fn it_can_be_seen_on_both() {
    let (a, b) = input_room();
    a.send(Command::SetWindowsLeave(false));
    a.wait(|s| !s.settings.windows_leave);
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    in_hand(&b, 250);
    assert_eq!((stopped(&a), a.input().away.gone()), (1, vec![]));
    cross_home(&a, &b);
    wait_gone(&b);
    release(&a);
    assert_eq!(a.input().away.returns(), []);
}

/// Escape brings it home again while it is still in the hand.
#[test]
fn escape_brings_it_home() {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    press(&a);
    a.input().windows.drag(window, 250);
    cross_to(&a, &b);
    in_hand(&b, 250);
    escape(&a, true);
    escape(&a, false);
    assert_eq!(home(&a, window), Return::Behind);
    wait_gone(&b);
    release(&a);
    wait_for(|| (!holds(&b)).then_some(()));
}

/// Whatever becomes of the cursor or the connection, no button stays down.
#[test]
fn the_button_is_never_stuck() {
    for how in ["panic", "own user there", "broken", "left the room"] {
        let (a, b) = input_room();
        let window = open(&a, 1, "Letter");
        press(&a);
        a.input().windows.drag(window, 250);
        cross_to(&a, &b);
        in_hand(&b, 250);
        wait_for(|| holds(&b).then_some(()));
        match how {
            "panic" => a.input().capture.push_event(CaptureEvent::PanicHotkey),
            "own user there" => {
                let moves = CaptureEvent::Input(InputEvent::MouseMove { x: 2_500, y: 300 });
                b.input().capture.push_event(moves);
            }
            "broken" => {
                for (device, peer) in [(&a, b.id()), (&b, a.id())] {
                    let blocked = true;
                    device.send(Command::SimulateBlock { peer, blocked });
                }
            }
            _ => a.send(Command::LeaveRoom),
        }
        wait_for(|| (!holds(&b)).then_some(()));
        release(&a);
        let_it_settle();
        assert!(!holds(&a) && !holds(&b), "{how}");
    }
}

/// Its own title bar is part of the picture. Whoever takes it by that moves the
/// window that shows it: the original stays where it is, as nobody sees it.
#[test]
fn its_own_bar_moves_the_picture() {
    let (a, b, window, id) = in_use(false);
    act(&b, id, [button(true, 10, 10)]);
    wait_done(&a, &[button(true, 10, 10)]);
    a.input().windows.drag(window, 30);
    a.input().away.tell(AwayEvent::Moved(window));
    shown(&b, |shown| shown.along == 1);
    assert_eq!(stopped(&a), 1);
    assert_eq!(buttons(&a), [DOWN, UP]);
    assert!(!holds(&a));
    // Nobody holds it any more: a program moves by itself, or it is made larger.
    b.input().stage.input(id, ShownInput::Release);
    a.input().away.tell(AwayEvent::Moved(window));
    let_it_settle();
    assert_eq!(b.input().stage.open_ones()[0].along, 1);
}
