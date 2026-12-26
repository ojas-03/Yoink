//! Copies of files as the user sees them (phase-5 plan P5-T6): in the copy
//! window of the PC they are pasted on, and on the room page.

use yoink_core::{ShareDirection, Snapshot, TransferEnd, TransferInfo, TransferState};

use crate::roster_vm::{format_size, peer_name};

/// The copy window opens for a paste that takes longer than this. Shorter
/// ones are over before anyone could read it.
const WINDOW_AFTER_MS: u64 = 1_000;

/// One copy of files.
#[derive(Debug, Clone, PartialEq)]
pub struct CopyRow {
    /// Names it in `Command::CancelTransfer` and `Command::DismissTransfer`.
    pub id: u64,
    /// What is copied, and from or to where.
    pub title: String,
    /// The file at work and its number, if there are several.
    pub file: Option<String>,
    /// How far it is, how fast and how long it still takes; or how it ended.
    pub detail: String,
    /// The part that is done, from 0 to 1.
    pub fraction: f32,
    /// It can still be cancelled.
    pub running: bool,
    /// It did not go well.
    pub trouble: bool,
}

/// The copies for the copy window; it is open while there are any. Those
/// that went well are gone at once, the others stay until they were read.
pub fn copy_window_rows(s: &Snapshot) -> Vec<CopyRow> {
    let pasted_here = |t: &&TransferInfo| t.direction == ShareDirection::In && !t.ahead;
    let transfers = s.transfers.iter().filter(pasted_here);
    let rows = transfers.filter(|t| match t.state {
        TransferState::Running => t.running_ms >= WINDOW_AFTER_MS,
        TransferState::Ended(how) => in_trouble(t, how),
    });
    rows.map(|t| CopyRow::new(s, t)).collect()
}

/// The copies for the room page: all of them, both ways.
pub fn room_copies(s: &Snapshot) -> Vec<CopyRow> {
    s.transfers.iter().map(|t| CopyRow::new(s, t)).collect()
}

/// Whether files are on their way that would be missing if Yoink quit now,
/// here or on the PC they go to.
pub fn is_copying(s: &Snapshot) -> bool {
    let running = |t: &TransferInfo| t.state == TransferState::Running && !t.ahead;
    s.transfers.iter().any(running)
}

/// Files are missing for a reason the user has to be told.
fn in_trouble(t: &TransferInfo, how: TransferEnd) -> bool {
    match how {
        TransferEnd::LinkLost
        | TransferEnd::Unreachable
        | TransferEnd::Gone
        | TransferEnd::Broken => true,
        TransferEnd::EndedThere => t.direction == ShareDirection::In,
        TransferEnd::Finished => t.failed > 0 || t.left_out > 0,
        TransferEnd::Cancelled | TransferEnd::GivenUp => false,
    }
}

impl CopyRow {
    fn new(s: &Snapshot, t: &TransferInfo) -> Self {
        let peer = peer_name(s, t.peer);
        let file = t.name.rsplit('/').next().unwrap_or_default();
        let all_done = t.state == TransferState::Ended(TransferEnd::Finished);
        let what = match (t.files, t.failed) {
            (1, _) => file.to_owned(),
            (n, failed @ 1..) if all_done => format!("{} of {n} files", n.saturating_sub(failed)),
            (n, _) => format!("{n} files"),
        };
        let way = match t.direction {
            ShareDirection::Out => format!("{what} to {peer}"),
            ShareDirection::In => format!("{what} from {peer}"),
        };
        let title = match t.state {
            TransferState::Running if t.ahead => format!("Bringing along {way}"),
            TransferState::Running => format!("Copying {way}"),
            TransferState::Ended(_) if all_done => format!("Copied {way}"),
            TransferState::Ended(_) => format!("Stopped copying {way}"),
        };
        let (detail, trouble) = match t.state {
            TransferState::Running => (progress_text(t, &peer), false),
            TransferState::Ended(how) => (end_text(t, how, &peer), in_trouble(t, how)),
        };
        let running = t.state == TransferState::Running;
        Self {
            id: t.id,
            title,
            file: (running && t.files > 1).then(|| format!("{file} ({} of {})", t.file, t.files)),
            detail,
            fraction: match t.total {
                0 => 1.0,
                total => (t.done as f64 / total as f64).min(1.0) as f32,
            },
            running,
            trouble,
        }
    }
}

/// "312 MB of 668 MB · 16.6 MB/s · about 25 seconds left".
fn progress_text(t: &TransferInfo, peer: &str) -> String {
    let done = format!("{} of {}", format_size(t.done), format_size(t.total));
    if t.waiting {
        return format!("{done} · {peer} is out of reach, waiting for it…");
    }
    let left = t.total.saturating_sub(t.done);
    match left.checked_div(t.bytes_per_sec) {
        Some(secs) => {
            let speed = format_size(t.bytes_per_sec);
            format!("{done} · {speed}/s · {}", time_left(secs))
        }
        None => format!("{done} · waiting…"),
    }
}

/// How long something takes that is estimated to take `secs`: rounded, so
/// that it does not change with every look.
fn time_left(secs: u64) -> String {
    let some = |n: u64, unit: &str| match n {
        1 => format!("1 {unit}"),
        n => format!("{n} {unit}s"),
    };
    match secs {
        0..5 => "a few seconds left".to_owned(),
        5..55 => format!("about {} seconds left", secs.div_ceil(5) * 5),
        55..3_570 => format!("about {} left", some((secs + 30) / 60, "minute")),
        _ => {
            let minutes = (secs + 150) / 300 * 5;
            let (hours, minutes) = (minutes / 60, minutes % 60);
            match minutes {
                0 => format!("about {} left", some(hours, "hour")),
                _ => format!(
                    "about {} {} left",
                    some(hours, "hour"),
                    some(minutes, "minute")
                ),
            }
        }
    }
}

/// How a copy ended, and what that means for the user.
fn end_text(t: &TransferInfo, how: TransferEnd, peer: &str) -> String {
    match how {
        TransferEnd::Finished if t.failed > 0 || t.left_out > 0 => {
            let changed = match t.failed {
                0 => None,
                1 => Some(format!(
                    "One file is missing: it was changed, moved or in use on {peer}."
                )),
                n => Some(format!(
                    "{n} files are missing: they were changed, moved or in use on {peer}."
                )),
            };
            // What Windows calls a link is not the shortcut people know.
            let left_out = match t.left_out {
                0 => None,
                1 => Some("One item was left out: a link, or its name is too long.".to_owned()),
                n => Some(format!(
                    "{n} items were left out: links, or their names are too long."
                )),
            };
            let parts: Vec<String> = changed.into_iter().chain(left_out).collect();
            parts.join(" ")
        }
        TransferEnd::Finished => format!("Done, {}.", format_size(t.total)),
        TransferEnd::Cancelled => "Cancelled.".to_owned(),
        TransferEnd::EndedThere if t.direction == ShareDirection::Out => {
            format!("Stopped on {peer}.")
        }
        TransferEnd::EndedThere => {
            format!("It was stopped on {peer}. What had not arrived is missing.")
        }
        TransferEnd::GivenUp => "Stopped.".to_owned(),
        TransferEnd::Unreachable if t.done == 0 => {
            format!("{peer} isn't connected, so files copied there can't be pasted right now.")
        }
        TransferEnd::LinkLost if t.direction == ShareDirection::Out => {
            format!("The connection to {peer} was lost.")
        }
        TransferEnd::LinkLost | TransferEnd::Unreachable => {
            format!("The connection to {peer} was lost. What had not arrived is missing.")
        }
        TransferEnd::Gone => {
            format!("{peer} doesn't have this copy any more. Please copy the files again.")
        }
        TransferEnd::Broken => {
            format!("{peer} sent something unexpected. Do both PCs have the same Yoink version?")
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::test_support::{device, member, snapshot};

    const MB: u64 = 1 << 20;

    /// A paste here from "Laptop", 300 of 700 MB done.
    fn transfer() -> TransferInfo {
        TransferInfo {
            id: 7,
            peer: device(2),
            direction: ShareDirection::In,
            name: "trip/day 1/film.mkv".to_owned(),
            file: 3,
            files: 12,
            done: 300 * MB,
            total: 700 * MB,
            bytes_per_sec: 20 * MB,
            failed: 0,
            left_out: 0,
            ahead: false,
            waiting: false,
            running_ms: 5_000,
            state: TransferState::Running,
        }
    }

    fn with(transfers: Vec<TransferInfo>) -> Snapshot {
        let mut s = snapshot();
        s.roster = vec![
            member(1, "Desk", true, true),
            member(2, "Laptop", false, true),
        ];
        s.transfers = transfers;
        s
    }

    fn row(transfer: TransferInfo) -> CopyRow {
        room_copies(&with(vec![transfer])).remove(0)
    }

    #[test]
    fn speed_and_time_left() {
        let copy = row(transfer());
        assert_eq!(copy.title, "Copying 12 files from Laptop");
        assert_eq!(copy.file.as_deref(), Some("film.mkv (3 of 12)"));
        assert_eq!(
            copy.detail,
            "300 MB of 700 MB · 20.0 MB/s · about 20 seconds left"
        );
        assert!((copy.fraction - 3.0 / 7.0).abs() < 0.001);
        assert!(copy.running && !copy.trouble);
        for (secs, text) in [
            (0, "a few seconds"),
            (5, "about 5 seconds"),
            (41, "about 45 seconds"),
            (55, "about 1 minute"),
            (100, "about 2 minutes"),
            (3_500, "about 58 minutes"),
            (3_600, "about 1 hour"),
            (5_100, "about 1 hour 25 minutes"),
            (7_300, "about 2 hours"),
        ] {
            assert_eq!(time_left(secs), format!("{text} left"), "{secs}");
        }
        // Nothing has moved for a while: no guess.
        let stuck = TransferInfo {
            bytes_per_sec: 0,
            ..transfer()
        };
        assert_eq!(row(stuck.clone()).detail, "300 MB of 700 MB · waiting…");
        let broken = TransferInfo {
            waiting: true,
            ..stuck
        };
        let copy = row(broken);
        assert!(
            copy.detail.contains("Laptop is out of reach"),
            "{}",
            copy.detail
        );
        assert!(copy.running && !copy.trouble);
    }

    #[test]
    fn one_file_is_called_by_its_name() {
        let one = TransferInfo {
            file: 1,
            files: 1,
            ..transfer()
        };
        assert_eq!(row(one.clone()).title, "Copying film.mkv from Laptop");
        assert_eq!(row(one.clone()).file, None);
        let sent = TransferInfo {
            direction: ShareDirection::Out,
            ..one.clone()
        };
        assert_eq!(row(sent).title, "Copying film.mkv to Laptop");
        let ahead = TransferInfo {
            ahead: true,
            ..one.clone()
        };
        assert_eq!(row(ahead).title, "Bringing along film.mkv from Laptop");
        let done = TransferInfo {
            state: TransferState::Ended(TransferEnd::Finished),
            ..one
        };
        assert_eq!(row(done.clone()).title, "Copied film.mkv from Laptop");
        assert_eq!(row(done).detail, "Done, 700 MB.");
    }

    #[test]
    fn short_copies_open_no_window() {
        let open = |transfer: TransferInfo| copy_window_rows(&with(vec![transfer])).len() == 1;
        assert!(open(transfer()));
        assert!(!open(TransferInfo {
            running_ms: 999,
            ..transfer()
        }));
        // Neither do those nobody has pasted here.
        assert!(!open(TransferInfo {
            ahead: true,
            ..transfer()
        }));
        assert!(!open(TransferInfo {
            direction: ShareDirection::Out,
            ..transfer()
        }));
    }

    #[test]
    fn quitting_would_stop_a_copy_both_ways() {
        let copying = |transfer: TransferInfo| is_copying(&with(vec![transfer]));
        assert!(copying(transfer()));
        assert!(copying(TransferInfo {
            direction: ShareDirection::Out,
            running_ms: 10,
            ..transfer()
        }));
        // Nobody misses what nobody has pasted, or what is over.
        assert!(!copying(TransferInfo {
            ahead: true,
            ..transfer()
        }));
        assert!(!copying(TransferInfo {
            state: TransferState::Ended(TransferEnd::Gone),
            ..transfer()
        }));
        assert!(!is_copying(&with(Vec::new())));
    }

    /// The window closes when all is well, and says what is not.
    #[test]
    fn the_window_stays_for_what_went_wrong() {
        let ended = |how, done, failed| {
            let ended = TransferInfo {
                state: TransferState::Ended(how),
                done,
                failed,
                running_ms: 10,
                ..transfer()
            };
            copy_window_rows(&with(vec![ended])).pop()
        };
        for how in [
            TransferEnd::Finished,
            TransferEnd::Cancelled,
            TransferEnd::GivenUp,
        ] {
            assert_eq!(ended(how, 5, 0), None, "{how:?}");
        }
        let stopped = "Stopped copying 12 files from";
        for (how, done, failed, title, says) in [
            (
                TransferEnd::Finished,
                5,
                1,
                "Copied 11 of 12 files from",
                "One file is missing",
            ),
            (
                TransferEnd::Finished,
                5,
                4,
                "Copied 8 of 12 files from",
                "4 files are missing",
            ),
            (TransferEnd::Unreachable, 0, 0, stopped, "isn't connected"),
            (TransferEnd::Unreachable, 5, 0, stopped, "is missing"),
            (TransferEnd::LinkLost, 5, 0, stopped, "is missing"),
            (TransferEnd::EndedThere, 5, 0, stopped, "stopped on Laptop"),
            (TransferEnd::Gone, 0, 0, stopped, "copy the files again"),
            (TransferEnd::Broken, 5, 0, stopped, "same Yoink version"),
        ] {
            let copy = ended(how, done, failed).unwrap();
            assert_eq!(copy.title, format!("{title} Laptop"));
            assert!(copy.detail.contains(says), "{}", copy.detail);
            assert!(copy.detail.contains("Laptop"), "{}", copy.detail);
            assert!(copy.trouble && !copy.running && copy.file.is_none());
        }
        // Everything there is has come, but that is not all of it.
        let mut incomplete = TransferInfo {
            state: TransferState::Ended(TransferEnd::Finished),
            left_out: 3,
            ..transfer()
        };
        let copy = row(incomplete.clone());
        assert_eq!(copy.title, "Copied 12 files from Laptop");
        assert!(
            copy.detail.starts_with("3 items were left out"),
            "{}",
            copy.detail
        );
        incomplete.failed = 1;
        let detail = row(incomplete.clone()).detail;
        assert!(
            detail.contains("One file") && detail.contains("3 items"),
            "{detail}"
        );
        assert_eq!(copy_window_rows(&with(vec![incomplete])).len(), 1);
    }
}
