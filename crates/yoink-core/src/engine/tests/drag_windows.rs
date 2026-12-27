//! Files that are dragged out of a window of another PC, and into one. The hands and the
//! programs that drag are made up, as in `drag`.

use std::cell::Cell;

use yoink_layout::PxRect;
use yoink_platform::{
    CaptureEvent, ClipboardFiles, InputEvent, InputInjector as _, ShownId, ShownInput, WindowId,
};
use yoink_testkit::drags::CarriedHere;

use super::drag::{DOWN, UP, buttons, escape, feel, tags};
use super::files::{Copied, paste};
use super::windows::{at, button, in_use, look, open, show, there, wait_done, wait_shown};
use super::*;

/// Where the picture of the window lies on the screen of `b`.
const PICTURE: PxRect = PxRect {
    left: 2_200,
    top: 200,
    right: 2_500,
    bottom: 400,
};
/// A place beside it, on `b`.
const BESIDE: (i32, i32) = (2_800, 300);

/// A window of `a` that `b` shows, and the hand that uses it there.
struct Desk {
    a: Device,
    b: Device,
    window: WindowId,
    id: ShownId,
    /// The hand is at `a`, as with one mouse for both PCs.
    visits: bool,
    /// Where its cursor is on `b`.
    at: Cell<(i32, i32)>,
    /// It has pressed the button in the picture, which has the mouse since then until it
    /// is taken from it. How often that had happened before.
    held: Cell<Option<u32>>,
}

impl Desk {
    fn new(visits: bool) -> Self {
        let (a, b, window, id) = in_use(visits);
        b.input().stage.lay(id, PICTURE);
        a.input().away.give_keyboard_back(&a.input().windows);
        Self {
            a,
            b,
            window,
            id,
            visits,
            // Where a session begins.
            at: Cell::new((2_000, 100)),
            held: Cell::default(),
        }
    }

    fn feel(&self, event: InputEvent) {
        if self.visits {
            feel(&self.a, event);
        } else {
            self.b.input().capture.own(event);
        }
    }

    /// The place in the picture that is nearest to the cursor, and whether that is there.
    fn in_picture(&self) -> (PxPoint, bool) {
        let (x, y) = self.at.get();
        let (x, y) = (x - PICTURE.left, y - PICTURE.top);
        let place = PxPoint {
            x: x.clamp(0, 299),
            y: y.clamp(0, 199),
        };
        (place, place == PxPoint { x, y })
    }

    fn holds(&self) -> bool {
        self.held.get() == Some(self.b.input().stage.lets_go())
    }

    /// The cursor goes there on `b`. The picture tells of it while it has the mouse.
    fn to(&self, x: i32, y: i32) {
        if self.visits {
            let injected = || self.b.input().injector.injected();
            let (from, known) = (self.at.get(), injected().len());
            let (dx, dy) = (x - from.0, y - from.1);
            self.feel(InputEvent::MouseDelta { dx, dy });
            wait_for(|| injected()[known..].contains(&at(x, y)).then_some(()));
        } else {
            self.feel(InputEvent::MouseMove { x, y });
        }
        self.at.set((x, y));
        if self.holds() {
            let (place, inside) = self.in_picture();
            let said = if inside {
                ShownInput::Event(at(place.x, place.y))
            } else {
                ShownInput::Beside(place)
            };
            self.b.input().stage.input(self.id, said);
        }
    }

    fn button(&self, down: bool) {
        let (x, y) = self.at.get();
        self.feel(button(down, x, y));
        let (place, inside) = self.in_picture();
        let stage = &self.b.input().stage;
        if if down { inside } else { self.holds() } {
            if down {
                stage.input(self.id, ShownInput::Focus);
            }
            let event = button(down, place.x, place.y);
            stage.input(self.id, ShownInput::Event(event));
        }
        self.held.set((down && inside).then(|| stage.lets_go()));
    }

    /// The hand takes something there.
    fn press(&self, (x, y): (i32, i32)) {
        self.to(x, y);
        self.button(true);
    }

    fn release(&self) {
        self.button(false);
    }

    /// The hand takes something in the picture, which has happened on `a` then.
    fn press_inside(&self) {
        self.press((2_300, 300));
        wait_done(&self.a, &[button(true, 100, 100)]);
    }

    /// These files of `b` are dragged into the window.
    fn bring_in(&self, copied: &Copied) -> CarriedHere {
        self.press(BESIDE);
        let_it_settle();
        self.b.input().drags.drag(copied.paths());
        self.to(2_300, 300);
        let here = wait_for(|| self.a.input().drags.carried());
        wait_held(&self.a, true);
        here
    }
}

/// Waits until Yoink holds the left button down on `device`, or nothing any more.
#[track_caller]
fn wait_held(device: &Device, held: bool) {
    let buttons = || device.input().injector.held().buttons;
    wait_for(|| (buttons().is_empty() != held).then_some(()));
}

/// The drag that goes on on `device`.
#[track_caller]
fn carried(device: &Device) -> CarriedHere {
    wait_for(|| device.input().drags.carried())
}

/// Waits until the last thing done on `device` is this.
#[track_caller]
fn wait_last(device: &Device, wanted: InputEvent) {
    for _ in 0..300 {
        if device.input().injector.injected().last() == Some(&wanted) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(device.input().injector.injected().last(), Some(&wanted));
}

#[track_caller]
fn assert_here(files: &ClipboardFiles, copied: &Copied) {
    let ClipboardFiles::Here(paths) = files else {
        panic!("they are not elsewhere: {files:?}");
    };
    assert_eq!(*paths, copied.paths());
}

/// The drag leaves the window as soon as the cursor does, and goes on under it with the
/// same files. Whose mouse it is makes no difference.
#[test]
fn files_come_out_of_a_borrowed_window() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        let (a, b) = (&desk.a, &desk.b);
        let copied = Copied::small("window-out");
        desk.press_inside();
        a.input().drags.drag(copied.paths());
        desk.to(2_400, 350);
        wait_last(a, there(at(200, 150)));
        assert_eq!(a.input().drags.taken(), [], "as long as it is inside");
        desk.to(2_800, 350);
        let here = carried(b);
        let edge = there(at(299, 150));
        let taken = a.input().drags.taken();
        assert_eq!(
            taken.iter().map(|p| at(p.x, p.y)).collect::<Vec<_>>(),
            [edge]
        );
        assert_eq!(buttons(a), [DOWN, UP]);
        assert!(b.input().stage.lets_go() > 0, "the picture had the mouse");
        assert_eq!(paste(&here.files).unwrap(), copied.contents);
        desk.release();
        wait_held(b, false);
        let_it_settle();
        assert_eq!(b.input().drags.cancels(), 0, "it was dropped, not ended");
        assert_eq!(buttons(a), [DOWN, UP]);
    }
}

/// Marking text goes on when the cursor is beyond the window, as far as that reaches.
#[test]
fn marking_text_goes_on_beyond_the_window() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        let a = &desk.a;
        desk.press_inside();
        desk.to(2_800, 350);
        wait_last(a, there(at(299, 150)));
        let_it_settle();
        assert_eq!(buttons(a), [DOWN]);
        desk.to(2_400, 250);
        wait_last(a, there(at(200, 50)));
        desk.release();
        wait_last(a, there(button(false, 200, 50)));
        assert_eq!(a.input().drags.taken(), []);
        assert!(desk.b.input().drags.carried().is_none());
    }
}

/// Some programs need a moment until they drag. The cursor may be beside the window by
/// then, and rest there.
#[test]
fn a_drag_that_begins_late_comes_too() {
    let desk = Desk::new(false);
    let copied = Copied::small("window-late");
    desk.press_inside();
    desk.to(2_800, 350);
    wait_last(&desk.a, there(at(299, 150)));
    let_it_settle();
    desk.a.input().drags.drag(copied.paths());
    let here = carried(&desk.b);
    assert_eq!(paste(&here.files).unwrap(), copied.contents);
}

/// Let go of beside the window, nothing is dropped in it, though its edge is the nearest
/// place.
#[test]
fn let_go_of_beside_it_nothing_moves_there() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        let a = &desk.a;
        let copied = Copied::small("window-beside");
        desk.press_inside();
        desk.to(2_800, 350);
        wait_last(a, there(at(299, 150)));
        a.input().drags.drag(copied.paths());
        desk.release();
        wait_held(a, false);
        let_it_settle();
        assert_eq!(a.input().drags.taken().len(), 1);
        assert_eq!(buttons(a), [DOWN, UP]);
        desk.b.clock.advance(Duration::from_secs(3));
        let_it_settle();
        assert!(!desk.b.input().capture.keeps_escape());
        assert!(desk.b.input().drags.carried().is_none());
    }
}

/// The other way round: files of the PC that shows the window go into it, and are
/// dropped where the cursor is there.
#[test]
fn files_go_into_a_borrowed_window() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        let (a, b) = (&desk.a, &desk.b);
        let copied = Copied::small("window-in");
        let here = desk.bring_in(&copied);
        assert_eq!(b.input().drags.taken(), [PxPoint { x: 2_300, y: 300 }]);
        assert_eq!(paste(&here.files).unwrap(), copied.contents);
        assert!(b.input().drags.carried().is_none());
        assert_eq!(tags(b).last().unwrap().1, "4 files, 293 KB");
        desk.to(2_350, 320);
        wait_last(a, there(at(150, 120)));
        assert_eq!(buttons(a), []);
        desk.release();
        wait_last(a, there(button(false, 150, 120)));
        wait_held(b, false);
        let_it_settle();
        assert_eq!(a.input().drags.cancels(), 0, "it was dropped, not ended");
        assert_eq!(tags(b), []);
        assert!(!b.input().capture.keeps_escape());
        // From then on it is a window like any other.
        desk.press((2_400, 300));
        wait_last(a, there(button(true, 200, 100)));
        desk.release();
        wait_last(a, there(button(false, 200, 100)));
    }
}

/// Out of the window again, the drag goes on beside it, and nothing was dropped.
#[test]
fn out_again_without_a_drop() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        let (a, b) = (&desk.a, &desk.b);
        let copied = Copied::small("window-in-out");
        desk.bring_in(&copied);
        desk.to(2_700, 300);
        wait_for(|| a.input().drags.carried().is_none().then_some(()));
        wait_held(a, false);
        assert_eq!(a.input().drags.cancels(), 1);
        assert_here(&carried(b).files, &copied);
        // And in once more.
        desk.to(2_300, 250);
        let here = carried(a);
        wait_for(|| b.input().drags.carried().is_none().then_some(()));
        assert_eq!(paste(&here.files).unwrap(), copied.contents);
        wait_held(a, true);
        desk.release();
        wait_last(a, there(button(false, 100, 50)));
    }
}

/// Files of the window itself, out of it and into it or another one of that PC: there it
/// is the files themselves that are dragged.
#[test]
fn from_one_window_into_another() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        let (a, b) = (&desk.a, &desk.b);
        let other = open(a, 2, "Folder");
        show(a, other, b);
        let shown = || b.input().stage.open_ones();
        wait_for(|| (shown().len() == 2).then_some(()));
        let (left, top) = (PICTURE.left, PICTURE.top + 400);
        let (right, bottom) = (PICTURE.right, PICTURE.bottom + 400);
        let below = PxRect {
            left,
            top,
            right,
            bottom,
        };
        b.input().stage.lay(shown()[1].id, below);
        let copied = Copied::small("window-to-window");
        desk.press_inside();
        a.input().drags.drag(copied.paths());
        for (x, y) in [(2_300, 700), (2_350, 330)] {
            desk.to(2_300, 500);
            assert_eq!(paste(&carried(b).files).unwrap(), copied.contents);
            desk.to(x, y);
            assert_here(&carried(a).files, &copied);
            wait_held(a, true);
        }
        desk.release();
        wait_last(a, there(button(false, 150, 130)));
    }
}

/// A quick hand has let go before the drag has begun over there. It is dropped all the
/// same, where that was.
#[test]
fn a_quick_drop_waits_for_the_drag() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        let a = &desk.a;
        let copied = Copied::small("window-quick");
        a.input().drags.begin_late();
        desk.press(BESIDE);
        let_it_settle();
        desk.b.input().drags.drag(copied.paths());
        desk.to(2_300, 300);
        carried(a);
        // Yoink presses the button for the drag now, and the window must not get that.
        let reached = || a.input().away.gone()[0].mouse;
        wait_for(|| (!reached()).then_some(()));
        desk.to(2_310, 320);
        desk.release();
        let_it_settle();
        assert_eq!((buttons(a), reached()), (vec![], false), "not yet");
        a.input().drags.begin_now();
        wait_last(a, there(button(false, 110, 120)));
        assert!(reached());
        let_it_settle();
        assert_eq!(a.input().drags.cancels(), 0);
    }
}

/// If the drag does not begin over there, the window can be used as before.
#[test]
fn a_drag_that_never_begins_is_given_up() {
    let desk = Desk::new(false);
    let a = &desk.a;
    let copied = Copied::small("window-never");
    a.input().drags.begin_late();
    desk.press(BESIDE);
    let_it_settle();
    desk.b.input().drags.drag(copied.paths());
    desk.to(2_300, 300);
    carried(a);
    desk.release();
    let_it_settle();
    a.clock.advance(Duration::from_secs(6));
    wait_for(|| a.input().drags.carried().is_none().then_some(()));
    let_it_settle();
    assert_eq!(buttons(a), []);
    desk.press((2_400, 300));
    wait_last(a, there(button(true, 200, 100)));
    desk.release();
    wait_last(a, there(button(false, 200, 100)));
}

/// Whatever comes in between: nothing is dropped, and nothing stays down.
#[test]
fn an_interruption_drops_nothing() {
    for how in ["sent back", "own click", "panic", "broken", "refused"] {
        for into in [true, false] {
            let desk = Desk::new(false);
            let (a, b) = (&desk.a, &desk.b);
            let copied = Copied::small("window-interrupted");
            if into {
                desk.bring_in(&copied);
            } else {
                // A drag of the program itself, which has not left the window.
                desk.press_inside();
                a.input().drags.drag(copied.paths());
            }
            let before = buttons(a);
            match how {
                "sent back" => b.input().stage.close(desk.id),
                "own click" => a.input().capture.own(button(true, 900, 500)),
                "panic" => a.input().capture.push_event(CaptureEvent::PanicHotkey),
                "broken" => {
                    for (device, peer) in [(a, b.id()), (b, a.id())] {
                        let blocked = true;
                        device.send(Command::SimulateBlock { peer, blocked });
                    }
                }
                _ => a.send(Command::SetAllowControl(false)),
            }
            let what = format!("{how}, into: {into}");
            let drags = || {
                let drags = &a.input().drags;
                if into {
                    drags.carried().is_none() && drags.cancels() > 0
                } else {
                    drags.taken().len() == 1
                }
            };
            for _ in 0..300 {
                if drags() && buttons(a).len() > before.len() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(drags(), "{what}");
            assert_eq!(buttons(a)[..=before.len()], [&before[..], &[UP]].concat());
            desk.release();
            if how == "own click" {
                a.input().capture.own(button(false, 900, 500));
            }
            wait_held(a, false);
        }
    }
}

/// Escape ends it, and no program hears of the key.
#[test]
fn escape_ends_it_in_a_window_too() {
    let desk = Desk::new(false);
    let (a, b) = (&desk.a, &desk.b);
    let copied = Copied::small("window-escape");
    desk.bring_in(&copied);
    assert!(b.input().capture.keeps_escape());
    escape(b, true);
    escape(b, false);
    wait_for(|| a.input().drags.carried().is_none().then_some(()));
    wait_held(a, false);
    assert_eq!(a.input().drags.cancels(), 1);
    desk.to(2_700, 300);
    let_it_settle();
    assert!(b.input().drags.carried().is_none());
    desk.release();
    let_it_settle();
    assert_eq!(buttons(a), [UP]);
}

/// Only files can leave a window that way. The user is told so.
#[test]
fn text_stays_in_the_window() {
    for visits in [false, true] {
        let desk = Desk::new(visits);
        desk.press_inside();
        desk.a.input().drags.drag(Vec::new());
        desk.to(2_800, 350);
        let says = || tags(&desk.b).pop().map(|(_, says)| says);
        wait_for(|| (says()? == "Only files can be taken along").then_some(()));
        assert_eq!(buttons(&desk.a), [DOWN, UP]);
        assert!(desk.b.input().drags.carried().is_none());
        desk.release();
        let_it_settle();
        assert!(desk.b.input().injector.held().buttons.is_empty());
    }
}

/// Neither way without the permission for files.
#[test]
fn files_need_permission() {
    let desk = Desk::new(false);
    let (a, b) = (&desk.a, &desk.b);
    let copied = Copied::small("window-refused");
    super::drag::allow_files(a, b, false);
    desk.press_inside();
    a.input().drags.drag(copied.paths());
    desk.to(2_800, 350);
    let says = || tags(b).pop().map(|(_, says)| says);
    wait_for(|| (says()? == "Files are not shared with this PC").then_some(()));
    assert!(b.input().drags.carried().is_none());
    desk.release();
    let_it_settle();

    super::drag::allow_files(b, a, false);
    desk.press(BESIDE);
    b.input().drags.drag(copied.paths());
    desk.to(2_300, 300);
    let_it_settle();
    assert_eq!(b.input().drags.taken(), [], "it goes on where it is");
    assert!(a.input().drags.carried().is_none());
}

/// An older version of Yoink knows nothing of this. All else works as before.
#[test]
fn an_older_yoink_is_not_told() {
    let a = Device::spawn_with_input("old-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
    let b = Device::spawn_with_input("old-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
    a.send(Command::SetCapabilities(Capabilities(0b1111_1111)));
    a.send(Command::CreateRoom {
        name: "Desk".into(),
    });
    a.wait(|s| s.room == RoomState::Hosting);
    linked_room(&a, &b);
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    let id = wait_shown(&b, &look(0)).id;
    b.input().stage.lay(id, PICTURE);
    let desk = Desk {
        a,
        b,
        window,
        id,
        visits: false,
        at: Cell::default(),
        held: Cell::default(),
    };
    let copied = Copied::small("window-old");
    desk.press_inside();
    desk.a.input().drags.drag(copied.paths());
    desk.to(2_800, 350);
    wait_last(&desk.a, there(at(299, 150)));
    let_it_settle();
    assert_eq!(desk.a.input().drags.taken(), []);
    desk.a.input().drags.stop_dragging();
    desk.release();
    wait_last(&desk.a, there(button(false, 299, 150)));

    desk.press(BESIDE);
    desk.b.input().drags.drag(copied.paths());
    desk.to(2_300, 300);
    let_it_settle();
    assert_eq!(desk.b.input().drags.taken(), []);
    assert_eq!(only_window(&desk), desk.window);
}

fn only_window(desk: &Desk) -> WindowId {
    super::windows::only(&desk.a).window.unwrap()
}
