//! Windows that are shown on another PC: engines with real connections. The
//! windows and the screens they are shown on are made up.

use yoink_media::Picture;
use yoink_platform::{ShownState, WindowId};
use yoink_testkit::windows::Shown;

use super::files::pass_time;
use super::*;
use crate::contract::{ShareDirection, SharedWindow, SharedWindowState, WindowTrouble};
use crate::persistence::DevicePermissions;

/// A picture that looks different for every `n`, and mostly like the others.
fn look(n: u32) -> Picture {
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

fn open(device: &Device, id: u64, title: &str) -> WindowId {
    device.input().windows.open(id, title, look(0))
}

fn show(from: &Device, window: WindowId, to: &Device) {
    let on = to.id();
    from.send(Command::ShowWindow { window, on });
}

/// Waits until `device` shows exactly this in one of its windows.
#[track_caller]
fn wait_shown(device: &Device, picture: &Picture) -> Shown {
    let open = || device.input().stage.open_ones().into_iter();
    wait_for(|| open().find(|shown| shown.picture.as_ref() == Some(picture)))
}

#[track_caller]
fn wait_gone(device: &Device) {
    wait_for(|| device.input().stage.open_ones().is_empty().then_some(()));
    device.wait(|s| s.windows.is_empty());
}

fn only(device: &Device) -> SharedWindow {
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

fn allow_windows(this: &Device, other: &Device, allow_windows: bool) {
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

/// Why windows are not shown, as `device`'s user was told.
fn troubles(device: &Device) -> Vec<WindowTrouble> {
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

/// Four at a time. What cannot be shown says so, and costs nobody anything.
#[test]
fn what_cannot_be_shown_says_so() {
    let (a, b) = input_room();
    for id in 1..=5 {
        let window = open(&a, id, "Letter");
        show(&a, window, &b);
    }
    wait_trouble(&a, WindowTrouble::TooMany);
    for device in [&a, &b] {
        device.wait(|s| s.windows.len() == 4);
    }
    // One that is gone already.
    a.input().windows.close(WindowId(4));
    for device in [&a, &b] {
        device.wait(|s| s.windows.len() == 3);
    }
    show(&a, WindowId(4), &b);
    wait_trouble(&a, WindowTrouble::Closed);
    // The other PC cannot open one.
    b.input().stage.refuse();
    show(&a, WindowId(5), &b);
    wait_trouble(&a, WindowTrouble::Refused);
    assert_eq!(a.snap().windows.len(), 3);
    a.send(Command::SetSharingPaused(true));
    show(&a, WindowId(5), &b);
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
            for device in [from, to] {
                assert_eq!(device.snap().windows.len(), 1);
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
