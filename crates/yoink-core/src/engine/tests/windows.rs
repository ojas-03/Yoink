//! Windows that are shown on another PC: engines with real connections. The
//! windows and the screens they are shown on are made up.

use yoink_media::Picture;
use yoink_platform::{
    CaptureEvent, ClipboardFormat, Clock as _, CursorShape, Hitch, InputEvent, InputInjector as _,
    MouseButton, SessionEvent, ShownAccess, ShownId, ShownInput, ShownState, StayOn,
    WindowCatalog as _, WindowId,
};
use yoink_testkit::windows::Shown;
use yoink_testkit::{CursorCall, FakeWindows};

use super::files::pass_time;
use super::*;
use crate::contract::{ShareDirection, SharedWindow, SharedWindowState, WindowTrouble};
use crate::engine::windows::MAX_WINDOWS;
use crate::persistence::DevicePermissions;

/// A picture that looks different for every `n`, and mostly like the others.
pub(super) fn look(n: u32) -> Picture {
    sized(300, 200, n)
}

fn sized(width: u32, height: u32, n: u32) -> Picture {
    let mut picture = Picture::new(width, height).unwrap();
    let pixels = picture.bytes_mut().as_chunks_mut::<4>().0;
    for (i, pixel) in pixels.iter_mut().enumerate() {
        *pixel = [(i / 97) as u8, 20, 30, 255];
    }
    for (i, pixel) in pixels
        .iter_mut()
        .skip(width as usize * 2)
        .take(40)
        .enumerate()
    {
        let step = (n.wrapping_mul(2_654_435_761) >> (i % 24)) as u8;
        *pixel = [step, n as u8, 200, 255];
    }
    picture
}

pub(super) fn open(device: &Device, id: u64, title: &str) -> WindowId {
    device.input().windows.open(id, title, look(0))
}

pub(super) fn show(from: &Device, window: WindowId, to: &Device) {
    let on = to.id();
    from.send(Command::ShowWindow { window, on });
}

/// Waits until `device` shows exactly this in one of its windows.
#[track_caller]
pub(super) fn wait_shown(device: &Device, picture: &Picture) -> Shown {
    let open = || device.input().stage.open_ones().into_iter();
    wait_for(|| open().find(|shown| shown.picture.as_ref() == Some(picture)))
}

#[track_caller]
pub(super) fn wait_gone(device: &Device) {
    wait_for(|| device.input().stage.open_ones().is_empty().then_some(()));
    device.wait(|s| s.windows.is_empty());
}

pub(super) fn only(device: &Device) -> SharedWindow {
    let mut all = device.snap().windows.clone();
    assert_eq!(all.len(), 1);
    all.remove(0)
}

/// Every change arrives, as it is: colours, size, name and whether there is
/// anything to see at all.
#[test]
fn a_window_is_shown_over_there() {
    let (a, b) = input_room();
    let windows = &a.input().windows;
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    let first = wait_shown(&b, &look(0));
    let name = |s: &Snapshot| {
        s.roster
            .iter()
            .find(|m| m.device_id == a.id())
            .unwrap()
            .name
            .clone()
    };
    assert_eq!(
        (first.title.as_str(), first.from),
        ("Letter", name(&b.snap()))
    );
    for (device, direction, peer) in [
        (&a, ShareDirection::Out, b.id()),
        (&b, ShareDirection::In, a.id()),
    ] {
        device.wait(|s| s.windows.iter().any(|w| w.state == SharedWindowState::Live));
        let about = only(device);
        assert_eq!((about.direction, about.peer), (direction, peer));
        assert_eq!(about.title, "Letter");
    }
    for n in 1..30 {
        windows.paint(window, look(n));
        assert_eq!(wait_shown(&b, &look(n)).id, first.id);
    }
    windows.paint(window, sized(500, 90, 1));
    wait_shown(&b, &sized(500, 90, 1));

    windows.rename(window, "Letter 2");
    for device in [&a, &b] {
        device.wait(|s| s.windows[0].title == "Letter 2");
    }
    let said = |b: &Device| b.input().stage.open_ones().pop().unwrap();
    wait_for(|| (said(&b).title == "Letter 2").then_some(()));

    windows.minimize(window, true);
    wait_for(|| (said(&b).state == ShownState::Minimized).then_some(()));
    for device in [&a, &b] {
        device.wait(|s| s.windows[0].state == SharedWindowState::Minimized);
    }
    windows.minimize(window, false);
    windows.paint(window, look(50));
    assert_eq!(wait_shown(&b, &look(50)).state, ShownState::Live);
    assert_eq!(b.input().stage.open_ones().len(), 1);
}

/// Both PCs show each other's windows, several of them.
#[test]
fn windows_go_both_ways() {
    let (a, b) = input_room();
    let (one, two, back) = (open(&a, 1, "One"), open(&a, 2, "Two"), open(&b, 1, "Back"));
    a.input().windows.paint(two, look(2));
    b.input().windows.paint(back, look(3));
    show(&a, one, &b);
    show(&a, two, &b);
    show(&b, back, &a);
    let first = wait_shown(&b, &look(0));
    let second = wait_shown(&b, &look(2));
    assert_ne!(first.id, second.id);
    assert_eq!(wait_shown(&a, &look(3)).title, "Back");
    // The same again is no second window.
    show(&a, one, &b);
    let_it_settle();
    assert_eq!(b.input().stage.open_ones().len(), 2);

    a.input().windows.close(one);
    a.wait(|s| s.windows.len() == 2);
    b.wait(|s| s.windows.len() == 2);
    assert_eq!(b.input().stage.open_ones()[0].title, "Two");
}

/// Whoever ends it, it is gone on both PCs, and the window itself stays open.
#[test]
fn either_side_can_end_it() {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    for how in ["closed there", "sent back", "stopped here", "window closed"] {
        show(&a, window, &b);
        let shown = wait_shown(&b, &look(0));
        a.wait(|s| {
            s.windows
                .first()
                .is_some_and(|w| w.state == SharedWindowState::Live)
        });
        match how {
            "closed there" => b.input().stage.close(shown.id),
            "sent back" => b.send(Command::EndWindow(only(&b).id)),
            "stopped here" => a.send(Command::EndWindow(only(&a).id)),
            _ => a.input().windows.close(window),
        }
        wait_gone(&b);
        a.wait(|s| s.windows.is_empty());
        assert_eq!((troubles(&a), troubles(&b)), (vec![], vec![]), "{how}");
    }
}

pub(super) fn allow_windows(this: &Device, other: &Device, allow_windows: bool) {
    this.send(Command::UpdateDevicePermissions {
        device: other.id(),
        perms: DevicePermissions {
            allow_windows,
            ..Default::default()
        },
    });
    this.wait(|s| {
        let perms = s.settings.per_device.get(&other.id());
        perms.is_some_and(|perms| perms.allow_windows == allow_windows)
    });
}

/// Whether windows of `this` may be used on `other`.
pub(super) fn allow_control(this: &Device, other: &Device, allow_control: bool) {
    this.send(Command::UpdateDevicePermissions {
        device: other.id(),
        perms: DevicePermissions {
            allow_control,
            ..Default::default()
        },
    });
    this.wait(|s| {
        let perms = s.settings.per_device.get(&other.id());
        perms.is_some_and(|perms| perms.allow_control == allow_control)
    });
}

/// Why windows are not shown, as `device`'s user was told.
pub(super) fn troubles(device: &Device) -> Vec<WindowTrouble> {
    let snap = device.snap();
    let all = snap.notices.iter().filter_map(|notice| match notice {
        Notice::WindowNotShown { why, .. } => Some(*why),
        _ => None,
    });
    all.collect()
}

/// Waits until `device`'s user is told this, and once only.
#[track_caller]
fn wait_trouble(device: &Device, why: WindowTrouble) {
    wait_for(|| (troubles(device) == [why]).then_some(()));
    let notices = &device.snap().notices;
    let is_it = |n: &Notice| matches!(n, Notice::WindowNotShown { .. });
    let index = notices.iter().position(is_it).unwrap();
    device.send(Command::DismissNotice { index });
    wait_for(|| troubles(device).is_empty().then_some(()));
}

/// Nothing starts unless both users allow it, and nothing is even looked at.
#[test]
fn without_permission_nothing_starts() {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    allow_windows(&a, &b, false);
    show(&a, window, &b);
    wait_trouble(&a, WindowTrouble::NotAllowed);
    allow_windows(&a, &b, true);
    allow_windows(&b, &a, false);
    show(&a, window, &b);
    wait_trouble(&a, WindowTrouble::Refused);
    assert_eq!(a.snap().windows, []);
    assert_eq!(a.input().windows.taken(), 0);
    assert_eq!(b.input().stage.open_ones().len(), 0);
}

/// So many at a time. What cannot be shown says so, and costs nobody anything.
#[test]
fn what_cannot_be_shown_says_so() {
    let (a, b) = input_room();
    for id in 1..=MAX_WINDOWS as u64 + 1 {
        let window = open(&a, id, "Letter");
        show(&a, window, &b);
    }
    wait_trouble(&a, WindowTrouble::TooMany);
    for device in [&a, &b] {
        device.wait(|s| s.windows.len() == MAX_WINDOWS);
    }
    // With all of them there, a cursor still gets in.
    start_session(&a, &b);
    // One that is gone already.
    a.input().windows.close(WindowId(4));
    for device in [&a, &b] {
        device.wait(|s| s.windows.len() == MAX_WINDOWS - 1);
    }
    show(&a, WindowId(4), &b);
    wait_trouble(&a, WindowTrouble::Closed);
    // The other PC cannot open one.
    b.input().stage.refuse();
    let last = WindowId(MAX_WINDOWS as u64 + 1);
    show(&a, last, &b);
    wait_trouble(&a, WindowTrouble::Refused);
    assert_eq!(a.snap().windows.len(), MAX_WINDOWS - 1);
    a.send(Command::SetSharingPaused(true));
    show(&a, last, &b);
    wait_trouble(&a, WindowTrouble::Paused);
}

/// The next picture waits for the last one, so whatever is slow means fewer
/// pictures, and never old ones.
#[test]
fn a_slow_network_skips_pictures() {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    wait_shown(&b, &look(0));
    let stage = &b.input().stage;
    stage.set_busy(true);
    let before = a.input().windows.taken();
    for n in 1..100 {
        a.input().windows.paint(window, look(n));
        std::thread::sleep(Duration::from_millis(3));
    }
    let taken = a.input().windows.taken() - before;
    assert!(taken <= 1, "{taken} pictures for nobody");
    stage.set_busy(false);
    let shown = wait_shown(&b, &look(99));
    assert!(shown.pictures <= 3, "{} pictures", shown.pictures);
}

/// The window over there stays when the connection breaks, says so, and goes on
/// where it was, whoever hosts the room. When it does not come back in time,
/// it is over on both sides.
#[test]
fn a_window_waits_for_a_broken_connection() {
    for (from_host, comes_back) in [(true, true), (true, false), (false, true), (false, false)] {
        let (host, member) = input_room();
        let (from, to) = if from_host {
            (&host, &member)
        } else {
            (&member, &host)
        };
        let window = open(from, 1, "Letter");
        show(from, window, to);
        let shown = wait_shown(to, &look(0));
        let block = |blocked: bool| {
            for (device, peer) in [(from, to.id()), (to, from.id())] {
                device.send(Command::SimulateBlock { peer, blocked });
            }
        };
        let broke = member.clock.now_ms();
        block(true);
        for device in [from, to] {
            device.wait(|s| s.windows.iter().any(|w| w.state == SharedWindowState::Away));
        }
        assert_eq!(to.input().stage.open_ones()[0].state, ShownState::Away);
        pass_time(&[&member], || member.snap().room == RoomState::Hosting);
        from.input().windows.paint(window, look(1));
        let_it_settle();
        if comes_back {
            block(false);
            let live = |d: &Device| {
                d.snap()
                    .windows
                    .iter()
                    .any(|w| w.state == SharedWindowState::Live)
            };
            pass_time(&[&host, &member], || live(from) && live(to));
            let now = wait_shown(to, &look(1));
            assert_eq!((now.id, now.state), (shown.id, ShownState::Live));
            assert_eq!(to.input().stage.open_ones().len(), 1);
        } else {
            // A slow PC may have needed all of that time until here.
            if member.clock.now_ms() < broke + 25_000 {
                for device in [from, to] {
                    assert_eq!(device.snap().windows.len(), 1);
                }
            }
            for device in [from, to] {
                device.clock.advance(Duration::from_secs(50));
            }
            wait_gone(to);
            from.wait(|s| s.windows.is_empty());
        }
    }
}

/// Whoever goes, pauses or no longer allows it: both PCs know at once.
#[test]
fn leaving_pausing_and_quitting_end_it() {
    for how in [
        "left",
        "left there",
        "paused",
        "paused there",
        "forbidden",
        "forbidden there",
    ] {
        let (a, b) = input_room();
        let window = open(&a, 1, "Letter");
        show(&a, window, &b);
        wait_shown(&b, &look(0));
        match how {
            "left" => a.send(Command::LeaveRoom),
            "left there" => b.send(Command::LeaveRoom),
            "paused" => a.send(Command::SetSharingPaused(true)),
            "paused there" => b.send(Command::SetSharingPaused(true)),
            "forbidden" => allow_windows(&a, &b, false),
            _ => allow_windows(&b, &a, false),
        }
        wait_gone(&b);
        a.wait(|s| s.windows.is_empty());
        // Nobody takes pictures any more.
        let_it_settle();
        let taken = a.input().windows.taken();
        a.input().windows.paint(window, look(1));
        let_it_settle();
        assert_eq!(a.input().windows.taken(), taken, "{how}");
    }
    for quits in ["here", "there"] {
        let (a, b) = input_room();
        let window = open(&a, 1, "Letter");
        show(&a, window, &b);
        wait_shown(&b, &look(0));
        if quits == "here" {
            drop(a);
            wait_gone(&b);
        } else {
            let stage = b.input().stage.clone();
            drop(b);
            a.wait(|s| s.windows.is_empty());
            wait_for(|| stage.open_ones().is_empty().then_some(()));
        }
    }
}

/// Neither of the two hosts the room, so they have no connection yet.
#[test]
fn members_show_windows_to_each_other() {
    let (_a, b, c) = three_in_a_row();
    let window = open(&c, 1, "Letter");
    show(&c, window, &b);
    assert_eq!(wait_shown(&b, &look(0)).title, "Letter");
}

/// A version of Yoink that knows nothing of this.
#[test]
fn an_old_yoink_is_not_asked() {
    let a = Device::spawn_with_input("old-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
    let b = Device::spawn_with_input("old-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
    b.send(Command::SetCapabilities(Capabilities(0b111_1111)));
    a.send(Command::CreateRoom {
        name: "Desk".into(),
    });
    a.wait(|s| s.room == RoomState::Hosting);
    linked_room(&a, &b);
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    wait_trouble(&a, WindowTrouble::OldVersion);
    assert_eq!(a.snap().windows, []);
}

/// The user at `device` does this in the window `id`.
pub(super) fn act(device: &Device, id: ShownId, events: impl IntoIterator<Item = InputEvent>) {
    for event in events {
        device.input().stage.input(id, ShownInput::Event(event));
    }
}

pub(super) fn at(x: i32, y: i32) -> InputEvent {
    InputEvent::MouseMove { x, y }
}

pub(super) fn button(down: bool, x: i32, y: i32) -> InputEvent {
    let button = MouseButton::Left;
    InputEvent::MouseButton { button, down, x, y }
}

/// The key A, whatever it is on that keyboard.
fn key(down: bool) -> InputEvent {
    InputEvent::Key {
        scan_code: 30,
        vk: 65,
        extended: false,
        down,
    }
}

/// The same place, seen from the screen the window is on.
pub(super) fn there(event: InputEvent) -> InputEvent {
    let corner = FakeWindows::AT;
    match event {
        InputEvent::MouseMove { x, y } => at(x + corner.x, y + corner.y),
        InputEvent::MouseButton { button, down, x, y } => InputEvent::MouseButton {
            button,
            down,
            x: x + corner.x,
            y: y + corner.y,
        },
        other => other,
    }
}

/// What was done on `device` by others: moves only where they matter.
fn done(device: &Device) -> Vec<InputEvent> {
    let all = device.input().injector.injected().into_iter();
    all.filter(|e| !matches!(e, InputEvent::MouseMove { .. }))
        .collect()
}

/// Waits until exactly this was done on `device`.
#[track_caller]
pub(super) fn wait_done(device: &Device, events: &[InputEvent]) {
    let events: Vec<_> = events.iter().copied().map(there).collect();
    for _ in 0..200 {
        if done(device) == events {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(done(device), events);
}

fn held(device: &Device) -> usize {
    let held = device.input().injector.held();
    held.keys.len() + held.buttons.len()
}

/// `a` shows a window on `b`. If `visits`, the user of `a` is there with the
/// cursor, as with one mouse for both PCs.
pub(super) fn in_use(visits: bool) -> (Device, Device, WindowId, ShownId) {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    let id = wait_shown(&b, &look(0)).id;
    if visits {
        start_session(&a, &b);
    }
    (a, b, window, id)
}

/// Clicks, the wheel and keys arrive in the window and in their order, for a
/// user of either PC. If something covers it, it comes to the front first.
#[test]
fn a_click_lands_where_it_was_made() {
    for visits in [false, true] {
        let (a, b, _, id) = in_use(visits);
        let wheel = InputEvent::Wheel { dx: 0, dy: -240 };
        let events = [
            button(true, 30, 40),
            button(false, 31, 40),
            wheel,
            key(true),
            key(false),
        ];
        act(&b, id, [at(5, 5)]);
        act(&b, id, events);
        wait_done(&a, &events);
        assert_eq!(a.input().windows.raised(), 1);
        // From now on moves arrive as well.
        act(&b, id, [at(50, 60)]);
        let last = || a.input().injector.injected().last().copied();
        wait_for(|| (last() == Some(there(at(50, 60)))).then_some(()));
        // What was made there does not happen here too.
        let own = b.input().injector.injected().into_iter();
        assert_eq!(
            own.filter(|e| !matches!(e, InputEvent::MouseMove { .. }))
                .count(),
            0
        );
    }
}

/// Moving over it brings nothing to the front, and reaches nothing else.
#[test]
fn a_move_never_raises_a_window() {
    let (a, b, _, id) = in_use(true);
    act(&b, id, (0..20).map(|n| at(n, n)));
    let_it_settle();
    assert_eq!(a.input().windows.raised(), 0);
    assert_eq!(a.input().injector.injected(), []);
}

/// What cannot be reached is not clicked: neither beside the window nor what
/// covers it for good. Nothing of that happens later either.
#[test]
fn nothing_but_the_window_can_be_clicked() {
    let (a, b, _, id) = in_use(false);
    a.input().windows.cover(true);
    act(
        &b,
        id,
        [
            button(true, 30, 40),
            button(false, 30, 40),
            key(true),
            key(false),
        ],
    );
    let access = || b.input().stage.open_ones()[0].access;
    wait_for(|| (access() == ShownAccess::Covered).then_some(()));
    a.input().windows.cover(false);
    let_it_settle();
    assert_eq!(done(&a), []);
    a.clock.advance(Duration::from_millis(3_100));
    wait_for(|| (access() == ShownAccess::Free).then_some(()));
    // The picture is 300 by 200.
    act(&b, id, [button(true, -50, 40), button(false, 900, 900)]);
    wait_done(&a, &[button(true, 0, 40), button(false, 299, 199)]);
}

/// While a button is down the window may move under it: the place is counted
/// from where the window was then.
#[test]
fn dragging_leaves_the_window_behind() {
    let (a, b, _, id) = in_use(false);
    act(&b, id, [button(true, 10, 10)]);
    wait_done(&a, &[button(true, 10, 10)]);
    a.input().windows.cover(true);
    act(&b, id, [at(60, 20), button(false, 70, 30)]);
    wait_done(&a, &[button(true, 10, 10), button(false, 70, 30)]);
    let moves = a.input().injector.injected();
    assert!(moves.contains(&there(at(60, 20))), "{moves:?}");
}

/// Whatever ends the use of a window, no key and no button stays down.
#[test]
fn nothing_stays_down() {
    let hows = [
        "focus",
        "closed",
        "ended",
        "broken",
        "paused",
        "forbidden",
        "own user",
        "hangs",
        "gone",
    ];
    for how in hows {
        for visits in [false, true] {
            let (a, b, window, id) = in_use(visits);
            act(&b, id, [button(true, 10, 10), key(true)]);
            wait_for(|| (held(&a) == 2).then_some(()));
            match how {
                "focus" => b.input().stage.input(id, ShownInput::Release),
                "closed" => b.input().stage.close(id),
                "ended" => a.send(Command::EndWindow(only(&a).id)),
                "broken" => {
                    for (device, peer) in [(&a, b.id()), (&b, a.id())] {
                        let blocked = true;
                        device.send(Command::SimulateBlock { peer, blocked });
                    }
                }
                "paused" => a.send(Command::SetSharingPaused(true)),
                "forbidden" => a.send(Command::SetAllowControl(false)),
                // Not while his hand is on the other PC.
                "own user" if visits => continue,
                "own user" => a.input().capture.own(button(true, 900, 500)),
                "hangs" => {
                    let_it_settle();
                    assert_eq!(held(&a), 2, "it said that they are still down");
                    b.send(Command::Hang(Duration::from_secs(3)));
                    // Five times as fast as the word that is due every 250 ms.
                    let end = std::time::Instant::now() + Duration::from_secs(8);
                    while held(&a) > 0 && std::time::Instant::now() < end {
                        a.clock.advance(Duration::from_millis(500));
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                _ => a.input().windows.close(window),
            }
            let end = std::time::Instant::now() + Duration::from_secs(8);
            while held(&a) > 0 {
                let late = std::time::Instant::now() > end;
                assert!(!late, "{how}, visits: {visits}, {} down", held(&a));
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// The switch for the mouse and keyboard counts here too.
#[test]
fn without_permission_it_is_only_watched() {
    let (a, b, _, id) = in_use(true);
    let access = || b.input().stage.open_ones()[0].access;
    a.send(Command::SetAllowControl(false));
    wait_for(|| (access() == ShownAccess::WatchOnly).then_some(()));
    act(
        &b,
        id,
        [
            button(true, 10, 10),
            button(false, 10, 10),
            key(true),
            key(false),
        ],
    );
    let_it_settle();
    assert_eq!((done(&a), a.input().windows.raised()), (vec![], 0));
    a.send(Command::SetAllowControl(true));
    wait_for(|| (access() == ShownAccess::Free).then_some(()));
    act(&b, id, [button(true, 10, 10), button(false, 10, 10)]);
    wait_done(&a, &[button(true, 10, 10), button(false, 10, 10)]);
}

/// The cursor over there looks as it does over the original.
#[test]
fn the_cursor_looks_as_it_does_there() {
    let (a, b, _, id) = in_use(true);
    let cursor = || b.input().stage.open_ones()[0].cursor;
    a.input().windows.set_cursor(Some(CursorShape::Text));
    act(&b, id, [button(true, 10, 10), button(false, 10, 10)]);
    wait_for(|| (cursor() == CursorShape::Text).then_some(()));
    // Programs hide it while the user types.
    a.input().windows.set_cursor(None);
    let_it_settle();
    assert_eq!(cursor(), CursorShape::Text);
    a.input().windows.set_cursor(Some(CursorShape::Hand));
    wait_for(|| (cursor() == CursorShape::Hand).then_some(()));
}

/// Nobody could bring it back from the taskbar of a PC that is far away.
#[test]
fn a_minimised_window_can_be_brought_back() {
    let (a, b, window, id) = in_use(true);
    a.input().windows.minimize(window, true);
    let state = || b.input().stage.open_ones()[0].state;
    wait_for(|| (state() == ShownState::Minimized).then_some(()));
    b.input().stage.input(id, ShownInput::Restore);
    wait_for(|| (state() == ShownState::Live).then_some(()));
}

/// The window has the focus, as after a click into it.
fn focus(device: &Device, id: ShownId) {
    device.input().stage.input(id, ShownInput::Focus);
}

fn click(x: i32, y: i32) -> [InputEvent; 2] {
    [button(true, x, y), button(false, x, y)]
}

/// The own user of `a` copies something, with the keys that he presses for that.
fn own_copy(a: &Device, text: &[u8]) {
    for down in [true, false] {
        a.input().capture.own(key(down));
    }
    let_it_settle();
    copies(a, ClipboardFormat::Text, text);
    let_it_settle();
    a.clock.advance(Duration::from_millis(3_100));
}

fn pasted(device: &Device) -> Option<Vec<u8>> {
    device.input().clipboard.paste(ClipboardFormat::Text)
}

/// What is copied in the window can be pasted on the PC that shows it, and the
/// other way round. That goes for the user of either PC.
#[test]
fn what_is_copied_in_it_comes_along() {
    for visits in [true, false] {
        let (a, b, _, id) = in_use(visits);
        focus(&b, id);
        act(&b, id, [key(true), key(false)]);
        wait_done(&a, &[key(true), key(false)]);
        // A program needs a moment for that.
        let_it_settle();
        copies(&a, ClipboardFormat::Text, b"from the window");
        wait_paste(&b, ClipboardFormat::Text, b"from the window");
        copies(&b, ClipboardFormat::Text, b"from beside it");
        wait_paste(&a, ClipboardFormat::Text, b"from beside it");
    }
}

/// While the user of the other PC works in the window, he pastes what he has
/// copied. This PC's own user finds his own clipboard again afterwards.
#[test]
fn each_user_keeps_his_own_clipboard() {
    let (a, b, _, id) = in_use(false);
    let text = ClipboardFormat::Text;
    own_copy(&a, b"mine");
    copies(&b, text, b"theirs");
    focus(&b, id);
    act(&b, id, click(10, 10));
    wait_paste(&a, text, b"theirs");
    // Still there after he has read for a while.
    for device in [&a, &b] {
        device.clock.advance(Duration::from_secs(20));
    }
    let_it_settle();
    assert_eq!(pasted(&a).as_deref(), Some(&b"theirs"[..]));
    act(&b, id, [key(true), key(false)]);
    wait_done(
        &a,
        &[
            button(true, 10, 10),
            button(false, 10, 10),
            key(true),
            key(false),
        ],
    );
    let_it_settle();
    copies(&a, text, b"from the window");
    wait_paste(&b, text, b"from the window");
    b.input().stage.input(id, ShownInput::Release);
    wait_paste(&a, text, b"mine");
    assert_eq!(pasted(&b).as_deref(), Some(&b"from the window"[..]));
    // And once more, until this PC's user clicks somewhere himself.
    focus(&b, id);
    act(&b, id, click(20, 20));
    wait_paste(&a, text, b"from the window");
    a.input().away.give_keyboard_back(&a.input().windows);
    a.input().capture.own(button(true, 900, 500));
    a.input().capture.own(button(false, 900, 500));
    wait_paste(&a, text, b"mine");
    // What is copied over there from now on does not come here.
    copies(&b, text, b"something else");
    let_it_settle();
    assert_eq!(pasted(&a).as_deref(), Some(&b"mine"[..]));
}

/// He copies something for himself while the window still has the focus over there. That
/// stays on his clipboard, and the other one finds his own again as soon as he goes on.
#[test]
fn an_own_copy_stays_while_the_window_is_used_from_afar() {
    let (a, b, _, id) = in_use(false);
    let text = ClipboardFormat::Text;
    own_copy(&a, b"mine");
    copies(&b, text, b"theirs");
    focus(&b, id);
    act(&b, id, click(10, 10));
    wait_paste(&a, text, b"theirs");
    // Another program is in front here.
    let notes = open(&a, 2, "Notes");
    a.input().capture.own(at(900, 500));
    let_it_settle();
    a.input().windows.bring_to_front(notes, None);
    for device in [&a, &b] {
        device.clock.advance(Duration::from_secs(20));
    }
    let_it_settle();
    // With a key of a shortcut his own is there again.
    a.input().capture.own(ctrl(true));
    wait_paste(&a, text, b"mine");
    a.input().capture.own(ctrl(false));
    copies(&a, text, b"mine too");
    let_it_settle();
    a.clock.advance(Duration::from_secs(5));
    let_it_settle();
    assert_eq!(pasted(&a).as_deref(), Some(&b"mine too"[..]));
    assert_eq!(pasted(&b).as_deref(), Some(&b"theirs"[..]));
    act(&b, id, [key(true), key(false)]);
    wait_paste(&a, text, b"theirs");
    // Also if nothing was pressed for the copy that Yoink could see.
    copies(&b, text, b"theirs too");
    wait_paste(&a, text, b"theirs too");
    a.input().capture.own(key(true));
    a.input().capture.own(key(false));
    let_it_settle();
    copies(&a, text, b"mine again");
    let_it_settle();
    assert_eq!(pasted(&a).as_deref(), Some(&b"mine again"[..]));
}

fn ctrl(down: bool) -> InputEvent {
    InputEvent::Key {
        scan_code: 0x1D,
        vk: 0xA2,
        extended: false,
        down,
    }
}

/// Somebody reads for a while and then moves on to a link. As long as the window
/// has the focus, that needs no new click.
#[test]
fn it_goes_on_after_a_pause() {
    for visits in [false, true] {
        let (a, b, _, id) = in_use(visits);
        focus(&b, id);
        act(&b, id, click(10, 10));
        wait_done(&a, &click(10, 10));
        a.clock.advance(Duration::from_secs(60));
        let_it_settle();
        act(&b, id, [at(50, 60)]);
        let last = || a.input().injector.injected().last().copied();
        wait_for(|| (last() == Some(there(at(50, 60)))).then_some(()));
        a.input().windows.set_cursor(Some(CursorShape::Hand));
        let cursor = || b.input().stage.open_ones()[0].cursor;
        wait_for(|| (cursor() == CursorShape::Hand).then_some(()));
    }
}

/// The wheel turns what lies under the mouse, without a click before. This PC
/// has its mouse back soon after that.
#[test]
fn the_wheel_needs_no_focus() {
    let (a, b, _, id) = in_use(false);
    a.input().capture.own(at(900, 500));
    let_it_settle();
    let wheel = InputEvent::Wheel { dx: 0, dy: 120 };
    act(&b, id, [at(40, 50), wheel]);
    wait_done(&a, &[wheel]);
    let injected = || a.input().injector.injected();
    assert_eq!(
        injected()[injected().len() - 2..],
        [there(at(40, 50)), wheel]
    );
    let back = CursorCall::Back(Some(PxPoint { x: 900, y: 500 }));
    wait_for(|| (a.input().cursor.calls().last() == Some(&back)).then_some(()));
}

/// The wheel gets there a moment later than the mouse. It waits for that, and what comes
/// after it as well.
#[test]
fn the_wheel_waits_until_it_gets_there() {
    let (a, b, _, id) = in_use(false);
    a.input().windows.set_wheel_late(4);
    let wheel = InputEvent::Wheel { dx: 0, dy: 120 };
    act(&b, id, [at(40, 50), wheel]);
    act(&b, id, click(40, 50));
    let [down, up] = click(40, 50);
    wait_done(&a, &[wheel, down, up]);
    assert_eq!(a.input().windows.wheel_late(), 0);
}

/// With three PCs: a visitor who uses a window of a third PC has no part in the
/// clipboards of the other two.
#[test]
fn a_visitor_in_it_leaves_the_clipboards_alone() {
    let (a, b, c) = three_in_a_row();
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    let id = wait_shown(&b, &look(0)).id;
    own_copy(&a, b"mine");
    copies(&b, ClipboardFormat::Text, b"theirs");
    start_session(&c, &b);
    // He has to be the one who uses that PC, not only be there.
    c.input()
        .capture
        .push_event(CaptureEvent::Input(InputEvent::MouseDelta { dx: 5, dy: 5 }));
    let_it_settle();
    focus(&b, id);
    act(&b, id, click(10, 10));
    wait_done(&a, &click(10, 10));
    let_it_settle();
    assert_eq!(pasted(&a).as_deref(), Some(&b"mine"[..]));
    copies(&a, ClipboardFormat::Text, b"from the window");
    let_it_settle();
    assert_ne!(pasted(&b).as_deref(), Some(&b"from the window"[..]));
}

/// Word that he is taken for a visitor waits behind a picture. What he copies
/// does not, and is his all the same.
#[test]
fn a_copy_may_overtake_a_picture() {
    let (a, b, window, id) = in_use(false);
    b.input().stage.set_busy(true);
    a.input().windows.paint(window, look(1));
    let_it_settle();
    focus(&b, id);
    act(&b, id, click(10, 10));
    wait_done(&a, &click(10, 10));
    let_it_settle();
    copies(&a, ClipboardFormat::Text, b"from the window");
    wait_paste(&b, ClipboardFormat::Text, b"from the window");
    b.input().stage.set_busy(false);
}

/// The user presses the hotkey for windows at `device`.
fn hotkey(device: &Device) {
    device.input().capture.push_event(CaptureEvent::SendWindow);
}

/// There and back with one hotkey: the window in front goes to the other PC, and
/// comes back, whichever of the two is in front then.
#[test]
fn a_hotkey_sends_the_window_in_front() {
    let (a, b) = input_room();
    hotkey(&a);
    wait_trouble(&a, WindowTrouble::NothingInFront);
    let window = open(&a, 1, "Letter");
    a.input().windows.bring_to_front(window, None);
    hotkey(&a);
    assert_eq!(wait_shown(&b, &look(0)).title, "Letter");
    hotkey(&a);
    wait_gone(&b);
    a.wait(|s| s.windows.is_empty());
    hotkey(&a);
    let id = wait_shown(&b, &look(0)).id;
    b.input().stage.set_front(Some(id));
    hotkey(&b);
    wait_gone(&b);
    a.wait(|s| s.windows.is_empty());
}

/// With one mouse for both PCs it is about the window the user looks at: the one
/// in front where his cursor is.
#[test]
fn the_hotkey_counts_where_the_cursor_is() {
    let (a, b) = input_room();
    let here = open(&a, 1, "Letter");
    a.input().windows.bring_to_front(here, None);
    let there = open(&b, 2, "Notes");
    b.input().windows.bring_to_front(there, None);
    start_session(&a, &b);
    hotkey(&a);
    assert_eq!(wait_shown(&a, &look(0)).title, "Notes");
    assert_eq!(b.input().stage.open_ones().len(), 0);
    hotkey(&a);
    wait_gone(&a);
    // One of his own PC goes back there.
    show(&a, here, &b);
    let id = wait_shown(&b, &look(0)).id;
    b.input().stage.set_front(Some(id));
    hotkey(&a);
    wait_gone(&b);
    a.wait(|s| s.windows.is_empty());
}

/// With more than two PCs: the one next to this one, until the user has chosen
/// another.
#[test]
fn the_hotkey_remembers_the_other_pc() {
    let (a, b, c) = three_in_a_row();
    let window = open(&c, 1, "Letter");
    c.input().windows.bring_to_front(window, None);
    hotkey(&c);
    wait_shown(&b, &look(0));
    hotkey(&c);
    wait_gone(&b);
    show(&c, window, &a);
    wait_shown(&a, &look(0));
    hotkey(&c);
    wait_gone(&a);
    hotkey(&c);
    wait_shown(&a, &look(0));
    assert_eq!(b.input().stage.open_ones().len(), 0);
}

/// Nobody there, or somebody who cannot do that.
#[test]
fn the_hotkey_says_why_nothing_happens() {
    let alone = Device::spawn_with_input("alone", vec![monitor("a1", 0, 0, 1920, 1080)]);
    let window = open(&alone, 1, "Letter");
    alone.input().windows.bring_to_front(window, None);
    hotkey(&alone);
    wait_trouble(&alone, WindowTrouble::NoOtherPc);
    let a = Device::spawn_with_input("old-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
    let b = Device::spawn_with_input("old-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
    b.send(Command::SetCapabilities(Capabilities(0b111_1111)));
    a.send(Command::CreateRoom {
        name: "Desk".into(),
    });
    a.wait(|s| s.room == RoomState::Hosting);
    linked_room(&a, &b);
    start_session(&a, &b);
    hotkey(&a);
    wait_trouble(&a, WindowTrouble::OldVersion);
}

/// While the screen is locked there is nothing to use. The window over there
/// says so, and goes on after that.
#[test]
fn a_locked_screen_is_said() {
    for visits in [false, true] {
        let (a, b, window, id) = in_use(visits);
        let access = || b.input().stage.open_ones()[0].access;
        act(&b, id, [button(true, 10, 10), key(true)]);
        wait_for(|| (held(&a) == 2).then_some(()));
        let locked = |event| a.input().session_events.push_event(event);
        locked(SessionEvent::Locked);
        wait_for(|| (access() == ShownAccess::Locked).then_some(()));
        assert_eq!(held(&a), 0);
        let before = done(&a);
        act(&b, id, click(20, 20));
        let_it_settle();
        assert_eq!(done(&a), before);
        locked(SessionEvent::Unlocked);
        wait_for(|| (access() == ShownAccess::Free).then_some(()));
        a.input().windows.paint(window, look(1));
        assert_eq!(wait_shown(&b, &look(1)).id, id);
    }
}

/// The PC with the window has ended it while the connection was broken, or its
/// Yoink has crashed. Once it is back, nobody waits for that window any more.
#[test]
fn a_window_that_does_not_come_back_is_gone_soon() {
    let (a, b, _, _) = in_use(false);
    let block = |blocked: bool| {
        for (device, peer) in [(&a, b.id()), (&b, a.id())] {
            device.send(Command::SimulateBlock { peer, blocked });
        }
    };
    block(true);
    for device in [&a, &b] {
        device.wait(|s| s.windows.iter().any(|w| w.state == SharedWindowState::Away));
    }
    a.send(Command::EndWindow(only(&a).id));
    a.wait(|s| s.windows.is_empty());
    let broke = b.clock.now_ms();
    block(false);
    pass_time(&[&a, &b], || b.input().stage.open_ones().is_empty());
    let waited = b.clock.now_ms() - broke;
    assert!(waited < 30_000, "{waited} ms");
}

/// A picture of one colour, a different one for each `n`.
fn plain(n: u8) -> Picture {
    let mut picture = Picture::new(300, 200).unwrap();
    for pixel in picture.bytes_mut().as_chunks_mut::<4>().0 {
        *pixel = [n, 200 - n, 77, 255];
    }
    picture
}

/// The window looks different all the time, until this is so.
#[track_caller]
fn play(a: &Device, b: &Device, window: WindowId, until: impl Fn(&Shown) -> bool) -> Shown {
    let start = std::time::Instant::now();
    for n in (0..200).cycle() {
        a.input().windows.paint(window, plain(n));
        std::thread::sleep(Duration::from_millis(10));
        let shown = b.input().stage.open_ones().remove(0);
        if until(&shown) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{shown:?}");
    }
    // The last one gets there too.
    a.input().windows.paint(window, plain(200));
    wait_shown(b, &plain(200))
}

/// While much changes the window is shown as a film. When it rests the exact
/// picture is there, and it counts from the last exact one.
#[test]
fn much_change_is_shown_as_a_film() {
    let (a, b, window, _) = in_use(false);
    let shown = || b.input().stage.open_ones().remove(0);
    a.input().windows.set_films(Some(20_000));
    for n in 1..3 {
        a.input().windows.paint(window, plain(n));
        wait_shown(&b, &plain(n));
    }
    assert_eq!(shown().films, 0, "too early");
    play(&a, &b, window, |shown| shown.films > 5);
    wait_for(|| (!shown().filming).then_some(()));
    assert_eq!(shown().picture, Some(plain(200)));
    // It goes on exactly with what is small.
    let before = shown().films;
    let mut small = plain(200);
    small.bytes_mut()[..3].copy_from_slice(&[9, 9, 9]);
    a.input().windows.paint(window, small.clone());
    wait_shown(&b, &small);
    assert_eq!(shown().films, before);
    // The next film begins with the first change.
    a.input().windows.paint(window, plain(7));
    assert!(wait_shown(&b, &plain(7)).films > before);
}

/// When it cannot be a film on either PC, everything is shown exactly.
#[test]
fn it_works_without_films() {
    let many = |shown: &Shown| shown.pictures > 10;
    let (a, b, window, _) = in_use(false);
    assert_eq!(play(&a, &b, window, many).films, 0);
    let (a, b) = input_room();
    a.input().windows.set_films(Some(20_000));
    b.input().stage.set_films(false);
    let window = open(&a, 1, "Letter");
    show(&a, window, &b);
    wait_shown(&b, &look(0));
    assert_eq!(play(&a, &b, window, many).films, 0);
}

/// A film that cannot be shown begins anew, but not again and again.
#[test]
fn a_broken_film_begins_anew_once() {
    let (a, b, window, _) = in_use(false);
    a.input().windows.set_films(Some(20_000));
    let first = play(&a, &b, window, |shown| shown.films > 5);
    b.input().stage.trip();
    let second = play(&a, &b, window, |shown| shown.films > first.films + 5);
    b.input().stage.trip();
    let gone = play(&a, &b, window, |shown| shown.pictures > second.pictures + 5);
    let last = play(&a, &b, window, |shown| shown.pictures > gone.pictures + 10);
    assert_eq!(last.films, gone.films);
}

/// Nobody may be touching a PC whose window is used on another one, but asleep or
/// with its screen off it would draw nothing. While it is locked it may do both.
#[test]
fn it_stays_on_for_its_windows() {
    let (a, b, _, _) = in_use(false);
    let wait_on = |what: StayOn| {
        let on = || a.input().session_events.stays_on();
        wait_for(|| (on() == what).then_some(()));
    };
    wait_on(StayOn::WithScreen);
    assert_eq!(b.input().session_events.stays_on(), StayOn::Nothing);
    a.input().session_events.push_event(SessionEvent::Locked);
    wait_on(StayOn::Nothing);
    a.input().session_events.push_event(SessionEvent::Unlocked);
    wait_on(StayOn::WithScreen);
    a.send(Command::EndWindow(only(&a).id));
    wait_on(StayOn::Nothing);
}

/// The picture has all of a window, but the mouse does not get beyond the screen.
/// A click there brings the window in, and lands where it was made.
#[test]
fn a_window_half_beyond_its_screen_can_be_used() {
    let (a, b, _, id) = in_use(false);
    let windows = &a.input().windows;
    let out = PxPoint {
        x: FakeWindows::SCREEN.x - 100,
        y: 300,
    };
    windows.move_to(out);
    let clicked_at = |corner: PxPoint, (x, y): (i32, i32)| {
        let last = button(false, corner.x + x, corner.y + y);
        wait_for(|| (done(&a).last() == Some(&last)).then_some(()));
    };
    act(&b, id, click(50, 20));
    clicked_at(out, (50, 20));
    // Keys do not care where it is.
    act(&b, id, [key(true), key(false)]);
    wait_for(|| (done(&a).last() == Some(&key(false))).then_some(()));
    act(&b, id, click(200, 20));
    clicked_at(FakeWindows::AT, (200, 20));
}

/// What is not in the picture is said in its bar.
#[test]
fn a_hitch_is_said() {
    let (a, b, _, _) = in_use(false);
    let wait_access = |access: ShownAccess| {
        let now = || b.input().stage.open_ones()[0].access;
        wait_for(|| (now() == access).then_some(()));
    };
    for (hitch, access) in [
        (Some(Hitch::Dialog), ShownAccess::Dialog),
        (Some(Hitch::Covered), ShownAccess::Covered),
        (None, ShownAccess::Free),
    ] {
        a.input().windows.set_hitch(hitch);
        wait_access(access);
    }
    // Whoever only watches has to know that it stands still, but not more.
    a.send(Command::SetAllowControl(false));
    wait_access(ShownAccess::WatchOnly);
    a.input().windows.set_hitch(Some(Hitch::Dialog));
    let_it_settle();
    wait_access(ShownAccess::WatchOnly);
    a.input().windows.set_hitch(Some(Hitch::Covered));
    wait_access(ShownAccess::Covered);
}

/// Whoever sends a window away with the hotkey goes on over there, maybe with the
/// mouse of that PC. The keys he pressed for it do not count as typing.
#[test]
fn after_the_hotkey_the_other_pc_goes_on_at_once() {
    let (a, b) = input_room();
    let window = open(&a, 1, "Letter");
    a.input().windows.bring_to_front(window, None);
    let press = |down| a.input().capture.own(key(down));
    press(true);
    hotkey(&a);
    press(false);
    let id = wait_shown(&b, &look(0)).id;
    act(&b, id, click(20, 20));
    wait_done(&a, &click(20, 20));
    b.input().stage.input(id, ShownInput::Release);
    a.input().windows.cover(false);
    wait_for(|| (!a.input().capture.is_lent()).then_some(()));
    // Somebody who types is not to be disturbed so soon.
    press(true);
    press(false);
    act(&b, id, click(30, 30));
    let_it_settle();
    assert_eq!(done(&a).len(), 2);
    a.clock.advance(Duration::from_millis(500));
    wait_done(&a, &[click(20, 20), click(30, 30)].concat());
}

/// The button in Yoink's own window: that is in front itself, so the window behind it
/// goes, and the next one with the next press. One that is minimised stays.
#[test]
fn the_button_sends_the_window_behind_yoink() {
    let (a, b) = input_room();
    a.send(Command::SendActiveWindow);
    wait_trouble(&a, WindowTrouble::NothingInFront);
    let (first, second) = (open(&a, 1, "Letter"), open(&a, 2, "Table"));
    let hidden = open(&a, 3, "Minimised");
    a.input().windows.minimize(hidden, true);
    a.input().windows.bring_to_front(second, None);
    a.send(Command::SendActiveWindow);
    a.wait(|s| s.windows.iter().any(|w| w.window == Some(second)));
    b.wait(|s| s.windows.len() == 1);
    a.send(Command::SendActiveWindow);
    a.wait(|s| s.windows.iter().any(|w| w.window == Some(first)));
    a.send(Command::SendActiveWindow);
    wait_trouble(&a, WindowTrouble::NothingInFront);
    b.wait(|s| s.windows.len() == 2);
}
