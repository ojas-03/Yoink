//! What a cursor takes along from PC to PC, in the words that stand beside it.

use std::fmt;

/// What a cursor carries, or why it carries nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorLoad {
    /// Files and folders.
    Files {
        /// How many files there are, those in folders too.
        files: u64,
        /// Their size together.
        bytes: u64,
    },
    /// What was dragged is no list of files, and stays where it was.
    NotFiles,
    /// The user does not share files between these two PCs.
    NotShared,
    /// The button was released before the drag could go on.
    TooEarly,
    /// Whoever comes from another PC has pressed something in Yoink itself.
    NotYours,
}

impl fmt::Display for CursorLoad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Files { files: 0, .. } => f.write_str("Empty folder"),
            Self::Files { files: 1, bytes } => write!(f, "1 file, {}", format_size(bytes)),
            Self::Files { files, bytes } => write!(f, "{files} files, {}", format_size(bytes)),
            Self::NotFiles => f.write_str("Only files can be taken along"),
            Self::NotShared => f.write_str("Files are not shared with this PC"),
            Self::TooEarly => f.write_str("Let go too early, nothing was dropped"),
            Self::NotYours => f.write_str("Only this PC's own mouse can use Yoink"),
        }
    }
}

/// A byte count in the unit that keeps it readable ("840 B", "4.0 KB",
/// "32.0 MB", "668 MB", "4.7 GB").
pub fn format_size(bytes: u64) -> String {
    if bytes < 1_024 {
        return format!("{bytes} B");
    }
    let (mut size, mut unit) = (bytes as f64 / 1_024.0, "KB");
    for larger in ["MB", "GB", "TB"] {
        if size >= 999.5 {
            (size, unit) = (size / 1_024.0, larger);
        }
    }
    let decimals = usize::from(size < 99.95);
    format!("{size:.decimals$} {unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_load_is_counted_in_files() {
        let files = |files, bytes| CursorLoad::Files { files, bytes }.to_string();
        assert_eq!(files(0, 0), "Empty folder");
        assert_eq!(files(1, 900), "1 file, 900 B");
        assert_eq!(files(3, 12 << 20), "3 files, 12.0 MB");
        assert_eq!(files(10_000, 5 << 30), "10000 files, 5.0 GB");
    }
}
