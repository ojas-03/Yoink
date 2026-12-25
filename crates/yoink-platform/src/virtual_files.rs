//! Files that are on another PC while they are pasted here (phase-5 plan
//! P5-T4, ADR 0003).

use std::fmt;

/// One file or folder that can be pasted.
#[derive(Clone, PartialEq, Eq)]
pub struct VirtualFile {
    /// Where it goes below the folder it is pasted into, its parts
    /// separated by `/`.
    pub path: String,
    /// Its size in bytes, 0 for a folder.
    pub size: u64,
    /// When it was last changed, in 100-nanosecond steps since 1601; 0 when
    /// unknown.
    pub modified: u64,
    /// A folder.
    pub dir: bool,
}

impl fmt::Debug for VirtualFile {
    /// File names are personal and never logged (invariant I6).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VirtualFile")
            .field("size", &self.size)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// Files whose contents come from somewhere else while they are pasted.
pub trait VirtualFiles: Send + Sync {
    /// All files and folders, folders before what is in them.
    fn list(&self) -> Vec<VirtualFile>;

    /// Whether programs are pasting. Not all of them say so. The ones that
    /// do go on asking for file after file when one is refused, and say when
    /// they are done, whether or not they got everything.
    fn set_pasting(&self, _now: bool) {}

    /// Opens the file at `index` of the list. Files are opened one after
    /// the other; once a paste has ended, so has every later file of it.
    fn open(&self, index: usize) -> Result<Box<dyn VirtualRead>, VirtualReadError>;
}

/// The contents of one such file.
pub trait VirtualRead: Send {
    /// Reads from `at` on into `buf` and returns how many bytes, 0 only at
    /// the end. Waits until there are some.
    fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, VirtualReadError>;
}

/// Why reading failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VirtualReadError {
    /// Only this file cannot be had.
    #[error("the file cannot be read")]
    File,
    /// The paste was cancelled or broke off: no file comes any more.
    #[error("the copy has ended")]
    Ended,
}
