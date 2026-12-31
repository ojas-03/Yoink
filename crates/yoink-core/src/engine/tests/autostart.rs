//! A PC whose Yoink was started by Windows, maybe with nobody in front of it.

use yoink_platform::StartState;
use yoink_testkit::autostart::FakeAutostart;

use super::*;

/// `b` was switched on again, and Windows has started its Yoink. Then it joins the room.
fn switched_on(b: Device, a: &Device) -> Device {
    let b = b.restart_as(|config| config.by_windows = true);
    linked_room(a, &b);
    b
}

/// Whether the cursor of `a` gets into `b`.
fn gets_in(a: &Device, b: &Device) -> bool {
    a.send(Command::SimulateCrossing {
        target: b.id(),
        entry: PxPoint { x: 2_000, y: 100 },
        at: PxPoint { x: 1_919, y: 100 },
    });
    let refused = |s: &Snapshot| {
        let mut all = s.notices.iter();
        all.any(|n| matches!(n, Notice::ControlRefused { .. }))
    };
    let s = a.wait(|s| s.control == ControlState::Controlling(b.id()) || refused(s));
    s.control == ControlState::Controlling(b.id())
}

fn alone() -> (Device, Device) {
    let a = Device::spawn_with_input("start-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
    a.send(Command::CreateRoom {
        name: "Desk".into(),
    });
    a.wait(|s| s.room == RoomState::Hosting);
    let b = Device::spawn_with_input("start-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
    b.wait(|s| s.settings.allow_control);
    (a, b)
}

/// Nobody gets in before somebody here has allowed it. That is said, and holds until the
/// next time.
#[test]
fn started_by_windows_it_lets_nobody_in() {
    let (a, b) = alone();
    let b = switched_on(b, &a);
    let s = b.wait(|s| s.notices.contains(&Notice::OthersKeptOut));
    assert!(!s.settings.allow_control && !s.settings.open_after_start);
    assert!(!gets_in(&a, &b));
    b.send(Command::SetAllowControl(true));
    let s = b.wait(|s| s.settings.allow_control);
    assert!(!s.notices.contains(&Notice::OthersKeptOut));
    a.clock.advance(Duration::from_secs(10));
    wait_for(|| gets_in(&a, &b).then_some(()));
    let b = b.restart_as(|config| config.by_windows = true);
    b.wait(|s| !s.settings.allow_control);
}

/// What is said after that stays as long as it should: each notice has its own time.
#[test]
fn a_notice_that_is_over_takes_no_other_with_it() {
    let (_a, b) = alone();
    let b = b.restart_as(|config| config.by_windows = true);
    b.wait(|s| s.notices == [Notice::OthersKeptOut]);
    b.clock.advance(Duration::from_secs(5));
    // Nobody is there to be shown the code.
    b.send(Command::JoinRoom {
        target: RoomTarget::Address("127.0.0.1:9".parse().unwrap()),
        code: None,
    });
    b.wait(|s| s.notices.len() == 2);
    b.send(Command::SetAllowControl(true));
    b.wait(|s| s.notices == [Notice::AuthenticationRequired]);
    std::thread::sleep(Duration::from_millis(1_300));
    assert_eq!(b.snap().notices, [Notice::AuthenticationRequired]);
    b.clock.advance(Duration::from_secs(4));
    b.wait(|s| s.notices.is_empty());
}

/// If its user wants that, others get in at once, each time from then on.
#[test]
fn it_lets_others_in_when_told_to() {
    let (a, b) = alone();
    b.send(Command::SetOpenAfterStart(true));
    b.wait(|s| s.settings.open_after_start);
    let b = switched_on(b, &a);
    let s = b.wait(|s| s.settings.open_after_start);
    assert!(s.settings.allow_control);
    assert!(!s.notices.contains(&Notice::OthersKeptOut));
    assert!(gets_in(&a, &b));
}

/// Whoever turns that on while others are still kept out means now as well.
#[test]
fn turned_on_later_it_counts_at_once() {
    let (a, b) = alone();
    let b = switched_on(b, &a);
    b.wait(|s| !s.settings.allow_control);
    b.send(Command::SetOpenAfterStart(false));
    let_it_settle();
    assert!(!b.snap().settings.allow_control);
    b.send(Command::SetOpenAfterStart(true));
    let s = b.wait(|s| s.settings.allow_control);
    assert!(!s.notices.contains(&Notice::OthersKeptOut));
    assert!(gets_in(&a, &b));
}

/// Started by hand it is as it was left, also after Windows had started it once.
#[test]
fn started_by_hand_it_is_as_it_was() {
    let (_a, b) = alone();
    let b = b.restart_as(|config| config.by_windows = true);
    b.wait(|s| !s.settings.allow_control);
    let b = b.restart();
    b.wait(|s| s.settings.allow_control);
    b.send(Command::SetAllowControl(false));
    b.wait(|s| !s.settings.allow_control);
    // Then there is nothing to say either.
    let b = b.restart_as(|config| config.by_windows = true);
    let_it_settle();
    let s = b.snap();
    assert!(!s.settings.allow_control && !s.notices.contains(&Notice::OthersKeptOut));
}

/// Windows keeps the switch. What it says counts, whoever has changed it.
#[test]
fn windows_keeps_the_switch() {
    let windows = FakeAutostart::default();
    let ask = |device: Device| {
        let windows = windows.clone();
        device.restart_as(|config| config.autostart = Some(Arc::new(windows)))
    };
    let device = ask(Device::spawn("starts"));
    let is = |device: &Device, state| device.wait(|s| s.settings.start_with_windows == state);
    is(&device, StartState::Off);
    device.send(Command::SetStartWithWindows(true));
    is(&device, StartState::On);
    let device = ask(device);
    is(&device, StartState::On);
    // Somebody has deleted it in Windows.
    windows.say(StartState::Off);
    let device = ask(device);
    is(&device, StartState::Off);
    windows.refuse();
    device.send(Command::SetStartWithWindows(true));
    device.wait(|s| s.notices.contains(&Notice::StartNotChanged));
    is(&device, StartState::Off);
    windows.say(StartState::NotFromHere);
    is(&ask(device), StartState::NotFromHere);
}
