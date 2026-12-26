//! Files and folders found on this PC for a copy (phase-5 plan P5-T2).

use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// From 1601 to 1970, in 100-nanosecond steps.
const TO_1970: u64 = 116_444_736_000_000_000;

/// One file or folder of a copy, and where it is on this PC.
#[derive(Clone, PartialEq, Eq)]
pub struct FoundFile {
    /// Where it goes below the folder it is pasted into, its parts
    /// separated by `/`.
    pub path: String,
    /// Where it is now. Never told to another PC (invariant I7).
    pub source: PathBuf,
    /// Its size in bytes, 0 for a folder.
    pub size: u64,
    /// When it was last changed, in 100-nanosecond steps since 1601.
    pub modified: u64,
    /// A folder.
    pub dir: bool,
    /// See [`FoundFiles::note_zones`].
    pub zone: u8,
}

impl fmt::Debug for FoundFile {
    /// File names are personal and never logged (invariant I6).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FoundFile")
            .field("size", &self.size)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// When a file was last changed, as [`FoundFile::modified`] counts; 0 when
/// the system does not tell.
pub fn file_time(meta: &Metadata) -> u64 {
    let steps = |span: Duration| {
        let whole = span.as_secs().saturating_mul(10_000_000);
        whole.saturating_add(u64::from(span.subsec_nanos() / 100))
    };
    match meta.modified().map(|at| at.duration_since(UNIX_EPOCH)) {
        Ok(Ok(after)) => TO_1970.saturating_add(steps(after)),
        Ok(Err(before)) => TO_1970.saturating_sub(steps(before.duration())),
        Err(_) => 0,
    }
}

/// The date behind [`FoundFile::modified`]; `None` when it is unknown.
pub fn date_of(modified: u64) -> Option<SystemTime> {
    let steps = |steps: u64| {
        let nanos = (steps % 10_000_000) as u32 * 100;
        Duration::new(steps / 10_000_000, nanos)
    };
    match modified.checked_sub(TO_1970) {
        _ if modified == 0 => None,
        Some(after) => UNIX_EPOCH.checked_add(steps(after)),
        None => UNIX_EPOCH.checked_sub(steps(TO_1970 - modified)),
    }
}

/// All that belongs to a copy, folders before what is in them, and how
/// much had to be left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoundFiles {
    /// The files and folders.
    pub files: Vec<FoundFile>,
    /// Links to other places. They are not followed: one can lead
    /// anywhere, also in a circle.
    pub links: usize,
    /// Files and folders that could not be looked at.
    pub unreadable: usize,
    /// Whole drives, and names that are not valid text.
    pub unnamed: usize,
}

impl FoundFiles {
    /// Finds out where Windows has noted that the files come from: 3 is the
    /// internet, 0 nowhere. It warns before opening such a file, and Office
    /// opens it protected.
    pub fn note_zones(&mut self) {
        for file in self.files.iter_mut().filter(|file| !file.dir) {
            file.zone = zone_of(&file.source);
        }
    }
}

/// The part of a file that holds its zone.
fn zone_part(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(":Zone.Identifier");
    name.into()
}

fn zone_of(file: &Path) -> u8 {
    let mut text = Vec::new();
    // Only Windows has such parts; elsewhere this is some other file.
    let part = cfg!(windows).then(|| File::open(zone_part(file)).ok());
    let Some(part) = part.flatten() else {
        return 0;
    };
    let _ = part.take(4_096).read_to_end(&mut text);
    let text = String::from_utf8_lossy(&text).to_ascii_lowercase();
    let mut settings = text.lines().filter_map(|line| line.split_once('='));
    let zone = settings.find(|(name, _)| name.trim() == "zoneid");
    let zone = zone.and_then(|(_, zone)| zone.trim().parse().ok());
    zone.filter(|zone| (1..=4).contains(zone)).unwrap_or(0)
}

/// Notes for Windows that `file` comes from `zone`. Not every disk can hold
/// that. Where exactly it was downloaded is not told to other PCs.
pub fn mark_zone(file: &Path, zone: u8) -> io::Result<()> {
    if !cfg!(windows) || zone == 0 {
        return Ok(());
    }
    fs::write(
        zone_part(file),
        format!("[ZoneTransfer]\r\nZoneId={zone}\r\n"),
    )
}

/// Why looking for the files of a copy ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FindFilesError {
    /// More files and folders than a copy may have.
    #[error("too many files for one copy")]
    TooMany,
    /// Something newer was copied meanwhile.
    #[error("no longer wanted")]
    Stopped,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[cfg(windows)]
    #[test]
    fn zones_are_read_and_noted() {
        let file = std::env::temp_dir().join(format!("yoink-zone-{}", std::process::id()));
        fs::write(&file, "x").unwrap();
        let zone = || zone_of(&file);
        assert_eq!(zone(), 0);
        mark_zone(&file, 0).unwrap();
        assert!(!zone_part(&file).exists());
        mark_zone(&file, 3).unwrap();
        assert_eq!(zone(), 3);
        for (text, is) in [
            ("[ZoneTransfer]\nHostUrl=https://a.example/\nzoneid = 4", 4),
            ("[ZoneTransfer]\nHostUrl=https://a.example/\nZoneId=3 ", 3),
            ("ZoneId=0", 0),
            ("ZoneId=77", 0),
            ("", 0),
        ] {
            fs::write(zone_part(&file), text).unwrap();
            assert_eq!(zone(), is, "{text}");
        }
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn dates_survive_the_way_there_and_back() {
        let file = std::env::temp_dir().join(format!("yoink-date-{}", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        // One before 1970 too.
        for modified in [TO_1970 + 17_000_000_000_000_123, TO_1970 - 5_000_000_007] {
            let open = std::fs::File::options().write(true).open(&file).unwrap();
            open.set_modified(date_of(modified).unwrap()).unwrap();
            drop(open);
            assert_eq!(file_time(&std::fs::metadata(&file).unwrap()), modified);
        }
        assert_eq!(date_of(0), None);
        std::fs::remove_file(&file).unwrap();
    }
}
