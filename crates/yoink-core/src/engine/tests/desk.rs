//! Any PC can arrange the desk, and the one that others connect to keeps it (ADR 0027).

use yoink_layout::{DiagramPoint, Layout, Side};

use super::*;

/// Three PCs side by side, all of them online.
fn three() -> [Device; 3] {
    let screen = |name: &str| vec![monitor(name, 0, 0, 1_920, 1_080)];
    let host = host_with(screen("h"));
    let first = Device::spawn_with_displays("first", screen("a"));
    let second = Device::spawn_with_displays("second", screen("b"));
    join_and_approve(&host, &first, false);
    join_and_approve(&host, &second, false);
    for device in [&host, &first, &second] {
        device.wait(|s| s.layout.positions.len() == 3);
    }
    [host, first, second]
}

/// The first one on the far left, joined to the host.
fn moved(device: &Device, host: &Device) -> (u64, Layout) {
    let mut layout = device.snap().layout.clone();
    let place = DiagramPoint { x: -500.0, y: 0.0 };
    layout.positions.insert(layout_device(device.id()), place);
    let (own, other) = (device.id(), host.id());
    let way = link(1, own, "a", Side::Right, other, "h", Side::Left);
    layout.links = vec![way];
    (layout.revision, layout)
}

#[test]
fn every_pc_can_move_the_others() {
    let [host, first, second] = three();
    for device in [&host, &first, &second] {
        assert!(device.wait(|s| s.can_arrange).can_arrange);
    }
    let (base_revision, layout) = moved(&first, &host);
    first.send(Command::ReplaceLayout {
        base_revision,
        layout: layout.clone(),
    });
    for device in [&host, &first, &second] {
        let now = device.wait(|s| !s.layout.links.is_empty());
        assert_eq!(now.layout.revision, base_revision + 1);
        assert_eq!(now.layout.positions, layout.positions);
    }
    // It is kept like any other.
    host.send(Command::LeaveRoom);
    first.wait(|s| s.room == RoomState::Hosting && s.layout.links.len() == 1);
}

/// It was changed at the same moment, or it cannot be: whoever asked hears of that and has
/// what the room has.
#[test]
fn a_change_that_the_room_does_not_take_is_answered() {
    let [host, first, _second] = three();
    let (base_revision, layout) = moved(&first, &host);
    let refused = |s: &Snapshot| s.notices.contains(&Notice::LayoutUpdateRejected);
    first.send(Command::ReplaceLayout {
        base_revision: base_revision - 1,
        layout: layout.clone(),
    });
    let after = first.wait(refused);
    assert_eq!(after.layout.revision, base_revision);
    assert!(after.layout.links.is_empty());
    first.send(Command::DismissNotice { index: 0 });
    first.wait(|s| !refused(s));
    // One edge that leads to two PCs.
    let mut twice = layout.clone();
    twice.links.extend(layout.links.clone());
    twice.links[1].id = yoink_layout::LinkId(2);
    first.send(Command::ReplaceLayout {
        base_revision,
        layout: twice,
    });
    first.wait(refused);
    assert!(!refused(&host.snap()));
    // The next one that is right is taken.
    first.send(Command::ReplaceLayout {
        base_revision,
        layout,
    });
    host.wait(|s| s.layout.links.len() == 1);
}

/// A Yoink that does not know of this is not asked, and the page says so.
#[test]
fn an_older_host_keeps_it_to_itself() {
    let old = Capabilities(!Capabilities::ARRANGE.0);
    let screen = |name: &str| vec![monitor(name, 0, 0, 1_920, 1_080)];
    let host = Device::spawn_with_displays("host", screen("h"));
    host.send(Command::SetCapabilities(old));
    host.send(Command::CreateRoom {
        name: "Desk".into(),
    });
    host.wait(|s| s.room == RoomState::Hosting);
    let first = Device::spawn_with_displays("first", screen("a"));
    join_and_approve(&host, &first, false);
    let joined = first.wait(|s| s.layout.positions.len() == 2);
    assert!(!joined.can_arrange && host.snap().can_arrange);
    let (base_revision, layout) = moved(&first, &host);
    first.send(Command::ReplaceLayout {
        base_revision,
        layout,
    });
    first.send(Command::SetSharingPaused(true));
    let after = first.wait(|s| s.settings.sharing_paused);
    assert_eq!(after.layout.revision, base_revision);
    assert!(!after.notices.contains(&Notice::LayoutUpdateRejected));
}

/// Where the others find it, for whoever has to type that in. In no room nobody needs it.
#[test]
fn it_knows_its_own_address() {
    let host = Device::spawn("host");
    assert_eq!(host.snap().this_device.address, None);
    host.send(Command::CreateRoom {
        name: "Desk".into(),
    });
    let own = yoink_net::own_address();
    host.wait(|s| s.room == RoomState::Hosting && s.this_device.address == own);
    host.send(Command::LeaveRoom);
    host.wait(|s| s.room == RoomState::Idle && s.this_device.address.is_none());
}

/// A PC that is known needs no code, also when it is chosen by its address.
#[test]
fn a_pc_that_is_known_needs_no_code_by_address() {
    let host = host_with(vec![monitor("h", 0, 0, 1_920, 1_080)]);
    let member = Device::spawn_with_displays("member", vec![monitor("m", 0, 0, 1_920, 1_080)]);
    join_and_approve(&host, &member, true);
    member.send(Command::LeaveRoom);
    member.wait(|s| s.room == RoomState::Idle);
    member.send(Command::JoinRoom {
        target: host.address(),
        code: None,
    });
    member.wait(|s| s.room == RoomState::Joined);
    assert!(
        !member
            .snap()
            .notices
            .contains(&Notice::AuthenticationRequired)
    );
    host.wait(|s| s.roster.iter().filter(|m| m.online).count() == 2);
}

/// One that is not known is asked as ever, only a moment later.
#[test]
fn one_that_is_not_known_is_asked_as_ever() {
    let host = host();
    let joiner = Device::spawn("joiner");
    joiner.send(Command::JoinRoom {
        target: host.address(),
        code: None,
    });
    joiner.wait(|s| s.notices.contains(&Notice::AuthenticationRequired));
    // A wrong address says the same; typing the code then fails as unreachable as ever.
    joiner.send(Command::LeaveRoom);
    joiner.wait(|s| s.room == RoomState::Idle);
    joiner.send(Command::JoinRoom {
        target: RoomTarget::Address("127.0.0.1:9".parse().unwrap()),
        code: None,
    });
    joiner.wait(|s| {
        s.notices
            .iter()
            .filter(|n| **n == Notice::AuthenticationRequired)
            .count()
            == 2
    });
}

/// The code for a new PC is read at every PC of the room, and is always the one of now.
#[test]
fn every_pc_shows_the_code() {
    let [host, first, second] = three();
    let same = |device: &Device| {
        let now = host.code();
        device.wait(|s| s.host_pairing_code.as_ref() == Some(&now));
    };
    same(&first);
    same(&second);
    let RoomTarget::Address(at) = host.address() else {
        panic!("an address")
    };
    assert_eq!(first.snap().host_address, Some(at));
    assert_eq!(host.snap().host_address, None);
    // Used up, there is another one, and everybody hears of it.
    let before = host.code();
    let third = Device::spawn("third");
    third.send(Command::JoinRoom {
        target: host.address(),
        code: first.snap().host_pairing_code.clone(),
    });
    host.wait(|s| !s.pending_joins.is_empty());
    host.wait(|s| s.host_pairing_code.as_ref() != Some(&before));
    same(&first);
    same(&second);
    // The code alone does not let it in: it waits for the host, and hears none itself.
    assert_eq!(host.snap().roster.len(), 3);
    assert_eq!(third.snap().room, RoomState::Joining);
    assert_eq!(third.snap().host_pairing_code, None);
    // Out of the room there is nothing left of it.
    first.send(Command::LeaveRoom);
    let out = first.wait(|s| s.room == RoomState::Idle);
    assert!(out.host_pairing_code.is_none() && out.host_address.is_none());
}

/// A Yoink that does not know of this is told nothing, and everything else goes on.
#[test]
fn an_older_member_is_told_no_code() {
    let host = host_with(vec![monitor("h", 0, 0, 1_920, 1_080)]);
    let old = Device::spawn_with_displays("old", vec![monitor("o", 0, 0, 1_920, 1_080)]);
    old.send(Command::SetCapabilities(Capabilities(
        !Capabilities::CODE.0,
    )));
    join_and_approve(&host, &old, false);
    old.wait(|s| s.layout.positions.len() == 2);
    host.send(Command::SetSharingPaused(true));
    old.wait(|s| s.roster.iter().any(|m| m.sharing_paused));
    assert_eq!(old.snap().host_pairing_code, None);
}
