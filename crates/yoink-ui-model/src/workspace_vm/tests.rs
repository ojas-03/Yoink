#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use yoink_core::{
    PairingCode, ShareRecord, SharedWindow, SharedWindowState, TransferInfo, TrustedPeer,
};
use yoink_layout::{Monitor, MonitorId, PxRect};

use super::*;
use crate::test_support::{cert, device, member, snapshot};

const NOW: u64 = 1_800_000_000;

fn monitor(name: &str, width: i32, height: i32) -> Monitor {
    Monitor {
        id: MonitorId(name.to_owned()),
        rect: PxRect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        },
        scale_percent: 100,
        primary: true,
    }
}

/// "Desk PC" hosts, and "Laptop" is there.
fn hosting() -> Snapshot {
    let mut s = snapshot();
    s.room = RoomState::Hosting;
    s.active_room_name = Some("Desk PC's room".to_owned());
    s.host_pairing_code = PairingCode::parse("896543").ok();
    s.roster = vec![
        member(2, "Laptop", false, true),
        member(1, "Desk PC", true, true),
    ];
    let addrs = [
        "[fe80::1]:47800",
        "127.0.0.1:47800",
        "192.168.1.20:47800",
        "10.0.0.4:47800",
    ];
    s.roster[1].addrs = addrs.map(|at| at.parse().unwrap()).to_vec();
    s.roster[1].monitors = vec![monitor("a", 2560, 1440)];
    s.roster[0].addrs = vec!["192.168.1.24:47800".parse().unwrap()];
    s.roster[0].monitors = vec![monitor("b", 1920, 1080), monitor("c", 1280, 720)];
    s
}

fn view(s: &Snapshot) -> WorkspaceViewModel {
    WorkspaceViewModel::from_snapshot(s, NOW)
}

fn header(s: &Snapshot) -> (String, Tone) {
    let header = HeaderViewModel::from_snapshot(s);
    assert_eq!(header.device, "Desk PC · #11111111");
    (header.state, header.tone)
}

#[test]
fn the_header_says_how_it_stands() {
    let mut s = snapshot();
    assert_eq!(header(&s), ("Not in a room".to_owned(), Tone::Quiet));
    assert_eq!(view(&s).looking_for, None);
    s.looking_for = Some("Desk".to_owned());
    let looking = ("Looking for your room".to_owned(), Tone::Busy);
    assert_eq!(header(&s), looking);
    assert!(view(&s).looking_for.unwrap().contains("“Desk”"));
    s = hosting();
    assert_eq!(
        header(&s),
        ("Hosting · 2 PCs linked".to_owned(), Tone::Good)
    );
    s.roster[0].online = false;
    let alone = ("Hosting · no other PC yet".to_owned(), Tone::Good);
    assert_eq!(header(&s), alone);
    s.settings.sharing_paused = true;
    assert_eq!(header(&s), ("Sharing paused".to_owned(), Tone::Warning));
    assert!(HeaderViewModel::from_snapshot(&s).paused);
    s.settings.sharing_paused = false;
    s.roster[0].online = true;
    s.room = RoomState::Joined;
    let joined = ("Connected · 2 PCs linked".to_owned(), Tone::Good);
    assert_eq!(header(&s), joined);
    s.room = RoomState::Reconnecting;
    assert_eq!(header(&s), ("Reconnecting…".to_owned(), Tone::Warning));
}

/// This PC comes first, wherever it is in the room's own list.
#[test]
fn each_pc_says_what_it_is() {
    let mut s = hosting();
    s.round_trips
        .insert(device(2), Duration::from_micros(1_234));
    let pcs = view(&s).pcs;
    let [this, other] = &pcs[..] else {
        panic!("{pcs:?}");
    };
    assert_eq!(
        (this.name.as_str(), this.state),
        ("Desk PC", "This PC · Host")
    );
    assert_eq!(this.displays, "2560 × 1440");
    assert_eq!(this.cursors, [CursorHere::Mine]);
    assert!(this.toggles.is_empty() && !this.takes_files && !this.can_remove);
    assert_eq!((other.name.as_str(), other.state), ("Laptop", "Connected"));
    assert_eq!(other.id, format!("#{}", cert(2).prefix_hex()));
    assert_eq!(other.displays, "2 displays");
    assert_eq!(other.address.as_deref(), Some("192.168.1.24"));
    assert_eq!(other.round_trip.as_deref(), Some("1.2 ms"));
    assert_eq!(other.cursors, []);
    assert!(other.takes_files && other.can_show_window && other.can_remove);
    let labels: Vec<_> = other.toggles.iter().map(|t| (t.label, t.enabled)).collect();
    let wanted = [
        "Control mouse & keyboard",
        "Share clipboard",
        "Send files to this PC",
        "Show windows on each screen",
    ];
    assert_eq!(labels, wanted.map(|label| (label, true)));
    // From 10 ms on nobody needs the fraction.
    s.round_trips
        .insert(device(2), Duration::from_micros(23_600));
    assert_eq!(view(&s).pcs[1].round_trip.as_deref(), Some("24 ms"));
    s.roster[0].online = false;
    let gone = &view(&s).pcs[1];
    assert_eq!((gone.state, gone.tone), ("Offline", Tone::Quiet));
    assert!(!gone.takes_files && !gone.can_show_window && gone.can_remove);
}

#[test]
fn a_cursor_is_where_it_is() {
    let mut s = hosting();
    let on = |s: &Snapshot| {
        let pcs = view(s).pcs;
        (pcs[0].cursors.clone(), pcs[1].cursors.clone())
    };
    let from = || CursorHere::From("Laptop".to_owned());
    assert_eq!(on(&s), (vec![CursorHere::Mine], vec![]));
    assert!(!view(&s).can_take_back);
    s.control = ControlState::Controlling(device(2));
    assert_eq!(on(&s), (vec![], vec![CursorHere::Mine]));
    assert!(view(&s).can_take_back);
    s.control = ControlState::ControlledBy(device(2));
    assert_eq!(on(&s), (vec![CursorHere::Mine, from()], vec![]));
    s.control = ControlState::Mutual {
        controlling: device(2),
        controlled_by: device(2),
    };
    assert_eq!(on(&s), (vec![from()], vec![CursorHere::Mine]));
}

/// Two PCs with the same name are told apart, also where only the name is said.
#[test]
fn twins_are_told_apart() {
    let mut s = hosting();
    let mut twin = member(5, "laptop", false, true);
    twin.display_disambiguator = Some(device(5).short_hex());
    s.roster[0].display_disambiguator = Some(device(2).short_hex());
    s.roster.push(twin);
    s.control = ControlState::ControlledBy(device(5));
    s.original_host = Some(device(5));
    let pcs = view(&s).pcs;
    let names: Vec<_> = pcs.iter().map(|pc| pc.name.as_str()).collect();
    assert_eq!(
        names,
        ["Desk PC", "Laptop (#02020202)", "laptop (#05050505)"]
    );
    let visitor = CursorHere::From("laptop (#05050505)".to_owned());
    assert_eq!(pcs[0].cursors, [CursorHere::Mine, visitor]);
    let made: Vec<_> = pcs.iter().map(|pc| pc.made_room).collect();
    assert_eq!(made, [false, false, true]);
}

/// The page says which hotkey undoes what is going on, as it is set.
#[test]
fn the_hotkey_that_helps_now() {
    let mut s = hosting();
    let hint = |s: &Snapshot| view(s).control_hint.unwrap_or_default();
    assert_eq!(hint(&s), "");
    s.cursor_locked = true;
    let locked = "The cursor stays on this PC. Press ctrl+alt+l to unlock it.";
    assert_eq!(hint(&s), locked);
    s.control = ControlState::Controlling(device(2));
    let away = "Press ctrl+alt+shift+h to bring the mouse and keyboard back to this PC.";
    assert_eq!(hint(&s), away);
    s.settings.panic_hotkey = yoink_core::Hotkey::parse("ctrl+f12").unwrap();
    s.control = ControlState::ControlledBy(device(2));
    let visited = "Press ctrl+f12 to take this PC's mouse and keyboard back.";
    assert_eq!(hint(&s), visited);
}

#[test]
fn the_card_of_the_room() {
    let mut s = snapshot();
    assert_eq!(view(&s).room, None);
    s = hosting();
    let card = view(&s).room.unwrap();
    assert_eq!(card.title, "Desk PC's room");
    assert_eq!(card.place.as_deref(), Some("192.168.1.20:47800"));
    assert_eq!((card.state, card.can_close), ("Hosting", true));
    assert_eq!(card.code.as_deref(), Some("896 543"));
    // Never in a log.
    assert!(!format!("{card:?}").contains("896"));
    s.next_host = Some(device(2));
    let hint = view(&s).room.unwrap().leave_hint;
    assert_eq!(
        hint.as_deref(),
        Some("If you leave, Laptop hosts the room.")
    );
    s.room = RoomState::Joined;
    (s.roster[0].is_host, s.roster[1].is_host) = (true, false);
    let card = view(&s).room.unwrap();
    assert_eq!(card.place.as_deref(), Some("Hosted by Laptop"));
    assert_eq!(
        (card.code, card.leave_hint, card.can_close),
        (None, None, false)
    );
}

/// Files go to the only other PC. With several of them the user has to say to which.
#[test]
fn the_zone_says_where_files_go() {
    let mut s = snapshot();
    assert_eq!(view(&s).zone_target, None);
    assert!(view(&s).zone.contains("Once another PC is in the room"));
    s = hosting();
    assert_eq!(view(&s).zone_target, Some(device(2)));
    assert!(view(&s).zone.ends_with("directly to Laptop."));
    s.roster.push(member(3, "Tablet", false, true));
    assert_eq!(view(&s).zone_target, None);
    assert!(view(&s).zone.contains("onto one of the PCs above"));
    let files = |s: &mut Snapshot, n: u8, allow_files: bool| {
        let perms = DevicePermissions {
            allow_files,
            ..DevicePermissions::default()
        };
        s.settings.per_device.insert(device(n), perms);
    };
    files(&mut s, 3, false);
    assert_eq!(view(&s).zone_target, Some(device(2)));
    files(&mut s, 2, false);
    assert_eq!(view(&s).zone_target, None);
    assert!(view(&s).zone.starts_with("No other PC takes files"));
}

fn transfer(id: u64, state: TransferState) -> TransferInfo {
    TransferInfo {
        id,
        peer: device(2),
        direction: ShareDirection::Out,
        name: "docs/release-notes.pdf".to_owned(),
        file: 1,
        files: 1,
        done: 1_048_576,
        total: 4_194_304,
        bytes_per_sec: 0,
        failed: 0,
        left_out: 0,
        ahead: false,
        waiting: false,
        running_ms: 100,
        state,
    }
}

/// Windows that are away and files under way come first, then what is over, the newest
/// first. Files that are only brought along are nobody's business.
#[test]
fn what_went_from_one_to_the_other() {
    let mut s = hosting();
    assert_eq!(view(&s).handoffs, []);
    s.windows = vec![SharedWindow {
        id: 7,
        peer: device(2),
        direction: ShareDirection::Out,
        window: None,
        title: "Letter".to_owned(),
        state: SharedWindowState::Live,
    }];
    let ahead = TransferInfo {
        ahead: true,
        ..transfer(2, TransferState::Running)
    };
    let over = TransferState::Ended(TransferEnd::Finished);
    s.transfers = vec![
        transfer(1, TransferState::Running),
        ahead,
        transfer(3, over),
    ];
    let record = |direction, peer, what, total_bytes, ago| ShareRecord {
        direction,
        peer: device(peer),
        what,
        total_bytes,
        unix_secs: NOW - ago,
    };
    let files = |name: &str, files, end| ShareKind::Files {
        name: name.to_owned(),
        files,
        end,
    };
    s.trusted_peers = vec![TrustedPeer {
        device_id: device(5),
        cert_fp: cert(5),
        name: "Tablet".to_owned(),
        paired_unix_secs: 0,
        remember_for_rooms: true,
    }];
    s.activity = vec![
        record(
            ShareDirection::Out,
            2,
            files("design.fig", 1, TransferEnd::Finished),
            13_002_342,
            20,
        ),
        record(
            ShareDirection::In,
            2,
            files("a.txt", 3, TransferEnd::LinkLost),
            900,
            61,
        ),
        // One that has left is still known by its name.
        record(
            ShareDirection::In,
            5,
            ShareKind::Clipboard(vec![1, 4]),
            12,
            120,
        ),
        record(
            ShareDirection::Out,
            2,
            ShareKind::Clipboard(vec![4]),
            12,
            7_300,
        ),
        record(
            ShareDirection::Out,
            2,
            ShareKind::Clipboard(vec![7, 0]),
            12,
            5,
        ),
    ];
    let shown: Vec<_> = view(&s)
        .handoffs
        .into_iter()
        .map(|h| (h.title, h.detail, h.state))
        .collect();
    let quiet = |text: &str| HandoffState::Over(text.to_owned(), Tone::Quiet);
    let wanted = [
        (
            "Letter",
            "Shown on Laptop",
            HandoffState::Away(7, "Bring back"),
        ),
        (
            "release-notes.pdf",
            "To Laptop · 1.0 MB of 4.0 MB",
            HandoffState::Running(1, 0.25),
        ),
        (
            "design.fig",
            "To Laptop · 12.4 MB",
            HandoffState::Over("Done".to_owned(), Tone::Good),
        ),
        (
            "3 files",
            "From Laptop · 900 B",
            HandoffState::Over("Not complete".to_owned(), Tone::Warning),
        ),
        ("Copied text", "From Tablet", quiet("2 min ago")),
        ("Copied picture", "Shared with Laptop", quiet("2 h ago")),
        ("Copied files", "Shared with Laptop", quiet("just now")),
    ];
    let wanted = wanted.map(|(title, detail, state)| (title.to_owned(), detail.to_owned(), state));
    assert_eq!(shown, wanted);
}

/// The page is for the latest things.
#[test]
fn old_things_fall_off_the_list() {
    let mut s = hosting();
    let record = ShareRecord {
        direction: ShareDirection::In,
        peer: device(2),
        what: ShareKind::Clipboard(vec![1]),
        total_bytes: 1,
        unix_secs: NOW,
    };
    s.activity = vec![record; 40];
    assert_eq!(view(&s).handoffs.len(), LATEST);
}
