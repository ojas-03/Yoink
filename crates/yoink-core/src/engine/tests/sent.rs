//! Files that are sent to another PC without anybody going there: dropped on Yoink's
//! window. They end up in its Downloads folder.

use std::path::PathBuf;

use yoink_proto::Capabilities;

use super::drag::allow_files;
use super::files::{Copied, paste};
use super::*;
use crate::contract::{SendTrouble, ShareDirection, ShareKind, ShareRecord};
use crate::files::TransferEnd;

/// The user of `a` drops all of it on `b`'s card.
fn send(a: &Device, b: &Device, files: &Copied) {
    a.send(Command::SendFiles {
        to: b.id(),
        paths: files.paths(),
    });
}

/// Where files go that others send to this one.
fn downloads(device: &Device) -> PathBuf {
    device._dir.app_paths().downloads_dir
}

/// What is there now, without what is still on its way.
fn arrived(device: &Device) -> Vec<PathBuf> {
    let found = fs::read_dir(downloads(device)).into_iter().flatten();
    let mut paths: Vec<PathBuf> = found.map(|entry| entry.unwrap().path()).collect();
    paths.retain(|path| !path.file_name().unwrap().to_str().unwrap().starts_with('.'));
    paths.sort();
    paths
}

fn names(paths: &[PathBuf]) -> Vec<&str> {
    let names = paths.iter().map(|path| path.file_name().unwrap());
    names.map(|name| name.to_str().unwrap()).collect()
}

fn wait_arrived(device: &Device, count: usize) -> Vec<PathBuf> {
    wait_for(|| Some(arrived(device)).filter(|paths| paths.len() == count))
}

fn wait_not_sent(device: &Device, why: SendTrouble) {
    let is_it = |n: &Notice| matches!(n, Notice::FilesNotSent { why: w, .. } if *w == why);
    device.wait(|s| s.notices.iter().any(is_it));
}

/// The newest entry of the list of what went to and fro.
fn last(device: &Device) -> Option<ShareRecord> {
    device.snap().activity.first().cloned()
}

/// Files and folders arrive as they were, and stay where they came from. Nobody has a
/// session with the other PC for that.
#[test]
fn they_arrive_in_the_downloads_folder() {
    let (a, b) = input_room();
    let files = Copied::small("send");
    send(&a, &b, &files);
    let there = wait_arrived(&b, 2);
    assert_eq!(names(&there), ["n.txt", "trip"]);
    let got = paste(&yoink_platform::ClipboardFiles::Here(there)).unwrap();
    assert_eq!(got, files.contents);
    assert!(files.paths().iter().all(|path| path.exists()));
    b.wait(|s| {
        let arrived = |n: &Notice| matches!(n, Notice::FilesArrived { files: 4, .. });
        s.notices.iter().any(arrived)
    });
    // Nothing half done is left there.
    let all = fs::read_dir(downloads(&b)).unwrap();
    assert_eq!(all.count(), 2);
    for (device, direction) in [(&a, ShareDirection::Out), (&b, ShareDirection::In)] {
        let record = wait_for(|| last(device));
        assert_eq!(record.direction, direction);
        let ShareKind::Files { files, end, .. } = record.what else {
            panic!("{record:?}");
        };
        assert_eq!((files, end), (4, TransferEnd::Finished));
        assert_eq!(record.total_bytes, 300_014);
    }
}

/// Nothing that is there already is lost.
#[test]
fn a_name_that_is_taken_gets_a_number() {
    let (a, b) = input_room();
    let there = downloads(&b);
    fs::create_dir_all(there.join("trip")).unwrap();
    fs::write(there.join("n.txt"), b"mine").unwrap();
    let files = Copied::small("send-again");
    send(&a, &b, &files);
    let now = wait_arrived(&b, 4);
    assert_eq!(names(&now), ["n (2).txt", "n.txt", "trip", "trip (2)"]);
    assert_eq!(fs::read(there.join("n.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(there.join("n (2).txt")).unwrap().len(), 9);
    send(&a, &b, &files);
    let now = wait_arrived(&b, 6);
    assert!(names(&now).contains(&"n (3).txt"));
}

/// The user of either PC can switch it off, and whoever sends is told.
#[test]
fn whoever_does_not_want_files_gets_none() {
    let (a, b) = input_room();
    let files = Copied::small("unwanted");
    allow_files(&b, &a, false);
    send(&a, &b, &files);
    wait_not_sent(&a, SendTrouble::Refused);
    allow_files(&b, &a, true);
    allow_files(&a, &b, false);
    let_it_settle();
    send(&a, &b, &files);
    wait_not_sent(&a, SendTrouble::NotAllowed);
    let_it_settle();
    assert_eq!(arrived(&b), Vec::<PathBuf>::new());
}

/// An older Yoink does not know what is meant, and a PC that is gone gets nothing.
#[test]
fn an_old_yoink_is_not_asked() {
    let (a, b) = input_room();
    let files = Copied::small("old");
    let old = Capabilities(!Capabilities::SEND.0);
    b.send(Command::SetCapabilities(old));
    b.send(Command::SimulateLinkLoss);
    let_it_settle();
    a.wait(|s| s.roster.iter().filter(|m| m.online).count() == 2);
    send(&a, &b, &files);
    wait_not_sent(&a, SendTrouble::OldVersion);
    a.send(Command::SendFiles {
        to: DeviceId([7; 32]),
        paths: files.paths(),
    });
    wait_not_sent(&a, SendTrouble::Unreachable);
    assert_eq!(arrived(&b), Vec::<PathBuf>::new());
}

/// Whoever stops it on the way leaves nothing behind.
#[test]
fn nothing_half_done_stays() {
    let (a, b) = input_room();
    let files = Copied::small("half").with_large();
    send(&a, &b, &files);
    let id = wait_for(|| b.snap().transfers.first().map(|t| t.id));
    b.send(Command::CancelTransfer(id));
    let gone = || {
        let found = fs::read_dir(downloads(&b)).ok()?;
        (found.count() == 0).then_some(())
    };
    wait_for(gone);
    let record = wait_for(|| last(&b));
    let ShareKind::Files { end, .. } = record.what else {
        panic!("{record:?}");
    };
    assert_eq!(end, TransferEnd::Cancelled);
}
