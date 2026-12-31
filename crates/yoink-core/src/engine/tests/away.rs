//! Windows that leave the screen of their PC while another one shows them.

use yoink_platform::{
    AwayEvent, CaptureEvent, InputEvent, Return, ShownInput, WidgetPlace, WindowId,
};
use yoink_testkit::windows::Gone;

use super::files::pass_time;
use super::windows::{
    act, allow_windows, at, button, in_use, look, only, open, show, troubles, wait_done, wait_gone,
    wait_shown,
};
use super::*;
use crate::contract::{SharedWindow, SharedWindowState};

/// Waits until this window has left the screen of `device`.
#[track_caller]
pub(super) fn wait_left(device: &Device, window: WindowId) -> Gone {
    let gone = || device.input().away.gone().into_iter();
    wait_for(|| gone().find(|gone| gone.id == window))
}

/// Waits until it is back, and says how it came.
#[track_caller]
fn wait_back(device: &Device, window: WindowId) -> Return {
    let away = &device.input().away;
    wait_for(|| {
        let gone = away.gone().iter().any(|gone| gone.id == window);
        let mut returns = away.returns().into_iter().rev();
        let back = returns.find(|(id, _)| *id == window);
        back.filter(|_| !gone).map(|(_, how)| how)
    })
}

/// `a` has a window on `b`, and it has left.
fn away() -> (Device, Device, WindowId) {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    wait_left(&a, window);
    (a, b, window)
}

/// The user moves the mouse at `device`.
fn own_move(device: &Device) {
    let capture = &device.input().capture;
    capture.push_event(CaptureEvent::Input(at(900, 500)));
}

/// It leaves, and its widget says for which PC.
#[test]
fn a_window_leaves_for_the_other_pc() {
    let (a, b, window) = away();
    let gone = wait_left(&a, window);
    let roster = a.snap().roster.clone();
    let name = roster.iter().find(|m| m.device_id == b.id());
    assert_eq!(gone.to, name.unwrap().name);
    assert_eq!((gone.reachable, gone.used), (true, false));
    // Nothing else changes: it is shown there as ever.
    a.input().windows.paint(window, look(7));
    wait_shown(&b, &look(7));
}

/// A window that nobody shows never leaves.
#[test]
fn a_window_that_is_not_taken_stays() {
    let (a, b) = input_room();
    b.input().stage.refuse();
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    wait_for(|| (!troubles(&a).is_empty()).then_some(()));
    assert_eq!(a.input().away.returns(), []);
    assert_eq!(a.input().away.gone(), []);
}

/// Whatever ends it, the window is back, and it only gets in the way of its user
/// when he wants to have it.
#[test]
fn however_it_ends_it_comes_back() {
    for (how, back) in [
        ("the icon on its widget", &[Return::InFront][..]),
        ("taken back here", &[Return::InFront]),
        ("sent back there", &[Return::OnTop]),
        ("closed there", &[Return::OnTop]),
        ("no longer allowed", &[Return::Behind]),
        ("paused", &[Return::Behind]),
        ("left the room", &[Return::Behind]),
        // Which of the two is told first is up to the network.
        ("the other one left", &[Return::Behind, Return::OnTop]),
    ] {
        let (a, b, window) = away();
        match how {
            "the icon on its widget" => a.input().away.want(window),
            "taken back here" => a.send(Command::EndWindow(only(&a).id)),
            "sent back there" => {
                b.wait(|s| s.windows.len() == 1);
                b.send(Command::EndWindow(only(&b).id));
            }
            "closed there" => {
                let shown = wait_shown(&b, &look(0));
                b.input().stage.close(shown.id);
            }
            "no longer allowed" => allow_windows(&a, &b, false),
            "paused" => a.send(Command::SetSharingPaused(true)),
            "left the room" => a.send(Command::LeaveRoom),
            _ => b.send(Command::LeaveRoom),
        }
        let came = wait_back(&a, window);
        assert!(back.contains(&came), "{how}: {came:?}");
        wait_gone(&b);
        a.wait(|s| s.windows.is_empty());
        assert_eq!(a.input().away.returns().len(), 1, "{how}");
    }
}

/// Yoink quits with a window over there.
#[test]
fn quitting_brings_it_back() {
    let (a, _b, window) = away();
    let away = a.input().away.clone();
    drop(a);
    wait_for(|| away.gone().is_empty().then_some(()));
    assert_eq!(away.returns(), [(window, Return::Behind)]);
}

/// Its widget says that the other PC is out of reach, and after half a minute the
/// window is back.
#[test]
fn it_waits_for_a_broken_connection() {
    for comes_back in [true, false] {
        let (a, b, window) = away();
        let block = |blocked: bool| {
            for (device, peer) in [(&a, b.id()), (&b, a.id())] {
                device.send(Command::SimulateBlock { peer, blocked });
            }
        };
        block(true);
        a.wait(|s| s.windows.iter().any(|w| w.state == SharedWindowState::Away));
        wait_for(|| (!wait_left(&a, window).reachable).then_some(()));
        if comes_back {
            block(false);
            pass_time(&[&a, &b], || {
                let gone = a.input().away.gone();
                gone.iter().any(|gone| gone.reachable)
            });
            assert_eq!(a.input().away.returns(), []);
        } else {
            for device in [&a, &b] {
                device.clock.advance(Duration::from_secs(50));
            }
            assert_eq!(wait_back(&a, window), Return::Behind);
        }
    }
}

/// The mouse gets to it for as long as somebody uses it over there, and then goes
/// through it again.
#[test]
fn the_mouse_gets_to_it_only_while_it_is_used() {
    let (a, b, window, id) = in_use(false);
    // The keyboard, and the mouse.
    let used = || {
        let gone = wait_left(&a, window);
        (gone.used, gone.mouse)
    };
    let wait = |wanted| wait_for(|| (used() == wanted).then_some(()));
    assert_eq!(used(), (false, false));
    let click = [button(true, 10, 10), button(false, 10, 10)];
    act(&b, id, click);
    wait_done(&a, &click);
    assert_eq!(used(), (true, true));
    b.input().stage.input(id, ShownInput::Release);
    wait((false, false));
    act(&b, id, click);
    wait((true, true));
    // This PC's own user moves his mouse: what lies behind it is his. The other one
    // can go on writing until he clicks there.
    let capture = &a.input().capture;
    capture.own(InputEvent::MouseDelta { dx: 5, dy: 0 });
    wait((true, false));
    capture.own(button(true, 900, 500));
    wait((false, false));
}

/// Whoever clicks its name in the taskbar wants to have it.
#[test]
fn chosen_in_the_taskbar_it_comes_back() {
    let (a, b, window) = away();
    a.clock.advance(Duration::from_secs(10));
    own_move(&a);
    // That it comes to the front is told on another way.
    let_it_settle();
    a.input().away.come_to_front(window);
    assert_eq!(wait_back(&a, window), Return::InFront);
    wait_gone(&b);
}

/// A program that comes to the front by itself does not: nobody asked for it, and
/// the keyboard goes back to where it was.
#[test]
fn a_program_that_comes_to_the_front_stays_away() {
    let (a, b, window) = away();
    a.clock.advance(Duration::from_secs(10));
    a.input().away.come_to_front(window);
    wait_for(|| (!wait_left(&a, window).used).then_some(()));
    let_it_settle();
    assert_eq!(a.input().away.returns(), []);
    assert_eq!(b.input().stage.open_ones().len(), 1);
}

/// Who wants to see a window on both PCs can have that.
#[test]
fn it_can_stay() {
    let (a, b, window) = away();
    a.send(Command::SetWindowsLeave(false));
    a.wait(|s| !s.settings.windows_leave);
    wait_back(&a, window);
    assert_eq!(a.snap().windows.len(), 1, "it is still shown there");
    let other = open(&a, 2, "Notes");
    show(&a, other, &b);
    let live = |s: &Snapshot, n: usize| {
        let live = |w: &&_| {
            matches!(
                w,
                SharedWindow {
                    state: SharedWindowState::Live,
                    ..
                }
            )
        };
        s.windows.iter().filter(live).count() == n
    };
    a.wait(|s| live(s, 2));
    assert_eq!(a.input().away.gone(), []);
    a.send(Command::SetWindowsLeave(true));
    wait_left(&a, window);
    wait_left(&a, other);
}

/// On two other PCs at once it is away until the last one has let go of it.
#[test]
fn on_two_pcs_it_leaves_once() {
    let (a, b, c) = three_in_a_row();
    let window = open(&c, 1, "Letter");
    show(&c, window, &a);
    wait_left(&c, window);
    show(&c, window, &b);
    wait_shown(&b, &look(0));
    a.send(Command::EndWindow(only(&a).id));
    c.wait(|s| s.windows.len() == 1);
    let_it_settle();
    assert_eq!(c.input().away.returns(), []);
    // The icon ends all of it.
    show(&c, window, &a);
    wait_shown(&a, &look(0));
    c.input().away.want(window);
    assert_eq!(wait_back(&c, window), Return::InFront);
    c.wait(|s| s.windows.is_empty());
    wait_gone(&a);
    wait_gone(&b);
}

/// Where the user has put the widgets, they are also after a restart.
#[test]
fn the_widgets_stay_where_they_were_put() {
    let device = Device::spawn_with_input("widgets", vec![monitor("a1", 0, 0, 1920, 1080)]);
    let placed = |device: &Device| device.input().away.placed();
    let let_it = || let_it_settle();
    let_it();
    assert_eq!(placed(&device), None);
    let at = WidgetPlace {
        right: false,
        x: 0,
        bottom: true,
        y: 240,
    };
    device.input().away.tell(AwayEvent::Placed(at));
    let_it();
    let device = device.restart();
    wait_for(|| (placed(&device) == Some(at)).then_some(()));
}

/// The button that a window has for that minimises the picture of it, as that is what its
/// user sees. If its own program does so, nothing happens over there.
#[test]
fn its_own_button_minimises_the_picture() {
    for visits in [false, true] {
        let (a, b, window, id) = in_use(visits);
        let minimized = || b.input().stage.open_ones()[0].minimized;
        a.input().away.tell(AwayEvent::Minimized(window));
        let_it_settle();
        assert!(!minimized(), "nobody uses it");
        act(&b, id, [button(true, 10, 10), button(false, 10, 10)]);
        wait_done(&a, &[button(true, 10, 10), button(false, 10, 10)]);
        a.input().away.tell(AwayEvent::Minimized(window));
        wait_for(|| minimized().then_some(()));
        assert_eq!(b.snap().windows.len(), 1);
    }
}
