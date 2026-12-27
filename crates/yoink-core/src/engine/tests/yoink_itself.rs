//! Yoink's own window belongs to the user of its PC. Whoever comes from another one can
//! move his cursor over it, and no more.

use yoink_layout::PxRect;
use yoink_platform::{CursorLoad, InputEvent, MouseButton};

use super::drag::{cross_to, feel, move_by, press, release, tags};
use super::*;

/// Where it is on the screen of `b`. The cursor comes in at the left edge of that, 100
/// from the top.
const YOINK: PxRect = PxRect {
    left: 2_200,
    top: 0,
    right: 2_900,
    bottom: 600,
};
const TAB: u16 = 0x09;
const WIN: u16 = 0x5B;
const ALT: u16 = 0xA4;
const SHIFT: u16 = 0xA0;
const F4: u16 = 0x73;

fn key(vk: u16, down: bool) -> InputEvent {
    InputEvent::Key {
        scan_code: vk,
        vk,
        extended: false,
        down,
    }
}

/// All that was done on `device` but for movements.
fn done(device: &Device) -> Vec<InputEvent> {
    let all = device.input().injector.injected().into_iter();
    all.filter(|event| !matches!(event, InputEvent::MouseMove { .. }))
        .collect()
}

#[track_caller]
fn wait_done(device: &Device, wanted: &[InputEvent]) {
    wait_for(|| (done(device).len() >= wanted.len()).then_some(()));
    let_it_settle();
    assert_eq!(done(device), wanted);
}

fn says_why(b: &Device) -> bool {
    let why = CursorLoad::NotYours.to_string();
    tags(b).iter().any(|(_, said)| *said == why)
}

fn is_left(event: InputEvent, wanted: bool) -> bool {
    let button = MouseButton::Left;
    matches!(event, InputEvent::MouseButton { button: b, down, .. } if (b, down) == (button, wanted))
}

/// A click, the wheel: nothing of it gets there. Beside it all is as always.
#[test]
fn a_visitor_cannot_click_in_it() {
    let (a, b) = input_room();
    b.input().foreground.set_yoink(Some(YOINK), false);
    cross_to(&a, &b);
    move_by(&a, 500);
    press(&a);
    release(&a);
    feel(&a, InputEvent::Wheel { dx: 0, dy: -120 });
    wait_for(|| says_why(&b).then_some(()));
    let_it_settle();
    assert_eq!(done(&b), []);
    move_by(&a, 700);
    let wheel = InputEvent::Wheel { dx: 0, dy: 120 };
    press(&a);
    release(&a);
    feel(&a, wheel);
    wait_for(|| (done(&b).len() == 3).then_some(()));
    let done = done(&b);
    assert!(is_left(done[0], true) && is_left(done[1], false));
    assert_eq!(done[2], wheel);
}

/// What is held can be let go of over it.
#[test]
fn a_visitor_can_let_go_over_it() {
    let (a, b) = input_room();
    b.input().foreground.set_yoink(Some(YOINK), false);
    cross_to(&a, &b);
    press(&a);
    wait_for(|| (done(&b).len() == 1).then_some(()));
    move_by(&a, 500);
    release(&a);
    wait_for(|| (done(&b).len() == 2).then_some(()));
    assert!(!says_why(&b));
}

/// Keys do not get there either, but for those that Windows listens to. So a visitor can
/// still go on to another window.
#[test]
fn a_visitor_cannot_type_in_it() {
    let (a, b) = input_room();
    cross_to(&a, &b);
    feel(&a, key(SHIFT, true));
    wait_done(&b, &[key(SHIFT, true)]);
    b.input().foreground.set_yoink(None, true);
    let letter = u16::from(b'Q');
    for event in [key(letter, true), key(letter, false), key(SHIFT, false)] {
        feel(&a, event);
    }
    let mut wanted = vec![key(SHIFT, true), key(SHIFT, false)];
    wait_done(&b, &wanted);
    assert!(says_why(&b));
    // This would close it.
    for event in [
        key(ALT, true),
        key(F4, true),
        key(F4, false),
        key(ALT, false),
    ] {
        feel(&a, event);
    }
    wanted.extend([key(ALT, true), key(ALT, false)]);
    wait_done(&b, &wanted);
    for (held, other) in [(WIN, u16::from(b'D')), (ALT, TAB)] {
        let all = [
            key(held, true),
            key(other, true),
            key(other, false),
            key(held, false),
        ];
        all.into_iter().for_each(|event| feel(&a, event));
        wanted.extend(all);
        wait_done(&b, &wanted);
    }
    b.input().foreground.set_yoink(None, false);
    let typed = [key(letter, true), key(letter, false)];
    typed.into_iter().for_each(|event| feel(&a, event));
    wanted.extend(typed);
    wait_done(&b, &wanted);
}

/// The app has to know who it is that closes it, as the taskbar can do that too.
#[test]
fn the_app_knows_who_has_the_mouse() {
    let (a, b) = input_room();
    assert!(!b.snap().visitor_has_mouse);
    cross_to(&a, &b);
    move_by(&a, 50);
    b.wait(|s| s.visitor_has_mouse);
    assert!(!a.snap().visitor_has_mouse);
    b.input()
        .capture
        .own(InputEvent::MouseMove { x: 2_500, y: 700 });
    b.wait(|s| !s.visitor_has_mouse);
}
