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

fn view(s: &Snapshot) -> PcsViewModel {
    PcsViewModel::from_snapshot(s, NOW)
}

fn header(s: &Snapshot) -> (String, Tone) {
    let header = HeaderViewModel::from_snapshot(s);
    (header.state, header.tone)
}

#[test]
fn the_header_says_how_it_stands() {
    let says = |s: &Snapshot, text: &str, tone| {
        assert_eq!(header(s), (text.to_owned(), tone));
    };
    let mut s = snapshot();
    says(&s, "Not connected", Tone::Quiet);
    assert_eq!(view(&s).looking_for, None);
    s.looking_for = Some("Desk".to_owned());
    says(&s, "Looking for your PCs…", Tone::Busy);
    assert!(view(&s).looking_for.unwrap().contains("“Desk”"));
    s.room = RoomState::Joining;
    says(&s, "Connecting…", Tone::Busy);
    s = hosting();
    says(&s, "Connected to Laptop", Tone::Good);
    s.roster[0].online = false;
    says(&s, "No other PC here yet", Tone::Quiet);
    s.settings.sharing_paused = true;
    says(&s, "Sharing paused", Tone::Warning);
    assert!(HeaderViewModel::from_snapshot(&s).paused);
    s.settings.sharing_paused = false;
    s.roster[0].online = true;
    s.roster.push(member(3, "Tablet", false, true));
    s.room = RoomState::Joined;
    says(&s, "Connected to 2 PCs", Tone::Good);
    s.room = RoomState::Reconnecting;
    says(&s, "Connection lost, trying again…", Tone::Warning);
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
    assert_eq!((this.name.as_str(), this.state), ("Desk PC", "This PC"));
    assert_eq!(this.about, "This PC · 2560 × 1440");
    assert_eq!(this.cursors, [CursorHere::Mine]);
    assert!(this.toggles.is_empty() && !this.takes_files && !this.can_remove);
    assert_eq!((other.name.as_str(), other.state), ("Laptop", "Connected"));
    assert_eq!(other.id, format!("#{}", cert(2).prefix_hex()));
    assert_eq!(other.about, "Connected, 1.2 ms · 2 displays");
    assert_eq!(other.cursors, []);
    assert!(other.takes_files && other.can_show_window && other.can_remove);
    let labels: Vec<_> = other.toggles.iter().map(|t| (t.label, t.enabled)).collect();
    assert_eq!(labels, PermissionKind::ALL.map(|kind| (kind.label(), true)));
    // From 10 ms on nobody needs the fraction.
    s.round_trips
        .insert(device(2), Duration::from_micros(23_600));
    assert!(view(&s).pcs[1].about.contains(", 24 ms ·"));
    s.roster[0].online = false;
    let gone = &view(&s).pcs[1];
    assert_eq!((gone.state, gone.tone), ("Not here now", Tone::Quiet));
    assert_eq!(gone.about, "Not here now");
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
    assert_eq!(view(&s).now, None);
    s.control = ControlState::Controlling(device(2));
    assert_eq!(on(&s), (vec![], vec![CursorHere::Mine]));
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
    let pcs = view(&s).pcs;
    let names: Vec<_> = pcs.iter().map(|pc| pc.name.as_str()).collect();
    assert_eq!(
        names,
        ["Desk PC", "Laptop (#02020202)", "laptop (#05050505)"]
    );
    let visitor = CursorHere::From("laptop (#05050505)".to_owned());
    assert_eq!(pcs[0].cursors, [CursorHere::Mine, visitor]);
}

/// What is so right now, and which keys end it, as they are set.
#[test]
fn what_is_so_now_and_what_ends_it() {
    let mut s = hosting();
    let says = |s: &Snapshot, text: &str, undo| {
        let text = text.to_owned();
        assert_eq!(view(s).now, Some(Now { text, undo }));
    };
    s.cursor_locked = true;
    let locked = "The cursor stays on this PC. ctrl+alt+l lets it go again.";
    says(&s, locked, Undo::LetGo);
    s.settings.panic_hotkey = yoink_core::Hotkey::parse("ctrl+f12").unwrap();
    s.control = ControlState::Controlling(device(2));
    let away = "Your mouse and keyboard are on Laptop. ctrl+f12 brings them back.";
    says(&s, away, Undo::TakeBack);
    let visited = "Laptop is using this PC's mouse and keyboard.";
    s.control = ControlState::ControlledBy(device(2));
    says(&s, visited, Undo::TakeBack);
    s.control = ControlState::Mutual {
        controlling: device(2),
        controlled_by: device(2),
    };
    says(&s, visited, Undo::TakeBack);
}

#[test]
fn what_holds_them_together() {
    let mut s = snapshot();
    assert_eq!(view(&s).connection, None);
    s = hosting();
    let all = view(&s).connection.unwrap();
    assert_eq!(all.about, "New PCs connect to this one.");
    assert_eq!(all.address.as_deref(), Some("192.168.1.20"));
    assert_eq!(all.code.as_deref(), Some("896 543"));
    assert!(all.can_end && !all.joining);
    // Never in a log.
    assert!(!format!("{all:?}").contains("896"));
    s.next_host = Some(device(2));
    let about = view(&s).connection.unwrap().about;
    let wanted = "New PCs connect to this one. When it leaves, Laptop takes over.";
    assert_eq!(about, wanted);
    s.roster[1].addrs = vec!["192.168.1.20:5000".parse().unwrap()];
    let address = view(&s).connection.unwrap().address;
    assert_eq!(address.as_deref(), Some("192.168.1.20:5000"));
    s.room = RoomState::Joined;
    (s.roster[0].is_host, s.roster[1].is_host) = (true, false);
    let all = view(&s).connection.unwrap();
    assert_eq!(all.about, "New PCs connect to Laptop.");
    assert_eq!((all.code, all.address, all.can_end), (None, None, false));
    s.room = RoomState::Joining;
    assert!(view(&s).connection.unwrap().joining);
}

/// Files dropped anywhere go to the only other PC. With several of them the user has to say
/// to which.
#[test]
fn files_go_to_the_only_other_pc() {
    let mut s = snapshot();
    let target = |s: &Snapshot| view(s).drop_target;
    assert_eq!(target(&s), None);
    s = hosting();
    assert_eq!(target(&s), Some(device(2)));
    s.roster.push(member(3, "Tablet", false, true));
    assert_eq!(target(&s), None);
    let files = |s: &mut Snapshot, n: u8, allow_files: bool| {
        let perms = DevicePermissions {
            allow_files,
            ..DevicePermissions::default()
        };
        s.settings.per_device.insert(device(n), perms);
    };
    files(&mut s, 3, false);
    assert_eq!(target(&s), Some(device(2)));
    files(&mut s, 2, false);
    assert_eq!(target(&s), None);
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
    assert_eq!(view(&s).activity, []);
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
        .activity
        .into_iter()
        .map(|h| (h.title, h.detail, h.state))
        .collect();
    let quiet = |text: &str| ActivityState::Over(text.to_owned(), Tone::Quiet);
    let wanted = [
        ("Letter", "On Laptop", ActivityState::Away(7, "Bring back")),
        (
            "release-notes.pdf",
            "To Laptop, 1.0 MB of 4.0 MB",
            ActivityState::Running(1, 0.25),
        ),
        ("design.fig", "To Laptop, 12.4 MB", quiet("just now")),
        (
            "3 files",
            "From Laptop, 900 B",
            ActivityState::Over("Not complete".to_owned(), Tone::Warning),
        ),
        ("Copied text", "From Tablet", quiet("2 min ago")),
        ("Copied picture", "To Laptop", quiet("2 h ago")),
        ("Copied files", "To Laptop", quiet("just now")),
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
    assert_eq!(view(&s).activity.len(), LATEST);
}
