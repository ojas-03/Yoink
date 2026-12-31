//! A PC goes back into its room by itself (ADR 0025).

use yoink_net::discovery::AdvertisedRoom;

use super::*;

/// By then everybody who might have the room was asked, and the next attempt is due.
const LATER: Duration = Duration::from_secs(45);

/// A host and a member that may come back without a question.
fn two() -> (Device, Device) {
    let (a, b) = (host(), Device::spawn("member"));
    join_and_approve(&a, &b, true);
    // Each has the way back on its disk.
    a.wait(|s| s.saved_rooms.iter().any(|r| !r.fallback_hosts.is_empty()));
    b.wait(|s| s.saved_rooms.iter().any(|r| r.auto_rejoin));
    (a, b)
}

/// The network says that `host` has its room open.
fn seen(on: &Device, host: &Device) {
    let s = host.wait(|s| s.room == RoomState::Hosting);
    on.send(Command::SimulateAdvert(AdvertisedRoom {
        protocol_major: 1,
        room_id: s.saved_rooms[0].room_id,
        room_name: "Desk".to_owned(),
        host_name: "host".to_owned(),
        member_count: 1,
        host_fp_prefix: s.this_device.fp_prefix.clone(),
        port: s.listen_port.unwrap(),
    }));
}

/// It is in no room and looks for none, now and later.
fn stays_out(device: &Device) {
    device.wait(|s| s.room == RoomState::Idle && s.looking_for.is_none());
    device.clock.advance(LATER);
    std::thread::sleep(Duration::from_millis(1_500));
    let s = device.snap();
    assert_eq!((s.room, &s.looking_for), (RoomState::Idle, &None));
}

/// In the morning: both were off. The host opens its room again, the member finds it, and
/// nobody is asked for anything.
#[test]
fn switched_off_and_on_they_are_in_their_room_again() {
    let (a, b) = two();
    let room = a.snap().saved_rooms[0].room_id;
    let (a, b) = (a.off(), b.off());
    let b = b.on();
    let s = b.wait(|s| s.looking_for.is_some());
    // It looks like no room at all: one can create or join another one.
    assert_eq!(
        (s.room, s.looking_for.as_deref()),
        (RoomState::Idle, Some("Desk"))
    );
    let a = a.on();
    a.wait(|s| s.looking_for.is_some());
    a.clock.advance(LATER);
    let s = a.wait(|s| s.room == RoomState::Hosting);
    assert_eq!(s.active_room_name.as_deref(), Some("Desk"));
    assert_eq!((s.saved_rooms[0].room_id, &s.looking_for), (room, &None));
    b.clock.advance(LATER);
    seen(&b, &a);
    b.wait(|s| s.room == RoomState::Joined && s.looking_for.is_none());
    a.wait(|s| s.roster.len() == 2 && s.roster.iter().all(|m| m.online));
    for device in [&a, &b] {
        let s = device.snap();
        assert!(s.notices.is_empty() && s.pending_joins.is_empty(), "{s:?}");
    }
}

/// Quitting is not leaving, for a member and for a host with nobody else in the room.
#[test]
fn after_quitting_it_is_back_at_once() {
    let (a, b) = two();
    b.send(Command::LeaveUntilNextStart);
    b.wait(|s| s.room == RoomState::Idle);
    a.wait(|s| s.roster.len() == 1);
    let b = b.off().on();
    b.wait(|s| s.room == RoomState::Joined);
    a.wait(|s| s.roster.len() == 2);

    let alone = host();
    let room = alone.snap().saved_rooms[0].room_id;
    alone.send(Command::LeaveUntilNextStart);
    alone.wait(|s| s.room == RoomState::Idle);
    let alone = alone.off().on();
    let s = alone.wait(|s| s.room == RoomState::Hosting);
    assert_eq!(s.active_room_name.as_deref(), Some("Desk"));
    assert_eq!(s.saved_rooms[0].room_id, room);
}

/// Between leaving and the end of the program it does not turn around.
#[test]
fn whoever_quits_does_not_come_back_before_the_next_start() {
    let (_a, b) = two();
    b.send(Command::LeaveUntilNextStart);
    stays_out(&b);
}

#[test]
fn whoever_has_left_by_hand_stays_out() {
    let (a, b) = two();
    b.send(Command::LeaveRoom);
    b.wait(|s| s.room == RoomState::Idle);
    let b = b.off().on();
    stays_out(&b);
    a.send(Command::LeaveRoom);
    a.wait(|s| s.room == RoomState::Idle);
    stays_out(&a.off().on());
}

#[test]
fn nobody_comes_back_uninvited() {
    let (a, b) = two();
    a.send(Command::RemoveMember { device: b.id() });
    b.wait(|s| s.notices.contains(&Notice::RemovedByHost));
    stays_out(&b.off().on());
    let c = Device::spawn("closed");
    join_and_approve(&a, &c, true);
    c.wait(|s| s.saved_rooms.iter().any(|r| r.auto_rejoin));
    a.send(Command::CloseRoom);
    c.wait(|s| s.notices.contains(&Notice::RoomClosedByHost));
    stays_out(&c.off().on());
    stays_out(&a.off().on());
}

/// Let in for once: coming back would ask the host again, each time.
#[test]
fn let_in_only_once_it_does_not_come_back() {
    let (a, b) = (host(), Device::spawn("once"));
    join_and_approve(&a, &b, false);
    stays_out(&b.off().on());
}

#[test]
fn another_room_or_a_click_ends_the_search() {
    let (a, b) = two();
    let (_a, b) = (a.off(), b.off().on());
    b.wait(|s| s.looking_for.is_some());
    b.send(Command::LeaveRoom);
    stays_out(&b);
    // That holds for the next start, too.
    let b = b.off().on();
    stays_out(&b);

    let (a, b) = two();
    let (_a, b) = (a.off(), b.off().on());
    b.wait(|s| s.looking_for.is_some());
    b.send(Command::CreateRoom {
        name: "Other".into(),
    });
    let s = b.wait(|s| s.room == RoomState::Hosting);
    assert_eq!(s.active_room_name.as_deref(), Some("Other"));
    assert_eq!(s.looking_for, None);
}

/// The connection is lost for good, without anybody having left.
#[test]
fn a_room_that_was_lost_is_looked_for() {
    let a = host();
    // One that cannot take over the room.
    let b = Device::spawn_with_caps("member", Capabilities::LAYOUT);
    join_and_approve(&a, &b, true);
    b.wait(|s| s.saved_rooms.iter().any(|r| r.auto_rejoin));
    let a = a.off();
    b.wait(|s| s.room == RoomState::Reconnecting);
    b.clock.advance(Duration::from_secs(120));
    let s = b.wait(|s| s.room == RoomState::Idle && s.looking_for.as_deref() == Some("Desk"));
    assert!(s.notices.contains(&Notice::DisconnectedTimeout));
    let a = a.on();
    a.clock.advance(LATER);
    seen(&b, &a);
    b.clock.advance(LATER);
    let s = b.wait(|s| s.room == RoomState::Joined);
    // That it was lost is no news any more.
    assert!(!s.notices.contains(&Notice::DisconnectedTimeout));
}
