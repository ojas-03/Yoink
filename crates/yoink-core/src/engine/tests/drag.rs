//! Files dragged from PC to PC: engines with real files and connections. The
//! hands and the programs that drag are made up.

use yoink_platform::{
    CaptureEvent, ClipboardFiles, InputEvent, InputInjector as _, MouseButton, VirtualReadError,
};

use super::files::{Copied, pass_time, paste, wait_ended};
use super::*;
use crate::files::TransferEnd;

/// The left edge of `b`'s screen, the right one of `a`'s.
pub(super) const EDGE: i32 = 1920;

pub(super) fn feel(device: &Device, event: InputEvent) {
    let capture = &device.input().capture;
    capture.push_event(CaptureEvent::Input(event));
}

/// A button goes down or up under the hand at `device`.
fn button(device: &Device, button: MouseButton, down: bool) {
    let (x, y) = (EDGE - 1, 500);
    feel(device, InputEvent::MouseButton { button, down, x, y });
}

pub(super) fn press(device: &Device) {
    button(device, MouseButton::Left, true);
}

pub(super) fn release(device: &Device) {
    button(device, MouseButton::Left, false);
}

/// The hand at `device` moves. A pause keeps it apart from the next move.
pub(super) fn move_by(device: &Device, dx: i32) {
    feel(device, InputEvent::MouseDelta { dx, dy: 0 });
    std::thread::sleep(Duration::from_millis(30));
}

/// The hand at `a` moves its cursor to the right edge, and pushes on.
pub(super) fn push_out(a: &Device) {
    let (x, y) = (EDGE - 1, 500);
    feel(a, InputEvent::MouseMove { x, y });
    move_by(a, 60);
}

/// It crosses from `a` to `b` that way.
pub(super) fn cross_to(a: &Device, b: &Device) {
    push_out(a);
    a.wait(|s| s.control == ControlState::Controlling(b.id()));
    b.wait(|s| s.control == ControlState::ControlledBy(a.id()));
}

/// It comes from `b` back to `a`.
pub(super) fn cross_home(a: &Device, b: &Device) {
    move_by(a, 80);
    move_by(a, -400);
    a.wait(|s| s.control == ControlState::Local);
    b.wait(|s| s.control == ControlState::Local);
}

/// Waits for a drag that goes on on `device`. For a visitor, Yoink holds the
/// button down.
#[track_caller]
fn carried(device: &Device) -> yoink_testkit::drags::CarriedHere {
    let here = wait_for(|| device.input().drags.carried());
    if device.snap().control != ControlState::Local {
        let held = || device.input().injector.held().buttons;
        wait_for(|| held().contains(&MouseButton::Left).then_some(()));
    }
    here
}

/// The buttons that Yoink has pressed or released on `device`, in order.
pub(super) fn buttons(device: &Device) -> Vec<(MouseButton, bool)> {
    let injected = device.input().injector.injected().into_iter();
    let buttons = injected.filter_map(|event| match event {
        InputEvent::MouseButton { button, down, .. } => Some((button, down)),
        _ => None,
    });
    buttons.collect()
}

pub(super) const DOWN: (MouseButton, bool) = (MouseButton::Left, true);
pub(super) const UP: (MouseButton, bool) = (MouseButton::Left, false);

/// Waits until the drag that went on on `device` has ended without a drop.
#[track_caller]
fn wait_ended_there(device: &Device) {
    wait_for(|| {
        let input = device.input();
        let over = input.drags.carried().is_none() && input.drags.cancels() > 0;
        let held = input.injector.held().buttons;
        (over && held.is_empty()).then_some(())
    });
}

pub(super) fn allow_files(this: &Device, other: &Device, allow_files: bool) {
    this.send(Command::UpdateDevicePermissions {
        device: other.id(),
        perms: crate::persistence::DevicePermissions {
            allow_files,
            ..Default::default()
        },
    });
    this.wait(|s| s.settings.per_device.contains_key(&other.id()));
}

/// The drag ends on the PC it began on, right at the edge, and goes on under
/// the cursor on the other one. Letting go there drops a copy, also after the
/// cursor has gone home again.
#[test]
fn a_drag_goes_on_over_the_edge() {
    for large in [false, true] {
        let (a, b) = input_room();
        let mut copied = Copied::small("drag-over");
        if large {
            copied = copied.with_large();
        }
        a.input().drags.drag(copied.paths());
        press(&a);
        cross_to(&a, &b);
        let at = PxPoint {
            x: EDGE - 1,
            y: 500,
        };
        assert_eq!(a.input().drags.taken().last(), Some(&at));
        assert_eq!(*buttons(&a).last().unwrap(), UP);
        let here = carried(&b);
        assert!(matches!(here.files, ClipboardFiles::Away(_)));
        // Programs that only take real files can have them soon, if they
        // are small.
        let fetched = || b.input().drags.carried()?.fetched;
        if large {
            let_it_settle();
            assert!(fetched().is_none());
        } else {
            let files = ClipboardFiles::Fetched(wait_for(fetched));
            assert_eq!(paste(&files).unwrap(), copied.contents);
        }
        assert_eq!(buttons(&b), []);
        release(&a);
        wait_for(|| (buttons(&b).last() == Some(&UP)).then_some(()));
        cross_home(&a, &b);
        // The program that got them reads them now.
        let mut got = paste(&here.files).unwrap();
        got.retain(|(path, _)| path != "large.bin");
        assert_eq!(got, copied.contents);
        assert_eq!(b.input().drags.cancels(), 0, "it was dropped, not ended");
        // The clipboards have nothing to do with it.
        assert!(b.input().clipboard.paste_files().is_none());
    }
}

/// Reaching over, taking something there and bringing it home, with any
/// button. The hand that holds it is at home, so Yoink releases nothing.
#[test]
fn files_are_brought_home() {
    use MouseButton::{Left, Right};
    for (held, quick) in [(Left, false), (Right, false), (Left, true)] {
        let (a, b) = input_room();
        let copied = Copied::small("drag-home");
        cross_to(&a, &b);
        b.input().drags.drag(copied.paths());
        button(&a, held, true);
        cross_home(&a, &b);
        let edge = b.input().drags.taken().last().copied().unwrap();
        assert_eq!(edge.x, EDGE);
        assert_eq!(*buttons(&b).last().unwrap(), (held, false));
        let here = carried(&a);
        assert_eq!(paste(&here.files).unwrap(), copied.contents);
        assert!(a.input().capture.keeps_escape());
        assert_eq!(buttons(&a), []);
        if !quick {
            a.clock.advance(Duration::from_millis(200));
        }
        button(&a, held, false);
        wait_for(|| (!a.input().capture.keeps_escape()).then_some(()));
        // It is the left one that Yoink pressed for the drag. And the hand
        // may have let go before that.
        let by_hand = held == MouseButton::Left && !quick;
        assert_eq!(buttons(&a), if by_hand { vec![] } else { vec![UP] });
        assert!(a.input().injector.held().buttons.is_empty());
        assert_eq!(a.input().drags.cancels(), 0);
    }
}

/// Coming back with the files still in hand, on the PC they are from: there
/// it is the files themselves that are dragged, whoever's PC that is.
#[test]
fn back_home_it_offers_the_real_files() {
    let (a, b) = input_room();
    let copied = Copied::small("drag-back");
    let own = |device: &Device| match carried(device).files {
        ClipboardFiles::Here(paths) => assert_eq!(paths, copied.paths()),
        other => panic!("{other:?}"),
    };
    a.input().drags.drag(copied.paths());
    press(&a);
    cross_to(&a, &b);
    carried(&b);
    cross_home(&a, &b);
    wait_ended_there(&b);
    own(&a);
    // And out once more, before letting go.
    cross_to(&a, &b);
    wait_for(|| (a.input().drags.cancels() == 1).then_some(()));
    assert_eq!(*buttons(&a).last().unwrap(), UP);
    assert_eq!(paste(&carried(&b).files).unwrap(), copied.contents);
    release(&a);
    wait_for(|| b.input().injector.held().buttons.is_empty().then_some(()));

    // The same with files of `b`.
    b.input().drags.drag(copied.paths());
    press(&a);
    cross_home(&a, &b);
    carried(&a);
    cross_to(&a, &b);
    own(&b);
    release(&a);
}

/// Taken on `b`, carried on into `c`: they pass through `a`, whose hand it is.
#[test]
fn over_two_edges() {
    let (a, b, c) = three_in_a_row();
    let copied = Copied::small("drag-two");
    cross_to(&a, &b);
    b.input().drags.drag(copied.paths());
    press(&a);
    move_by(&a, 1_900);
    move_by(&a, 100);
    a.wait(|s| s.control == ControlState::Controlling(c.id()));
    let here = carried(&c);
    assert_eq!(paste(&here.files).unwrap(), copied.contents);
    release(&a);
    wait_for(|| c.input().injector.held().buttons.is_empty().then_some(()));
    assert_eq!(c.input().drags.cancels(), 0);
}

pub(super) fn escape(device: &Device, down: bool) {
    let (scan_code, vk) = (0x01, 0x1B);
    let extended = false;
    feel(
        device,
        InputEvent::Key {
            scan_code,
            vk,
            extended,
            down,
        },
    );
}

/// Escape ends it, here and there, and no program hears of the key. The
/// button is still held: that does nothing any more.
#[test]
fn escape_ends_it() {
    let (a, b) = input_room();
    let copied = Copied::small("drag-escape");
    let keys = |device: &Device| {
        let injected = device.input().injector.injected().into_iter();
        injected
            .filter(|e| matches!(e, InputEvent::Key { .. }))
            .count()
    };
    a.input().drags.drag(copied.paths());
    press(&a);
    cross_to(&a, &b);
    carried(&b);
    escape(&a, true);
    escape(&a, false);
    wait_ended_there(&b);
    assert_eq!(buttons(&b), [UP]);
    release(&a);
    escape(&a, true);
    escape(&a, false);
    wait_for(|| (keys(&b) == 2).then_some(()));
    assert_eq!(buttons(&b), [UP], "let go once is enough");

    b.input().drags.drag(copied.paths());
    press(&a);
    cross_home(&a, &b);
    carried(&a);
    assert!(a.input().capture.keeps_escape());
    escape(&a, true);
    wait_ended_there(&a);
    assert!(!a.input().capture.keeps_escape());
    release(&a);
    let_it_settle();
    assert!(a.input().drags.carried().is_none());
}

/// Neither side has to share files. The cursor crosses all the same, and the
/// button is not released on a PC where nobody has pressed it.
#[test]
fn a_pc_without_permission_gets_nothing() {
    for sender in [true, false] {
        let (a, b) = input_room();
        if sender {
            allow_files(&a, &b, false);
        } else {
            allow_files(&b, &a, false);
        }
        let copied = Copied::small("drag-refused");
        a.input().drags.drag(copied.paths());
        press(&a);
        cross_to(&a, &b);
        release(&a);
        let_it_settle();
        assert_eq!(buttons(&b), []);
        b.input().drags.drag(copied.paths());
        press(&a);
        cross_home(&a, &b);
        let_it_settle();
        assert!(a.input().drags.carried().is_none() && b.input().drags.carried().is_none());
        assert_eq!(buttons(&a), [UP], "only the drag there was taken");
    }
}

/// Something else than files stays, and the cursor goes alone. It can come
/// back at once, though the button is still held.
#[test]
fn text_does_not_come_along() {
    let (a, b) = input_room();
    a.input().drags.drag(Vec::new());
    press(&a);
    cross_to(&a, &b);
    assert_eq!(buttons(&a), [UP]);
    cross_home(&a, &b);
    let_it_settle();
    assert!(a.input().drags.carried().is_none() && b.input().drags.carried().is_none());
    // Nothing is dragged at home either now, and it was not pressed there.
    release(&a);

    cross_to(&a, &b);
    b.input().drags.drag(Vec::new());
    press(&a);
    cross_home(&a, &b);
    let_it_settle();
    assert!(a.input().drags.carried().is_none());
    assert_eq!((buttons(&a), buttons(&b)), (vec![UP], vec![DOWN, UP]));
}

/// Moving a window or marking text never takes the cursor to another PC,
/// however hard it is pushed. Letting go opens the edge again.
#[test]
fn a_window_stays_with_its_pc() {
    let (a, b) = input_room();
    press(&a);
    for _ in 0..3 {
        push_out(&a);
    }
    let_it_settle();
    assert_eq!(a.snap().control, ControlState::Local);
    // A mouse may report a thousand times a second. Asking that often whether
    // something is dragged would be a waste.
    assert_eq!(a.input().drags.asks(), 1);
    a.clock.advance(Duration::from_millis(100));
    push_out(&a);
    wait_for(|| (a.input().drags.asks() == 2).then_some(()));
    release(&a);
    cross_to(&a, &b);

    press(&a);
    move_by(&a, 80);
    for _ in 0..3 {
        move_by(&a, -200);
    }
    let_it_settle();
    assert_eq!(a.snap().control, ControlState::Controlling(b.id()));
    assert_eq!(buttons(&b), [DOWN]);
    release(&a);
    cross_home(&a, &b);
    assert_eq!(buttons(&b), [DOWN, UP]);
}

/// Nobody told Yoink that a button was released, say because that was on the
/// screen where Windows asks for an administrator. A drag with another one
/// comes along all the same.
#[test]
fn a_missed_release_does_no_harm() {
    let (a, b) = input_room();
    let copied = Copied::small("drag-missed");
    button(&a, MouseButton::Right, true);
    a.input().drags.drag(copied.paths());
    press(&a);
    cross_to(&a, &b);
    assert!(buttons(&a).contains(&UP));
    carried(&b);
    release(&a);
    wait_for(|| (buttons(&b) == [UP]).then_some(()));
    assert_eq!(b.input().drags.cancels(), 0, "it was dropped, not ended");
}

/// A program that takes its time with the end of its drag does not keep the
/// cursor. The files come after it, if they are still wanted by then.
#[test]
fn files_that_are_late_come_after_the_cursor() {
    for let_go in [false, true] {
        let (a, b) = input_room();
        let copied = Copied::small("drag-late");
        a.input().drags.drag(copied.paths());
        a.input().drags.answer_late();
        press(&a);
        push_out(&a);
        let_it_settle();
        assert_eq!(a.snap().control, ControlState::Local, "it waits a moment");
        pass_time(&[&a], || {
            a.snap().control == ControlState::Controlling(b.id())
        });
        if let_go {
            release(&a);
            let_it_settle();
        }
        a.input().drags.answer_now();
        if let_go {
            let_it_settle();
            assert!(b.input().drags.carried().is_none());
            assert_eq!(buttons(&b), []);
        } else {
            assert_eq!(paste(&carried(&b).files).unwrap(), copied.contents);
        }
    }
}

/// Whatever takes the cursor away from the visitor ends the drag before the
/// button is released, so nothing is dropped.
#[test]
fn a_drag_that_is_interrupted_drops_nothing() {
    for how in ["own hand", "panic", "lock", "left", "broken"] {
        let (a, b) = input_room();
        let copied = Copied::small("drag-interrupted");
        a.input().drags.drag(copied.paths());
        press(&a);
        cross_to(&a, &b);
        carried(&b);
        match how {
            "own hand" => feel(&b, InputEvent::MouseMove { x: 2500, y: 400 }),
            "panic" => a.input().capture.push_event(CaptureEvent::PanicHotkey),
            "lock" => {
                let event = yoink_platform::SessionEvent::Locked;
                a.input().session_events.push_event(event);
            }
            "left" => b.send(Command::LeaveRoom),
            _ => {
                for (device, peer) in [(&a, b.id()), (&b, a.id())] {
                    let blocked = true;
                    device.send(Command::SimulateBlock { peer, blocked });
                }
            }
        }
        wait_ended_there(&b);
        assert_eq!(buttons(&b), [UP], "{how}");
        // The hand is still there, and so are the files. At home they can be
        // dropped after all, unless the user has seen enough.
        match how {
            "left" | "broken" => {
                let ClipboardFiles::Here(paths) = carried(&a).files else {
                    panic!("they are not elsewhere");
                };
                assert_eq!(paths, copied.paths());
            }
            _ => {
                let_it_settle();
                assert!(a.input().drags.carried().is_none(), "{how}");
            }
        }
        release(&a);
        let_it_settle();
        assert!(a.input().injector.held().buttons.is_empty());
    }
}

/// What was dropped can still be read when the user takes minutes to answer
/// whether to replace a file, and is forgotten some time after that (I7).
#[test]
fn dragged_files_are_on_offer_for_a_while() {
    let (a, b) = input_room();
    let copied = Copied::small("drag-offer").with_large();
    a.input().drags.drag(copied.paths());
    press(&a);
    cross_to(&a, &b);
    let here = carried(&b);
    release(&a);
    cross_home(&a, &b);
    a.clock.advance(Duration::from_secs(9 * 60));
    let_it_settle();
    let mut got = paste(&here.files).unwrap();
    got.retain(|(path, _)| path != "large.bin");
    assert_eq!(got, copied.contents);
    wait_ended(&b, TransferEnd::Finished);
    wait_ended(&a, TransferEnd::Finished);
    a.clock.advance(Duration::from_secs(11 * 60));
    let_it_settle();
    assert_eq!(paste(&here.files), Err(VirtualReadError::Ended));
}

/// What the tags beside the cursors on `device` say of what they carry.
pub(super) fn tags(device: &Device) -> Vec<(String, String)> {
    let shown = device.input().overlay.guests().pop().unwrap_or_default();
    let said = shown.into_iter();
    said.filter_map(|tag| Some((tag.name, tag.load?.to_string())))
        .collect()
}

/// The tag beside the cursor says what it carries, on whichever PC it is, or
/// for a moment why it carries nothing.
#[test]
fn the_tag_says_what_the_cursor_carries() {
    let (a, b) = input_room();
    let roster = b.snap().roster.clone();
    let name = &roster.iter().find(|m| m.device_id == a.id()).unwrap().name;
    let says = |device: &Device, name: &str, load: &str| {
        let expected = [(name.to_owned(), load.to_owned())];
        wait_for(|| (tags(device) == expected).then_some(()));
    };
    let quiet = |device: &Device| wait_for(|| tags(device).is_empty().then_some(()));
    let copied = Copied::small("drag-tag");
    let load = "4 files, 293 KB";
    a.input().drags.drag(copied.paths());
    press(&a);
    cross_to(&a, &b);
    says(&b, name, load);
    assert_eq!(tags(&a), []);
    carried(&b);
    cross_home(&a, &b);
    says(&a, "", load);
    quiet(&b);
    // It goes with the cursor.
    let (x, y) = (700, 300);
    feel(&a, InputEvent::MouseMove { x, y });
    wait_for(|| {
        let tag = a.input().overlay.guests().pop()?.pop()?;
        ((tag.x, tag.y) == (x, y)).then_some(())
    });
    carried(&a);
    release(&a);
    quiet(&a);

    // Text, on the way out and on the way back.
    let hint = "Only files can be taken along";
    a.input().drags.drag(Vec::new());
    press(&a);
    cross_to(&a, &b);
    says(&b, name, hint);
    pass_time(&[&b], || tags(&b).is_empty());
    release(&a);
    b.input().drags.drag(Vec::new());
    press(&a);
    cross_home(&a, &b);
    says(&a, "", hint);
    release(&a);
    let_it_settle();
    says(&a, "", hint);
    pass_time(&[&a], || tags(&a).is_empty());

    allow_files(&b, &a, false);
    a.input().drags.drag(copied.paths());
    press(&a);
    cross_to(&a, &b);
    says(&b, name, "Files are not shared with this PC");
}
