//! Two people at one PC with one mouse (ADR 0024): its own user, and somebody who uses
//! a window of it from afar.

use yoink_platform::{InputEvent, InputInjector as _, ShownAccess, ShownId, ShownInput, WindowId};
use yoink_testkit::CursorCall::{Back, Lent, Picture};

use super::windows::{act, at, button, in_use, there, wait_done};
use super::*;

/// Where the own user of `a` has his cursor.
const MINE: PxPoint = PxPoint { x: 900, y: 500 };

fn by(dx: i32, dy: i32) -> InputEvent {
    InputEvent::MouseDelta { dx, dy }
}

fn mine(dx: i32, dy: i32) -> PxPoint {
    PxPoint {
        x: MINE.x + dx,
        y: MINE.y + dy,
    }
}

fn click() -> [InputEvent; 2] {
    [button(true, 10, 10), button(false, 11, 10)]
}

/// The key with this letter.
fn letter(vk: u8, down: bool) -> InputEvent {
    InputEvent::Key {
        scan_code: vk.into(),
        vk: vk.into(),
        extended: false,
        down,
    }
}

fn typed(vk: u8) -> [InputEvent; 2] {
    [letter(vk, true), letter(vk, false)]
}

/// The own user of `a` does this.
fn own(a: &Device, events: impl IntoIterator<Item = InputEvent>) {
    for event in events {
        a.input().capture.own(event);
    }
}

fn rest(a: &Device, ms: u64) {
    let_it_settle();
    a.clock.advance(Duration::from_millis(ms));
}

/// A window of `a` is used on `b`. The own user of `a` has left his mouse alone for a
/// moment.
fn rested() -> (Device, Device, WindowId, ShownId) {
    let (a, b, window, id) = in_use(false);
    a.input().away.give_keyboard_back(&a.input().windows);
    a.input().injector.watch(&a.input().windows);
    own(&a, [at(MINE.x, MINE.y)]);
    rest(&a, 1_100);
    (a, b, window, id)
}

fn calls(device: &Device) -> Vec<CursorCall> {
    device.input().cursor.calls()
}

/// Waits until `now` is this.
#[track_caller]
fn wait_is<T: PartialEq + std::fmt::Debug>(now: impl Fn() -> T, wanted: &T) {
    for _ in 0..300 {
        if now() == *wanted {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(now(), *wanted);
}

/// All that was done on `device` but for movements.
fn done(device: &Device) -> Vec<InputEvent> {
    let moves = |event: &InputEvent| matches!(event, InputEvent::MouseMove { .. });
    let all = device.input().injector.injected().into_iter();
    all.filter(|event| !moves(event)).collect()
}

fn moves(device: &Device) -> usize {
    device.input().injector.injected().len() - done(device).len()
}

fn is_lent(device: &Device) -> bool {
    device.input().capture.is_lent()
}

fn access(b: &Device) -> ShownAccess {
    b.input().stage.open_ones()[0].access
}

/// Whoever uses the window from afar does it with a cursor that nobody sees here. The
/// own one stays where it is, and nothing is said about it over there.
#[test]
fn my_cursor_stays_where_it_is() {
    let (a, b, _, id) = rested();
    act(&b, id, click());
    wait_done(&a, &click());
    act(&b, id, [at(50, 60), at(70, 80)]);
    let_it_settle();
    assert_eq!(calls(&a), [Lent(Some(MINE))]);
    assert_eq!(access(&b), ShownAccess::Free);
    b.input().stage.input(id, ShownInput::Release);
    wait_is(|| calls(&a), &vec![Lent(Some(MINE)), Back(Some(MINE))]);
    wait_is(|| is_lent(&a), &false);
}

/// With one mouse for both PCs there is no cursor at all on the PC with the window.
#[test]
fn a_hidden_cursor_stays_hidden() {
    let (a, b, _, id) = in_use(true);
    wait_for(|| calls(&a).contains(&CursorCall::Parked).then_some(()));
    let known = calls(&a).len();
    let since = || calls(&a).split_off(known);
    act(&b, id, click());
    wait_done(&a, &click());
    assert_eq!(since(), [Lent(None)]);
    b.input().stage.input(id, ShownInput::Release);
    wait_is(since, &vec![Lent(None), Back(None)]);
    // His hand is still on the other PC, and all he does goes there.
    assert_eq!(a.snap().control, ControlState::Controlling(b.id()));
    assert!(!is_lent(&a));
}

/// Our own user has gone along to use his window over there. His hand moves his cursor on
/// that PC now, and the one here stays at work, also while he holds something.
#[test]
fn my_hand_over_there_does_not_disturb_it() {
    let (a, b, _, id) = in_use(true);
    let before = calls(&a).len();
    let moves_on = |n: i32| {
        // What the hook tells of a hand whose cursor is on another PC.
        own(&a, [InputEvent::MouseMove { x: 900 + n, y: 500 }, by(3, 0)]);
        act(&b, id, [at(50 + n, 60)]);
        let_it_settle();
    };
    (0..5).for_each(moves_on);
    act(&b, id, [button(true, 55, 60)]);
    (5..10).for_each(moves_on);
    act(&b, id, [button(false, 60, 60)]);
    let_it_settle();
    assert_eq!(calls(&a)[before..], [Lent(None)]);
}

/// Nothing happens in the window before the cursor is out of sight.
#[test]
fn it_is_out_of_sight_first() {
    let (a, b, _, id) = rested();
    a.input().cursor.set_slow(true);
    act(&b, id, click());
    let_it_settle();
    assert_eq!(done(&a), []);
    a.input().cursor.set_slow(false);
    wait_done(&a, &click());
}

/// The own hand goes on from there, with every movement. Its click lands at its own
/// place, and from then on it is as if nothing had been.
#[test]
fn my_hand_goes_on_from_there() {
    let (a, b, _, id) = rested();
    act(&b, id, click());
    wait_done(&a, &click());
    own(&a, [by(10, -5)]);
    wait_is(
        || calls(&a),
        &vec![Lent(Some(MINE)), Back(Some(mine(10, -5)))],
    );
    own(&a, [by(5, 0)]);
    wait_is(
        || calls(&a).last().copied(),
        &Some(Back(Some(mine(15, -5)))),
    );
    let before = done(&a).len();
    own(&a, [button(true, 0, 0), button(false, 0, 0)]);
    let PxPoint { x, y } = mine(15, -5);
    let wanted = vec![button(true, x, y), button(false, x, y)];
    wait_is(|| done(&a).split_off(before), &wanted);
    wait_is(|| is_lent(&a), &false);
    assert!(a.input().injector.held().buttons.is_empty());
    assert!(!a.input().away.gone()[0].used);
}

/// What only lights up under the mouse waits until the own hand rests. Clicks do not.
#[test]
fn a_click_comes_through_while_i_move() {
    let (a, b, _, id) = rested();
    own(&a, [at(MINE.x, MINE.y)]);
    act(&b, id, click());
    wait_done(&a, &click());
    wait_is(|| calls(&a), &vec![Lent(Some(MINE)), Back(Some(MINE))]);
    let before = moves(&a);
    act(&b, id, [at(50, 60)]);
    let_it_settle();
    assert_eq!((moves(&a), access(&b)), (before, ShownAccess::Free));
    a.clock.advance(Duration::from_millis(1_100));
    wait_is(|| moves(&a), &(before + 1));
    assert_eq!(calls(&a).last(), Some(&Lent(Some(MINE))));
}

/// Neither drag disturbs the other one: a movement of the own hand only moves the
/// picture of its cursor while something is held in the window, and a click there waits
/// as long as the own hand holds a button.
#[test]
fn what_somebody_holds_is_not_disturbed() {
    let (a, b, _, id) = rested();
    act(&b, id, [button(true, 10, 10)]);
    wait_done(&a, &[button(true, 10, 10)]);
    own(&a, [by(10, 0)]);
    wait_is(|| calls(&a), &vec![Lent(Some(MINE)), Picture(mine(10, 0))]);
    act(&b, id, [at(60, 20), button(false, 70, 30)]);
    wait_done(&a, &[button(true, 10, 10), button(false, 70, 30)]);
    let back = Some(Back(Some(mine(10, 0))));
    wait_is(|| calls(&a).last().copied(), &back);

    let PxPoint { x, y } = mine(10, 0);
    own(&a, [button(true, x, y)]);
    let_it_settle();
    let before = done(&a).len();
    act(&b, id, click());
    let_it_settle();
    assert_eq!(done(&a).len(), before);
    own(&a, [button(false, x, y)]);
    let last = || done(&a).into_iter().rev().take(2).rev().collect::<Vec<_>>();
    wait_is(last, &click().map(there).to_vec());
}

/// An own click ends what the other one holds: that is let go of first.
#[test]
fn my_click_comes_first() {
    let (a, b, _, id) = rested();
    act(&b, id, [button(true, 10, 10), letter(65, true)]);
    wait_is(|| done(&a).len(), &2);
    own(&a, [button(true, 0, 0)]);
    wait_is(
        || done(&a).last().copied(),
        &Some(button(true, MINE.x, MINE.y)),
    );
    // Before that the two are up again, and nothing else is held.
    let ups = done(&a).into_iter().skip(2).filter(|event| {
        matches!(
            event,
            InputEvent::MouseButton { down: false, .. } | InputEvent::Key { down: false, .. }
        )
    });
    assert_eq!(ups.count(), 2, "{:?}", done(&a));
    let held = a.input().injector.held();
    assert!(held.buttons.is_empty() && held.keys.is_empty());
}

/// The own keys go to the own window. The one that is used from afar has to give the
/// keyboard back before that. If it does not, they are typed nowhere.
#[test]
fn my_keys_never_go_to_the_borrowed_window() {
    let (a, b, window, id) = in_use(false);
    own(&a, [at(MINE.x, MINE.y)]);
    rest(&a, 1_100);
    act(&b, id, typed(65));
    wait_is(|| done(&a), &typed(65).to_vec());
    own(&a, typed(66));
    wait_is(|| a.input().away.gone()[0].used, &false);
    let_it_settle();
    assert_eq!(a.input().windows.front(), Some(window));
    assert_eq!(done(&a), typed(65));
    a.input().windows.cover(false);
    wait_is(|| done(&a), &[typed(65), typed(66)].concat());
    wait_is(|| is_lent(&a), &false);

    rest(&a, 1_100);
    act(&b, id, typed(67));
    wait_is(|| done(&a).len(), &6);
    own(&a, typed(68));
    rest(&a, 600);
    let_it_settle();
    a.input().windows.cover(false);
    wait_is(|| is_lent(&a), &false);
    let_it_settle();
    assert_eq!(done(&a)[4..], typed(67), "too late for them");
}

/// Both write at the same time, each in his own window. Every key arrives, in its
/// order, and in the right window.
#[test]
fn both_type_at_once_and_nothing_gets_lost() {
    const EACH: u8 = 24;
    let (a, b, window, id) = rested();
    for n in 0..EACH {
        own(&a, typed(b'A' + n));
        act(&b, id, typed(b'a' + n));
        a.clock.advance(Duration::from_millis(90));
        std::thread::sleep(Duration::from_millis(7));
    }
    rest(&a, 1_100);
    let keys_to = |there: bool| -> Vec<InputEvent> {
        let mut all = a.input().injector.went_to();
        all.retain(|(event, to)| {
            matches!(event, InputEvent::Key { .. }) && (*to == Some(window)) == there
        });
        all.into_iter().map(|(event, _)| event).collect()
    };
    let wanted =
        |first: u8| -> Vec<InputEvent> { (0..EACH).flat_map(|n| typed(first + n)).collect() };
    wait_is(|| keys_to(true), &wanted(b'a'));
    // What has reached a program by itself is not done again.
    let own_ones = keys_to(false);
    let mut all = wanted(b'A').into_iter();
    let in_order = own_ones.iter().all(|key| all.any(|next| next == *key));
    assert!(in_order, "{own_ones:?}");
}

/// He holds Shift while I write something. My letters are small ones, and his next one
/// is as large as he wants it.
#[test]
fn a_held_shift_is_there_again() {
    const SHIFT: u8 = 0x10;
    let (a, b, window, id) = rested();
    let first = [letter(SHIFT, true), letter(b'A', true), letter(b'A', false)];
    act(&b, id, first);
    wait_is(|| done(&a), &first.to_vec());
    own(&a, typed(b'X'));
    let mine = [&first[..], &[letter(SHIFT, false)], &typed(b'X')].concat();
    wait_is(|| done(&a), &mine);
    rest(&a, 600);
    let_it_settle();
    assert_eq!(done(&a), mine, "nothing happens before he goes on");
    assert_eq!(a.input().windows.front(), None);
    let second = [
        letter(b'B', true),
        letter(b'B', false),
        letter(SHIFT, false),
    ];
    act(&b, id, second);
    let all = [&mine[..], &[letter(SHIFT, true)], &second].concat();
    wait_is(|| done(&a), &all);
    assert_eq!(a.input().windows.front(), Some(window));

    // He lets go of it while I write: that is all.
    act(&b, id, [letter(SHIFT, true)]);
    wait_is(|| done(&a).len(), &(all.len() + 1));
    own(&a, typed(b'Y'));
    wait_is(|| done(&a).len(), &(all.len() + 4));
    act(&b, id, [letter(SHIFT, false)]);
    rest(&a, 600);
    let_it_settle();
    assert_eq!(done(&a).len(), all.len() + 4);
    assert_eq!(a.input().windows.front(), None);
}

/// All that comes while the mouse is lent is done again before anything goes to the
/// programs by itself.
#[test]
fn kept_events_stay_in_order() {
    for round in 0..12u64 {
        let (a, b, _, id) = rested();
        act(&b, id, typed(65));
        wait_is(|| done(&a), &typed(65).to_vec());
        let all: Vec<InputEvent> = (b'B'..=b'Y').flat_map(typed).collect();
        for event in &all {
            own(&a, [*event]);
            std::thread::sleep(Duration::from_micros(150 * round));
        }
        wait_is(|| is_lent(&a), &false);
        // The first ones were kept, and all after them were not.
        let redone = done(&a).split_off(2);
        assert!(!redone.is_empty() && all.starts_with(&redone), "{redone:?}");
        assert_eq!(redone.len() as u64, a.input().capture.kept());
    }
}

/// Only when something really has to wait is it said over there that the PC is in use.
#[test]
fn it_says_so_when_something_waits() {
    let (a, b, _, id) = rested();
    own(&a, [button(true, MINE.x, MINE.y)]);
    act(&b, id, click());
    let_it_settle();
    assert_eq!((access(&b), done(&a)), (ShownAccess::Free, vec![]));
    a.clock.advance(Duration::from_millis(2_100));
    wait_is(|| access(&b), &ShownAccess::InUse);
    own(&a, [button(false, MINE.x, MINE.y)]);
    wait_done(&a, &click());
    wait_is(|| access(&b), &ShownAccess::Free);
}

/// The own cursor may leave for the other PC while somebody uses a window here.
#[test]
fn my_cursor_can_leave_meanwhile() {
    let (a, b, _, id) = rested();
    act(&b, id, click());
    wait_done(&a, &click());
    own(&a, [by(1, 0)]);
    start_session(&a, &b);
    wait_is(|| is_lent(&a), &false);
    let known = calls(&a).len();
    act(&b, id, click());
    wait_is(|| done(&a).len(), &4);
    assert_eq!(calls(&a)[known..], [Lent(None)]);
}

/// The button for that does what the hotkey does: the visitor has to go, and my own
/// cursor comes home.
#[test]
fn the_button_takes_control_back() {
    let (a, b) = input_room();
    start_session(&a, &b);
    b.wait(|s| s.visitor_has_mouse);
    b.send(Command::TakeBackControl);
    b.wait(|s| s.control == ControlState::Local && !s.visitor_has_mouse);
    a.wait(|s| s.control == ControlState::Local);
    start_session(&a, &b);
    a.send(Command::TakeBackControl);
    a.wait(|s| s.control == ControlState::Local);
    b.wait(|s| s.control == ControlState::Local);
}

/// Everybody in the room sees how long it takes to the others, as long as they are
/// there.
#[test]
fn the_time_to_the_others_is_known() {
    let (a, b) = input_room();
    for (this, other) in [(&a, &b), (&b, &a)] {
        let s = this.wait(|s| s.round_trips.len() == 1);
        let time = s.round_trips.get(&other.id()).unwrap();
        assert!(*time > Duration::ZERO && *time < Duration::from_secs(1));
    }
    b.send(Command::LeaveRoom);
    a.wait(|s| s.round_trips.is_empty());
    b.wait(|s| s.round_trips.is_empty());
}
