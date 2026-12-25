//! Files and folders found on this PC for a copy (phase-5 plan P5-T2).

use std::fmt;
use std::path::PathBuf;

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
