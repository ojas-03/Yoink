//! Files on people's clipboards: engines with real files and connections.

use std::path::Path;

use yoink_platform::Clock as _;
use yoink_platform::{ClipboardFiles, StayOn, VirtualReadError};

use super::*;
use crate::contract::{ShareDirection, TransferInfo, TransferState};
use crate::files::TransferEnd;

/// More than is fetched before anyone pastes.
const LARGE: u64 = 70 << 20;

/// A folder of files to copy, removed afterwards.
pub(super) struct Copied {
    pub(super) dir: TestDir,
    /// What a paste must give: paths below the target, and contents.
    pub(super) contents: Vec<(String, Vec<u8>)>,
}

impl Copied {
    pub(super) fn new(label: &str, files: &[(&str, usize)]) -> Self {
        let dir = TestDir::new(label);
        let mut contents = Vec::new();
        for (n, (path, size)) in files.iter().enumerate() {
            let at = dir.0.join(path);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            let bytes: Vec<u8> = (0..*size).map(|i| (i * 7 + i / 251 + n) as u8).collect();
            fs::write(&at, &bytes).unwrap();
            contents.push(((*path).to_owned(), bytes));
        }
        contents.sort();
        Self { dir, contents }
    }

    /// A small tree and a file beside it.
    pub(super) fn small(label: &str) -> Self {
        let files = [
            ("trip/a.bin", 300_000),
            ("trip/day 1/ü.txt", 5),
            ("trip/empty", 0),
            ("n.txt", 9),
        ];
        Self::new(label, &files)
    }

    /// Adds a file of [`LARGE`] zeros.
    pub(super) fn with_large(self) -> Self {
        let file = fs::File::create(self.dir.0.join("large.bin")).unwrap();
        file.set_len(LARGE).unwrap();
        self
    }

    /// What is at the top of it.
    pub(super) fn paths(&self) -> Vec<std::path::PathBuf> {
        let found = fs::read_dir(&self.dir.0).unwrap();
        let mut paths: Vec<_> = found.map(|entry| entry.unwrap().path()).collect();
        paths.sort();
        paths
    }

    /// The user of `device` copies all of it in File Explorer.
    fn copy_on(&self, device: &Device) {
        device.input().clipboard.copy_files(self.paths());
    }
}

/// `a`'s cursor goes to `b`, which puts its own clipboard away. No hand can
/// copy anything there before that is done.
fn visit(a: &Device, b: &Device) {
    start_session(a, b);
    let_it_settle();
}

/// As Windows ends the lines of its own notes.
const LINE_END: &str = "\r\n";

/// Waits for files on `device`'s clipboard.
fn files_on(device: &Device) -> ClipboardFiles {
    wait_for(|| device.input().clipboard.paste_files())
}

/// Waits until the files on `device`'s clipboard have been fetched to it.
fn files_here(device: &Device) -> Vec<std::path::PathBuf> {
    wait_for(|| match device.input().clipboard.paste_files()? {
        ClipboardFiles::Fetched(paths) => Some(paths),
        _ => None,
    })
}

/// What a program that pastes `files` gets, without contents over 1 MB.
pub(super) fn paste(files: &ClipboardFiles) -> Result<Vec<(String, Vec<u8>)>, VirtualReadError> {
    let mut got = Vec::new();
    match files {
        ClipboardFiles::Here(paths) | ClipboardFiles::Fetched(paths) => {
            for root in paths {
                let above = root.parent().unwrap();
                let mut todo = vec![root.clone()];
                while let Some(at) = todo.pop() {
                    if at.is_dir() {
                        todo.extend(fs::read_dir(at).unwrap().map(|e| e.unwrap().path()));
                    } else {
                        let name = at.strip_prefix(above).unwrap().to_str().unwrap();
                        let name = name.replace(std::path::MAIN_SEPARATOR, "/");
                        got.push((name, fs::read(&at).unwrap()));
                    }
                }
            }
        }
        ClipboardFiles::Away(files) => {
            'files: for (n, about) in files.list().into_iter().enumerate() {
                if about.dir {
                    continue;
                }
                let mut file = files.open(n)?;
                let (mut all, mut buf, mut at) = (Vec::new(), vec![0; 100_000], 0);
                loop {
                    let read = match file.read(at, &mut buf) {
                        Ok(read) => read,
                        // File Explorer leaves it out and goes on.
                        Err(VirtualReadError::File) => continue 'files,
                        Err(e) => return Err(e),
                    };
                    if read == 0 {
                        break;
                    }
                    at += read as u64;
                    if about.size <= 1 << 20 {
                        all.extend_from_slice(&buf[..read]);
                    }
                }
                assert_eq!(at, about.size, "{}", about.path);
                got.push((about.path, all));
            }
        }
    }
    got.sort();
    Ok(got)
}

/// The transfers `device` shows, without those that have moved nothing.
fn transfers(device: &Device) -> Vec<TransferInfo> {
    let transfers = device.snap().transfers.clone();
    transfers.into_iter().filter(|t| t.done > 0).collect()
}

/// Waits until `device` shows a transfer that ended like this.
#[track_caller]
pub(super) fn wait_ended(device: &Device, how: TransferEnd) -> TransferInfo {
    wait_for(|| {
        let mut transfers = transfers(device).into_iter();
        transfers.find(|t| t.state == TransferState::Ended(how))
    })
}

/// How many bytes are in `folder`.
fn size_of_folder(folder: &Path) -> u64 {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => size_of_folder(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Up to 64 MB arrive when the cursor crosses: every program can paste real
/// files. They are gone with Yoink (I10).
#[test]
fn a_small_copy_becomes_real_files() {
    let (a, b) = input_room();
    let copied = Copied::small("files-small");
    let zone = |file: &Path| format!("{}:Zone.Identifier", file.display());
    let file = Path::new("trip").join("a.bin");
    if cfg!(windows) {
        let from = "HostUrl=https://a.example/secret";
        let text = format!("[ZoneTransfer]@ZoneId=3@{from}@").replace('@', LINE_END);
        fs::write(zone(&copied.dir.0.join(&file)), text).unwrap();
    }
    copied.copy_on(&a);
    let own = Copied::new("files-own", &[("mine.txt", 7)]);
    own.copy_on(&b);
    let_it_settle();
    start_session(&a, &b);
    let paths = files_here(&b);
    assert_eq!(paste(&files_on(&b)).unwrap(), copied.contents);
    assert!(
        paths.iter().all(|p| !p.starts_with(&copied.dir.0)),
        "{paths:?}"
    );
    // They look like the ones that were copied.
    let date = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    let there = paths[0].parent().unwrap();
    assert_eq!(date(&there.join(&file)), date(&copied.dir.0.join(&file)));
    // Windows still warns before opening what comes from the internet, and
    // only that. Where exactly it is from stays at home.
    if cfg!(windows) {
        let text = "[ZoneTransfer]@ZoneId=3@".replace('@', LINE_END);
        assert_eq!(fs::read_to_string(zone(&there.join(&file))).unwrap(), text);
        assert!(!Path::new(&zone(&there.join("n.txt"))).exists());
    }

    // They were the visitor's; `b`'s user has their own.
    go_home(&a, &b);
    wait_for(|| (paste(&files_on(&b)).unwrap() == own.contents).then_some(()));
    start_session(&a, &b);
    wait_for(|| (paste(&files_on(&b)).unwrap() == copied.contents).then_some(()));
    assert_eq!(files_here(&b), paths);
    let Device {
        core, events, _dir, ..
    } = b;
    drop(core);
    wait_closed(&events);
    assert_eq!(size_of_folder(&_dir.app_paths().files_cache()), 0);
}

/// Everything larger waits for the paste, and then goes straight to where it
/// is pasted.
#[test]
fn a_large_copy_moves_when_it_is_pasted() {
    let (a, b) = input_room();
    let copied = Copied::small("files-large").with_large();
    copied.copy_on(&a);
    start_session(&a, &b);
    let files = files_on(&b);
    let_it_settle();
    assert!(matches!(files_on(&b), ClipboardFiles::Away(_)));
    assert_eq!((transfers(&a), transfers(&b)), (Vec::new(), Vec::new()));

    let mut wanted = copied.contents.clone();
    wanted.push(("large.bin".into(), Vec::new()));
    wanted.sort();
    assert_eq!(paste(&files).unwrap(), wanted);
    let total = LARGE + 300_014;
    for (device, direction) in [(&a, ShareDirection::Out), (&b, ShareDirection::In)] {
        let done = wait_ended(device, TransferEnd::Finished);
        assert_eq!((done.done, done.total, done.failed), (total, total, 0));
        assert_eq!((done.direction, done.files), (direction, 5));
    }
    // Again, as often as wanted.
    assert_eq!(paste(&files).unwrap(), wanted);
    assert_eq!(size_of_folder(&b._dir.app_paths().files_cache()), 0);
}

/// What `a` copies on `b` is `a`'s, on its own PC, also long after it has
/// gone home, and until it copies something else.
#[test]
fn files_copied_over_there_come_home() {
    let (a, b) = input_room();
    let copied = Copied::small("files-home").with_large();
    visit(&a, &b);
    copied.copy_on(&b);
    let files = files_on(&a);
    go_home(&a, &b);
    for device in [&a, &b] {
        device.clock.advance(Duration::from_secs(120));
    }
    std::thread::sleep(Duration::from_secs(1));
    assert!(matches!(files_on(&a), ClipboardFiles::Away(_)));
    assert_eq!(paste(&files).unwrap().len(), 5);
    copies(&a, ClipboardFormat::Text, b"next");
    let_it_settle();
    assert!(a.input().clipboard.paste_files().is_none());
}

/// A paste goes on when something else is copied meanwhile, and when whoever
/// started it leaves. Files that were replaced cannot be pasted again.
#[test]
fn a_paste_outlives_the_copy_and_the_visit() {
    let (a, b) = input_room();
    for replaced in [true, false] {
        let copied = Copied::small("files-outlive").with_large();
        copied.copy_on(&a);
        start_session(&a, &b);
        let files = wait_for(|| {
            let files = b.input().clipboard.paste_files()?;
            matches!(files, ClipboardFiles::Away(_)).then_some(files)
        });
        let ClipboardFiles::Away(away) = &files else {
            unreachable!();
        };
        let list = away.list();
        let first = list.iter().position(|f| f.size == LARGE).unwrap();
        let mut buf = vec![0; 1 << 20];
        for (n, about) in list.iter().enumerate().skip(first).filter(|(_, f)| !f.dir) {
            let mut file = away.open(n).unwrap();
            let mut at = 0;
            while at < about.size {
                let interrupt = n == first && at == 0;
                at += file.read(at, &mut buf).unwrap() as u64;
                if interrupt && replaced {
                    copies(&a, ClipboardFormat::Text, b"next");
                    wait_paste(&b, ClipboardFormat::Text, b"next");
                } else if interrupt {
                    go_home(&a, &b);
                }
            }
        }
        wait_for(|| b.input().clipboard.paste_files().is_none().then_some(()));
        if replaced {
            assert_eq!(paste(&files), Err(VirtualReadError::Ended));
            go_home(&a, &b);
        }
    }
}

/// The switch for files works on either side, and text still goes along. So
/// it is with a PC whose Yoink knows nothing of files.
#[test]
fn files_stay_where_they_are_unless_allowed() {
    for case in ["sender", "receiver", "old"] {
        let (a, b) = if case == "old" {
            let a = Device::spawn_with_input("old-a", vec![monitor("a1", 0, 0, 1920, 1080)]);
            let b = Device::spawn_with_input("old-b", vec![monitor("b1", 1920, 0, 3840, 1080)]);
            let all = a.core.snapshot();
            assert_eq!(all.room, RoomState::Idle);
            b.send(Command::SetCapabilities(Capabilities(0b1_1111)));
            a.send(Command::CreateRoom {
                name: "Desk".into(),
            });
            a.wait(|s| s.room == RoomState::Hosting);
            linked_room(&a, &b);
            (a, b)
        } else {
            let (a, b) = input_room();
            let (this, other) = if case == "sender" { (&a, &b) } else { (&b, &a) };
            this.send(Command::UpdateDevicePermissions {
                device: other.id(),
                perms: crate::persistence::DevicePermissions {
                    allow_files: false,
                    ..Default::default()
                },
            });
            this.wait(|s| s.settings.per_device.contains_key(&other.id()));
            (a, b)
        };
        let copied = Copied::small("files-refused");
        start_session(&a, &b);
        copied.copy_on(&a);
        let_it_settle();
        assert!(b.input().clipboard.paste_files().is_none(), "{case}");
        copies(&a, ClipboardFormat::Text, b"text");
        wait_paste(&b, ClipboardFormat::Text, b"text");
    }
}

/// Files picked up on one PC can be pasted on the next one: they pass
/// through the PC of whoever carries them.
#[test]
fn files_travel_on_to_a_third_pc() {
    let (a, b, c) = three_in_a_row();
    for large in [false, true] {
        let mut copied = Copied::small("files-third");
        if large {
            copied = copied.with_large();
        }
        visit(&a, &b);
        copied.copy_on(&b);
        files_on(&a);
        a.send(Command::SimulateCrossing {
            target: c.id(),
            entry: PxPoint { x: 3900, y: 100 },
            at: PxPoint { x: 1900, y: 100 },
        });
        a.wait(|s| s.control == ControlState::Controlling(c.id()));
        let files = if large {
            files_on(&c)
        } else {
            ClipboardFiles::Fetched(files_here(&c))
        };
        let mut got = paste(&files).unwrap();
        got.retain(|(path, _)| path != "large.bin");
        assert_eq!(got, copied.contents, "large: {large}");
        a.input()
            .capture
            .push_event(yoink_platform::CaptureEvent::PanicHotkey);
        a.wait(|s| s.control == ControlState::Local);
        c.wait(|s| s.control == ControlState::Local);
    }
}

/// Cancel on either PC stops the paste, and both know who did it.
#[test]
fn a_paste_can_be_cancelled_on_either_pc() {
    let (a, b) = input_room();
    let copied = Copied::small("files-cancel").with_large();
    copied.copy_on(&a);
    start_session(&a, &b);
    let ClipboardFiles::Away(files) = files_on(&b) else {
        panic!("fetched before anyone pasted");
    };
    let large = files.list().iter().position(|f| f.size == LARGE).unwrap();
    for (n, device) in [&b, &a].into_iter().enumerate() {
        let mut file = files.open(large).unwrap();
        let mut at = file.read(0, &mut [0; 1000]).unwrap() as u64;
        let running = |t: &TransferInfo| t.state == TransferState::Running;
        let id = wait_for(|| transfers(device).into_iter().find(running)).id;
        device.send(Command::CancelTransfer(id));
        let ended = loop {
            match file.read(at, &mut [0; 100_000]) {
                Ok(0) => panic!("all of it came"),
                Ok(got) => at += got as u64,
                Err(e) => break e,
            }
        };
        assert_eq!(ended, VirtualReadError::Ended);
        drop(file);
        // The paste is told, so that File Explorer stops.
        assert_eq!(files.open(large + 1).err(), Some(VirtualReadError::Ended));
        let other = if n == 0 { &a } else { &b };
        wait_ended(device, TransferEnd::Cancelled);
        wait_ended(other, TransferEnd::EndedThere);
    }
}

/// Nobody could paste them any more. When it has only lost its connection,
/// they stay for a while.
#[test]
fn the_files_go_when_their_pc_leaves_the_room() {
    for leaves in [true, false] {
        // The member, which is alone without the host, has copied on it.
        let (host, member) = input_room();
        let copied = Copied::small("files-leave").with_large();
        cross_back(&member, &host);
        member.wait(|s| matches!(s.control, ControlState::Controlling(_)));
        let_it_settle();
        copied.copy_on(&host);
        files_on(&member);
        let gone = || member.input().clipboard.paste_files().is_none();
        if leaves {
            host.send(Command::LeaveRoom);
            wait_for(|| gone().then_some(()));
            // The new host asks the old one now and then whether it is back.
            pass_time(&[&member], || member.snap().room == RoomState::Hosting);
            member.clock.advance(Duration::from_secs(6));
            let_it_settle();
            assert!(gone());
            continue;
        }
        for (device, peer) in [(&host, member.id()), (&member, host.id())] {
            let blocked = true;
            device.send(Command::SimulateBlock { peer, blocked });
        }
        pass_time(&[&member], || member.snap().room == RoomState::Hosting);
        member.clock.advance(Duration::from_secs(25));
        let_it_settle();
        assert!(!gone());
        member.clock.advance(Duration::from_secs(25));
        wait_for(|| gone().then_some(()));
    }
}

/// Files that pass through a third PC stop there too, at once, whoever stops
/// them. It shows only the transfer it sends.
#[test]
fn files_that_pass_through_can_be_stopped() {
    let (a, b, c) = three_in_a_row();
    let copied = Copied::small("files-through").with_large();
    visit(&a, &b);
    copied.copy_on(&b);
    files_on(&a);
    a.send(Command::SimulateCrossing {
        target: c.id(),
        entry: PxPoint { x: 3900, y: 100 },
        at: PxPoint { x: 1900, y: 100 },
    });
    let ClipboardFiles::Away(files) = files_on(&c) else {
        panic!("fetched before anyone pasted");
    };
    let large = files.list().iter().position(|f| f.size == LARGE).unwrap();
    for stops in [&c, &a, &b] {
        let mut file = files.open(large).unwrap();
        let mut at = file.read(0, &mut [0; 1000]).unwrap() as u64;
        let running = |t: &TransferInfo| t.state == TransferState::Running;
        let ids = [&a, &b, &c].map(|device| {
            let shown = wait_for(|| {
                let shown: Vec<_> = transfers(device).into_iter().filter(running).collect();
                (!shown.is_empty()).then_some(shown)
            });
            assert_eq!(shown.len(), 1, "{shown:?}");
            shown[0].id
        });
        let which = [&a, &b, &c].iter().position(|d| d.id() == stops.id());
        stops.send(Command::CancelTransfer(ids[which.unwrap()]));
        while let Ok(got) = file.read(at, &mut [0; 100_000]) {
            assert!(got > 0, "all of it came");
            at += got as u64;
        }
        for (device, id) in [&a, &b, &c].into_iter().zip(ids) {
            device.wait(|s| {
                let mut all = s.transfers.iter();
                !all.any(|t| t.id == id && t.state == TransferState::Running)
            });
        }
        drop(file);
        assert_eq!(files.open(large + 1).err(), Some(VirtualReadError::Ended));
    }
}

/// A fetched copy stays on disk for as long as someone can paste it, however
/// many come after it. The others go.
#[test]
fn fetched_copies_stay_while_they_can_be_pasted() {
    let (a, b) = input_room();
    let first = Copied::new("files-first", &[("first.txt", 100)]);
    visit(&a, &b);
    first.copy_on(&b);
    let paths = files_here(&a);
    go_home(&a, &b);
    // What is copied there from now on is not `a`'s any more.
    b.clock.advance(Duration::from_secs(4));
    for n in 0..6 {
        let next = Copied::new("files-next", &[("next.txt", 200 + n)]);
        next.copy_on(&b);
        cross_back(&b, &a);
        wait_for(|| (paste(&files_on(&a)).ok()? == next.contents).then_some(()));
        files_here(&a);
        b.input()
            .capture
            .push_event(yoink_platform::CaptureEvent::PanicHotkey);
        b.wait(|s| s.control == ControlState::Local);
        a.wait(|s| s.control == ControlState::Local);
    }
    wait_for(|| (files_here(&a) == paths).then_some(()));
    assert_eq!(paste(&files_on(&a)).unwrap(), first.contents);
    let copies = fs::read_dir(a._dir.app_paths().files_cache()).unwrap();
    assert!(copies.count() <= 5);
}

/// The other PC is gone, or has started anew and knows nothing of the copy:
/// the paste ends, and the user is told why.
#[test]
fn a_paste_that_gets_nothing_is_reported() {
    let (a, b) = input_room();
    let copied = Copied::small("files-vain").with_large();
    visit(&a, &b);
    copied.copy_on(&b);
    let files = files_on(&a);
    go_home(&a, &b);
    drop(b);
    a.wait(|s| s.roster.iter().any(|m| !m.online));
    // Twice, which is worth one word.
    for _ in 0..2 {
        assert_eq!(paste(&files), Err(VirtualReadError::Ended));
    }
    let_it_settle();
    let lost = |t: &&TransferInfo| t.state == TransferState::Ended(TransferEnd::Unreachable);
    let id = wait_for(|| Some(a.snap().transfers.iter().find(lost)?.id));
    // For as long as it takes to be read.
    a.clock.advance(Duration::from_secs(600));
    let_it_settle();
    assert_eq!(a.snap().transfers.len(), 1);
    a.send(Command::DismissTransfer(id));
    a.wait(|s| s.transfers.is_empty());
}

/// A copy that does not come whole is never passed off as one: its paste goes
/// through Yoink, which says what is missing.
#[cfg(windows)]
#[test]
fn a_copy_that_is_not_whole_says_so() {
    use std::os::windows::fs::OpenOptionsExt;

    let (a, b) = input_room();
    let away = |device: &Device| {
        wait_for(|| {
            let files = device.input().clipboard.paste_files()?;
            matches!(files, ClipboardFiles::Away(_)).then_some(files)
        });
        let_it_settle();
        files_on(device)
    };
    // One path is too long for any other PC.
    let long = format!("{}/{}.txt", "x".repeat(150), "y".repeat(150));
    let copied = Copied::new("files-long", &[("a.txt", 10), (&long, 10)]);
    copied.copy_on(&a);
    start_session(&a, &b);
    let files = away(&b);
    assert_eq!(paste(&files).unwrap(), copied.contents[..1]);
    let done = wait_ended(&b, TransferEnd::Finished);
    assert_eq!((done.failed, done.left_out, done.files), (0, 1, 1));
    // For as long as it takes to be read.
    b.clock.advance(Duration::from_secs(600));
    let_it_settle();
    assert_eq!(b.snap().transfers.len(), 1);
    b.send(Command::DismissTransfer(done.id));
    b.wait(|s| s.transfers.is_empty());

    // A program has one of the files to itself, for now.
    go_home(&a, &b);
    let copied = Copied::small("files-locked");
    let mut options = fs::File::options();
    let locked = options
        .read(true)
        .share_mode(0)
        .open(copied.dir.0.join("n.txt"))
        .unwrap();
    copied.copy_on(&a);
    start_session(&a, &b);
    let files = away(&b);
    assert_eq!(paste(&files).unwrap(), copied.contents[1..]);
    assert_eq!(wait_ended(&b, TransferEnd::Finished).failed, 1);
    drop(locked);
    assert_eq!(paste(&files).unwrap(), copied.contents);
}

/// Neither PC goes to sleep in the middle of a copy, and both may again
/// when it is over.
#[test]
fn the_pcs_stay_awake_during_a_copy() {
    let (a, b) = input_room();
    let copied = Copied::small("files-awake").with_large();
    copied.copy_on(&a);
    start_session(&a, &b);
    let ClipboardFiles::Away(files) = files_on(&b) else {
        panic!("fetched before anyone pasted");
    };
    let awake = || [&a, &b].map(|d| d.input().session_events.stays_on() == StayOn::Awake);
    assert_eq!(awake(), [false; 2]);
    let large = files.list().iter().position(|f| f.size == LARGE).unwrap();
    let mut file = files.open(large).unwrap();
    let mut at = 0;
    // The clocks stand still in tests, and speed takes time.
    let some_time = || {
        for device in [&a, &b] {
            device.clock.advance(Duration::from_millis(250));
        }
    };
    wait_for(|| {
        at += file.read(at, &mut vec![0; 1 << 20]).unwrap() as u64;
        some_time();
        (awake() == [true; 2]).then_some(())
    });
    // Nobody reads on.
    wait_for(|| {
        some_time();
        (awake() == [false; 2]).then_some(())
    });
}

/// A program that has crashed, or waits for an answer: its paste does not
/// stay on the screen, and can still go on.
#[test]
fn a_paste_nobody_reads_is_given_up() {
    let (a, b) = input_room();
    let copied = Copied::small("files-resting").with_large();
    copied.copy_on(&a);
    start_session(&a, &b);
    let ClipboardFiles::Away(files) = files_on(&b) else {
        panic!("fetched before anyone pasted");
    };
    let large = files.list().iter().position(|f| f.size == LARGE).unwrap();
    let mut file = files.open(large).unwrap();
    let mut buf = vec![0; 1 << 20];
    let mut at = file.read(0, &mut buf).unwrap() as u64;
    b.wait(|s| {
        s.transfers
            .iter()
            .any(|t| t.state == TransferState::Running)
    });
    let_it_settle();
    for device in [&a, &b] {
        device.clock.advance(Duration::from_secs(25));
    }
    let_it_settle();
    let running = |t: &TransferInfo| t.state == TransferState::Running;
    assert!(transfers(&b).iter().any(running));
    b.clock.advance(Duration::from_secs(10));
    wait_ended(&b, TransferEnd::GivenUp);
    wait_ended(&a, TransferEnd::EndedThere);
    while at < LARGE {
        at += file.read(at, &mut buf).unwrap() as u64;
    }
    drop(file);
    for (n, about) in files.list().iter().enumerate().skip(large + 1) {
        assert!(about.dir || files.open(n).unwrap().read(0, &mut buf).is_ok());
    }
    wait_ended(&b, TransferEnd::Finished);
}

/// Lets time pass on the clocks of `devices` until `done`. Not much faster
/// than it is: what happens in between needs the network.
#[track_caller]
pub(super) fn pass_time(devices: &[&Device], mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "nothing came of it"
        );
        for device in devices {
            device.clock.advance(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The connection breaks in the middle of a paste. It waits for the other PC
/// and goes on where it was, as the same copy for the user, or ends when that
/// takes too long. Alone for a moment, a member of the room makes a room of
/// its own; that changes nothing, wherever the files are.
#[test]
fn a_paste_waits_for_a_broken_connection() {
    for (from_host, comes_back) in [(true, true), (true, false), (false, true), (false, false)] {
        let (host, member) = input_room();
        let (from, to) = if from_host {
            (&host, &member)
        } else {
            (&member, &host)
        };
        let copied = Copied::small("files-break").with_large();
        copied.copy_on(from);
        if from_host {
            start_session(from, to);
        } else {
            cross_back(from, to);
        }
        let ClipboardFiles::Away(files) = files_on(to) else {
            panic!("fetched before anyone pasted");
        };
        let large = files.list().iter().position(|f| f.size == LARGE).unwrap();
        let block = |blocked: bool| {
            for (device, peer) in [(from, to.id()), (to, from.id())] {
                device.send(Command::SimulateBlock { peer, blocked });
            }
        };
        let (started, reading) = std::sync::mpsc::channel();
        let (broken, breaks) = std::sync::mpsc::channel::<()>();
        let pasting = std::thread::spawn(move || {
            files.set_pasting(true);
            let mut buf = vec![0; 1 << 20];
            for (n, about) in files.list().iter().enumerate().skip(large) {
                if about.dir {
                    continue;
                }
                let mut file = files.open(n)?;
                let mut at = 0;
                while at < about.size {
                    at += file.read(at, &mut buf)? as u64;
                    if n == large && started.send(()).is_ok() {
                        let _ = breaks.recv();
                    }
                }
            }
            files.set_pasting(false);
            Ok::<_, VirtualReadError>(())
        });
        reading.recv().unwrap();
        let id = wait_for(|| Some(transfers(to).first()?.id));
        let broke = to.clock.now_ms();
        block(true);
        drop((reading, broken));
        to.wait(|s| s.transfers.iter().any(|t| t.id == id && t.waiting));
        pass_time(&[&member], || member.snap().room == RoomState::Hosting);
        if comes_back {
            // Long enough for both to notice.
            let_it_settle();
            block(false);
            // The rooms find each other again, with the next probe or the one
            // after it.
            pass_time(&[&host, &member], || pasting.is_finished());
            assert_eq!(pasting.join().unwrap(), Ok(()));
            let done = wait_ended(to, TransferEnd::Finished);
            assert_eq!((done.id, done.failed), (id, 0));
        } else {
            // What had arrived is read first.
            let_it_settle();
            let still = |t: &TransferInfo| t.state == TransferState::Running;
            // Some of the time has passed already.
            let left = (broke + 25_000).saturating_sub(to.clock.now_ms());
            to.clock.advance(Duration::from_millis(left));
            let_it_settle();
            assert!(transfers(to).iter().any(still));
            // It counts from when the loss was noticed.
            to.clock.advance(Duration::from_secs(30));
            wait_for(|| pasting.is_finished().then_some(()));
            assert_eq!(pasting.join().unwrap(), Err(VirtualReadError::Ended));
            assert_eq!(wait_ended(to, TransferEnd::Unreachable).id, id);
        }
    }
}

/// A paste of a large copy from `a` that has begun on `b`, as File Explorer
/// does it: one file after the other, and at last it says that it is done.
/// Either of them may be the host.
/// The result is what became of each file, and when it was done.
fn begin_paste(
    a: &Device,
    b: &Device,
) -> std::thread::JoinHandle<(Vec<Result<(), VirtualReadError>>, std::time::Instant)> {
    let copied = Copied::small("files-begun").with_large();
    copied.copy_on(a);
    if a.snap().room == RoomState::Hosting {
        start_session(a, b);
    } else {
        cross_back(a, b);
    }
    let ClipboardFiles::Away(files) = files_on(b) else {
        panic!("fetched before anyone pasted");
    };
    let paste = std::thread::spawn(move || {
        let _copied = copied;
        files.set_pasting(true);
        let one = |n: usize, size: u64| {
            let (mut file, mut at) = (files.open(n)?, 0);
            while at < size {
                at += file.read(at, &mut [0; 4_096])? as u64;
            }
            Ok(())
        };
        let list = files.list().into_iter().enumerate();
        let each = list
            .filter(|(_, f)| !f.dir)
            .map(|(n, f)| one(n, f.size))
            .collect();
        // It takes in what has happened.
        std::thread::sleep(Duration::from_millis(200));
        let done = std::time::Instant::now();
        files.set_pasting(false);
        (each, done)
    });
    b.wait(|s| s.transfers.iter().any(|t| t.done > 0));
    paste
}

/// Whoever leaves the room does not wait for its PCs to come back.
#[test]
fn leaving_the_room_ends_a_paste() {
    let (a, b) = input_room();
    let paste = begin_paste(&a, &b);
    b.send(Command::LeaveRoom);
    wait_for(|| paste.is_finished().then_some(()));
    let (each, _) = paste.join().unwrap();
    assert!(each.contains(&Err(VirtualReadError::Ended)));
    wait_ended(&b, TransferEnd::Unreachable);
}

/// A PC that leaves on purpose does not come back soon, so nobody waits for
/// it.
#[test]
fn a_paste_does_not_wait_for_a_pc_that_has_left() {
    for (from_host, quits) in [(true, false), (true, true), (false, false), (false, true)] {
        let (host, member) = input_room();
        let (from, to) = if from_host {
            (&host, &member)
        } else {
            (&member, &host)
        };
        let paste = begin_paste(from, to);
        from.send(Command::LeaveRoom);
        if quits {
            from.wait(|s| s.room == RoomState::Idle);
            assert!(from.core.stop(HANG_GUARD));
        }
        wait_for(|| paste.is_finished().then_some(()));
        let (each, _) = paste.join().unwrap();
        assert!(each.contains(&Err(VirtualReadError::Ended)));
        wait_ended(to, TransferEnd::EndedThere);
    }
}

/// Programs that paste hear of the end before Yoink is gone, so they can
/// remove what is incomplete. All they could say otherwise is that a call has
/// failed. The same while they wait for a PC that has dropped out.
#[test]
fn quitting_waits_until_a_paste_has_ended() {
    for lost in [false, true] {
        let (a, b) = input_room();
        let paste = begin_paste(&a, &b);
        if lost {
            for (device, peer) in [(&a, b.id()), (&b, a.id())] {
                let blocked = true;
                device.send(Command::SimulateBlock { peer, blocked });
            }
            b.wait(|s| s.transfers.iter().any(|t| t.waiting));
        }
        assert!(b.core.stop(HANG_GUARD));
        let stopped = std::time::Instant::now();
        let (each, done) = paste.join().unwrap();
        assert!(done < stopped, "{:?} too late", done - stopped);
        let end = Some(&Err(VirtualReadError::Ended));
        assert_eq!(each.last(), end, "lost: {lost}, {each:?}");
    }
}
