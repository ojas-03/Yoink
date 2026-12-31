//! A window takes the scale of the screen it is shown on (ADR 0026).

use yoink_platform::{ShownInput, WindowId, WindowScale};
use yoink_testkit::windows::{Gone, Shown};

use super::away::wait_left;
use super::windows::{allow_control, look, open, show, wait_shown};
use super::*;

/// `a` has a window on `b`, and it has left.
fn away() -> (Device, Device, WindowId, Shown) {
    let (a, b) = input_room();
    a.input().windows.set_scale(144, true);
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    wait_left(&a, window);
    let shown = wait_shown(&b, &look(0));
    (a, b, window, shown)
}

/// Waits until the only window that `device` shows was told this.
#[track_caller]
fn wait_scale(device: &Device, dpi: u32, sizable: bool) -> Shown {
    let whole = false;
    let wanted = Some(WindowScale {
        dpi,
        sizable,
        whole,
    });
    let open = || device.input().stage.open_ones().into_iter();
    wait_for(|| open().find(|shown| shown.scale == wanted))
}

fn sized(width: u32, height: u32, whole: bool) -> ShownInput {
    ShownInput::Size {
        width,
        height,
        whole,
    }
}

fn gone(device: &Device) -> Gone {
    device.input().away.gone().remove(0)
}

/// The other PC knows how large things are on the screen of a window before the first
/// picture, and whenever that changes.
#[test]
fn a_window_says_how_large_things_are_in_it() {
    let (a, b, ..) = away();
    wait_scale(&b, 144, true);
    a.input().windows.set_scale(96, true);
    wait_scale(&b, 96, true);
    a.input().windows.set_scale(96, false);
    wait_scale(&b, 96, false);
    a.input().windows.set_whole(true);
    let whole = |shown: &Shown| shown.scale.is_some_and(|scale| scale.whole);
    wait_for(|| b.input().stage.open_ones().iter().any(whole).then_some(()));
}

/// It gets the size that there is room for, whoever uses it. Of several in a row only the
/// last one matters.
#[test]
fn it_gets_the_size_there_is_room_for() {
    let (a, b, _, shown) = away();
    assert_eq!(gone(&a).size, None);
    for (n, size) in [(640, 400), (300, 200), (1_280, 700)]
        .into_iter()
        .enumerate()
    {
        for step in 0..=n as u32 {
            let width = size.0 + n as u32 - step;
            b.input()
                .stage
                .input(shown.id, sized(width, size.1, n == 1));
        }
        wait_for(|| (gone(&a).size == Some((size, n == 1))).then_some(()));
    }
    // That is not using it.
    assert!(!gone(&a).used);
}

/// One that stays on its own screen as well keeps its size: its user looks at it. The same
/// where nobody else may use it, and for one whose edges cannot be dragged.
#[test]
fn nobody_changes_what_is_not_his() {
    let (a, b, window, shown) = away();
    allow_control(&a, &b, false);
    wait_scale(&b, 144, false);
    b.input().stage.input(shown.id, sized(500, 500, false));
    let_it_settle();
    assert_eq!(gone(&a).size, None);
    allow_control(&a, &b, true);
    wait_scale(&b, 144, true);
    a.input().windows.set_scale(144, false);
    wait_scale(&b, 144, false);
    b.input().stage.input(shown.id, sized(500, 500, false));
    let_it_settle();
    assert_eq!(gone(&a).size, None);
    a.input().windows.set_scale(144, true);
    wait_scale(&b, 144, true);
    a.send(Command::SetWindowsLeave(false));
    wait_scale(&b, 144, false);
    wait_for(|| a.input().away.gone().is_empty().then_some(()));
    assert_eq!(a.input().away.returns().len(), 1);
    a.input().windows.paint(window, look(4));
    wait_shown(&b, &look(4));
}

/// An older Yoink does not know what is meant, and shows it as ever.
#[test]
fn an_old_yoink_hears_nothing_of_it() {
    let (a, b) = input_room();
    let old = Capabilities(!Capabilities::SIZE.0);
    b.send(Command::SetCapabilities(old));
    b.send(Command::SimulateLinkLoss);
    let_it_settle();
    a.wait(|s| s.roster.iter().filter(|m| m.online).count() == 2);
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    let shown = wait_shown(&b, &look(0));
    a.input().windows.set_scale(192, true);
    let_it_settle();
    a.input().windows.paint(window, look(1));
    assert_eq!(wait_shown(&b, &look(1)).scale, shown.scale);
    assert_eq!(shown.scale, None);
    // The other way round as well.
    let back = open(&b, 2, "Back");
    show(&b, back, &a);
    assert_eq!(wait_shown(&a, &look(0)).scale, None);
}

/// What was painted is only on the graphics card. When that begins anew, all of it comes
/// again.
#[test]
fn a_picture_comes_again_when_the_card_was_gone() {
    let (a, b, window, _) = away();
    b.input().stage.lose_card();
    a.input().windows.paint(window, look(1));
    wait_shown(&b, &look(1));
    a.input().windows.paint(window, look(2));
    wait_shown(&b, &look(2));
}
