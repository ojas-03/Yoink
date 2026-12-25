//! What a copy of files consists of (phase-5 plan P5-T2): one entry per
//! file or folder, in an order in which each can be created.
//!
//! A [`Manifest`] is built entry by entry and checked on the way, on the
//! PC that offers it and again on the one that receives it (invariant
//! I8). What passes cannot leave the folder it is pasted into, open a
//! device or use up the memory. File names are personal: `Debug` never
//! prints them (invariant I6).

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::CodecError;

/// Most files and folders in one copy.
pub const MAX_FILE_ENTRIES: usize = 100_000;

/// Longest path inside a copy, in UTF-16 units: what Windows' own list of
/// virtual files has room for.
pub const MAX_FILE_PATH_UTF16: usize = 259;

/// One file or folder of a copy.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Where it goes below the folder it is pasted into. Parts are
    /// separated by `/`, whatever the system does.
    pub path: String,
    /// Its size in bytes, 0 for a folder.
    pub size: u64,
    /// When it was last changed: 100-nanosecond steps since 1601, as
    /// Windows counts, or 0 when unknown.
    pub modified: u64,
    /// A folder.
    pub dir: bool,
}

impl fmt::Debug for FileEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileEntry")
            .field("path", &format_args!("<{} bytes>", self.path.len()))
            .field("size", &self.size)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// The files and folders of one copy. Every entry in it is safe to
/// create, and every folder comes before what is in it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    entries: Vec<FileEntry>,
    folders: HashSet<String>,
    total: u64,
}

impl fmt::Debug for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Manifest")
            .field("entries", &self.entries.len())
            .field("total", &self.total)
            .finish_non_exhaustive()
    }
}

impl Manifest {
    /// An empty one.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `entry` if it is safe and its folder is there already.
    pub fn push(&mut self, entry: FileEntry) -> Result<(), CodecError> {
        if self.entries.len() >= MAX_FILE_ENTRIES {
            return Err(CodecError::Invalid("too many files"));
        }
        check_path(&entry.path)?;
        if let Some((folder, _)) = entry.path.rsplit_once('/')
            && !self.folders.contains(folder)
        {
            return Err(CodecError::Invalid("file outside the copied folders"));
        }
        let total = self.total.checked_add(entry.size);
        self.total = match total.filter(|_| !entry.dir || entry.size == 0) {
            // Sizes and places in files are signed in Windows.
            Some(total) if i64::try_from(total).is_ok() => total,
            _ => return Err(CodecError::Invalid("impossible file size")),
        };
        if entry.dir {
            self.folders.insert(entry.path.clone());
        }
        self.entries.push(entry);
        Ok(())
    }

    /// The entries, folders before their contents.
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// All file sizes together.
    pub fn total_bytes(&self) -> u64 {
        self.total
    }
}

impl TryFrom<Vec<FileEntry>> for Manifest {
    type Error = CodecError;

    fn try_from(entries: Vec<FileEntry>) -> Result<Self, CodecError> {
        entries
            .into_iter()
            .try_fold(Self::new(), |mut manifest, entry| {
                manifest.push(entry)?;
                Ok(manifest)
            })
    }
}

/// Checks that `path` stays inside the folder it is pasted into and that
/// Windows can create every part of it as named.
pub fn check_path(path: &str) -> Result<(), CodecError> {
    if path.encode_utf16().count() > MAX_FILE_PATH_UTF16 {
        return Err(CodecError::Invalid("file path too long"));
    }
    path.split('/').try_for_each(check_part)
}

/// Checks one part of a path: the name of a file or folder.
fn check_part(name: &str) -> Result<(), CodecError> {
    // Windows drops dots and spaces at the end, which also makes "." and
    // ".." of what looks like something else.
    if name.is_empty() || name.ends_with(['.', ' ']) {
        return Err(CodecError::Invalid("file name Windows would change"));
    }
    if name.contains(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c)) {
        return Err(CodecError::Invalid("character no file name may have"));
    }
    // They hide what a file is: "photo[RLO]gpj.exe" reads "photoexe.jpg".
    if name.contains(|c: char| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')) {
        return Err(CodecError::Invalid("disguised file name"));
    }
    if opens_a_device(name) {
        return Err(CodecError::Invalid("name of a device"));
    }
    Ok(())
}

/// Whether Windows opens a device instead of a file for `name`: `CON`,
/// `NUL`, `COM1` and so on, whatever follows the first dot.
fn opens_a_device(name: &str) -> bool {
    const PORTS: [char; 13] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³',
    ];
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = |port: &str| {
        stem.strip_prefix(port)
            .is_some_and(|n| n.chars().count() == 1 && n.contains(PORTS))
    };
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use proptest::prelude::*;

    use super::*;

    fn file(path: &str, size: u64) -> FileEntry {
        FileEntry {
            path: path.to_owned(),
            size,
            modified: 133_800_000_000_000_000,
            dir: false,
        }
    }

    fn folder(path: &str) -> FileEntry {
        FileEntry {
            dir: true,
            ..file(path, 0)
        }
    }

    #[test]
    fn paths_cannot_leave_the_folder() {
        for path in [
            "",
            "/",
            "/etc",
            "a//b",
            "a/",
            ".",
            "..",
            "../x",
            "a/../../x",
            "a/..",
            "...",
            ".. ",
            r"..\x",
            r"a\b",
            r"\server\share\x",
            "C:",
            "C:/Windows/x",
            r"C:\x",
            "notes.txt:hidden",
            "a\0b",
        ] {
            assert!(check_path(path).is_err(), "{path:?} passed");
        }
        for path in [
            "a",
            "a/b/c.txt",
            ".gitignore",
            "..a",
            "a..b",
            "ünï côdé 日本.txt",
            "emoji 😀.png",
            "~$report.docx",
            "100% (final) [v2] {x} #1 & co.txt",
        ] {
            assert_eq!(check_path(path), Ok(()), "{path:?}");
        }
    }

    #[test]
    fn reserved_and_odd_names_are_refused() {
        for name in [
            "CON",
            "con",
            "nul.txt",
            "NUL .txt",
            "aux.tar.gz",
            "COM1",
            "com9.log",
            "LPT0",
            "COM¹",
            "CONIN$",
            "name.",
            "name ",
            "a<b",
            "a|b",
            "a?b",
            "a*b",
            "a\"b",
            "tab\tname",
            "bell\u{7}",
            "photo\u{202E}gpj.exe",
            "x\u{2066}y",
        ] {
            assert!(check_path(name).is_err(), "{name:?} passed");
            assert!(check_path(&format!("{name}/x")).is_err(), "{name:?} passed");
            assert!(check_path(&format!("x/{name}")).is_err(), "{name:?} passed");
        }
        for name in [
            "CONSOLE",
            "COM10",
            "COM",
            "nullable",
            "com1x",
            "auxiliary.c",
        ] {
            assert_eq!(check_path(name), Ok(()), "{name:?}");
        }
        // The limit counts as Windows does: this character takes two.
        let long = "😀".repeat(MAX_FILE_PATH_UTF16 / 2);
        assert_eq!(check_path(&long), Ok(()));
        assert!(check_path(&format!("{long}ab")).is_err());
    }

    #[test]
    fn a_folder_comes_before_what_is_in_it() {
        let mut manifest = Manifest::new();
        manifest.push(folder("trip")).unwrap();
        manifest.push(folder("trip/empty")).unwrap();
        manifest.push(file("trip/a.jpg", 5)).unwrap();
        manifest.push(file("loose.txt", 7)).unwrap();
        assert_eq!(manifest.total_bytes(), 12);
        for stray in ["other/a.jpg", "trip/day 2/a.jpg", "loose.txt/x"] {
            assert!(manifest.push(file(stray, 1)).is_err(), "{stray} passed");
        }
        assert_eq!(manifest.entries().len(), 4);
    }

    #[test]
    fn sizes_that_cannot_be_are_refused() {
        let mut manifest = Manifest::new();
        manifest.push(file("huge", i64::MAX as u64)).unwrap();
        assert!(manifest.push(file("more", 1)).is_err());
        assert!(manifest.push(file("most", u64::MAX)).is_err());
        manifest.push(file("empty", 0)).unwrap();
        assert_eq!(manifest.total_bytes(), i64::MAX as u64);
        let heavy = FileEntry {
            size: 1,
            ..folder("folder")
        };
        assert!(Manifest::new().push(heavy).is_err());
    }

    #[test]
    fn the_number_of_files_is_limited() {
        let entries = (0..MAX_FILE_ENTRIES).map(|n| file(&n.to_string(), 1));
        let mut manifest = Manifest::try_from(entries.collect::<Vec<_>>()).unwrap();
        assert!(manifest.push(file("one more", 1)).is_err());
    }

    /// Names are personal and never logged (I6).
    #[test]
    fn debug_shows_no_names() {
        let mut manifest = Manifest::new();
        manifest.push(folder("salary")).unwrap();
        manifest.push(file("salary/2026.xlsx", 5)).unwrap();
        let dump = format!("{manifest:?}");
        assert!(!dump.contains("salary") && !dump.contains("2026"), "{dump}");
    }

    proptest! {
        /// Whatever a peer sends: what passes stays below the folder it
        /// is pasted into.
        #[test]
        fn a_path_that_passes_stays_inside(path in r"[a-c./\\: ]{0,12}|\PC{0,40}") {
            if check_path(&path).is_ok() {
                let joined = std::path::Path::new("base").join(&path);
                let parts: Vec<_> = joined.components().collect();
                prop_assert_eq!(parts.len(), 1 + path.split('/').count());
                prop_assert!(parts.iter().all(|p| matches!(p, std::path::Component::Normal(_))));
            }
        }

        #[test]
        fn manifest_roundtrip_proptest(
            sizes in proptest::collection::vec(0u64..1 << 40, 0..40),
            modified in any::<u64>(),
        ) {
            let mut entries = vec![folder("d"), folder("d/é")];
            entries.extend(sizes.iter().enumerate().map(|(n, &size)| FileEntry {
                modified,
                ..file(&format!("d/é/{n}.bin"), size)
            }));
            let bytes = postcard::to_allocvec(&entries).unwrap();
            let back: Vec<FileEntry> = postcard::from_bytes(&bytes).unwrap();
            prop_assert_eq!(&back, &entries);
            let manifest = Manifest::try_from(back).unwrap();
            prop_assert_eq!(manifest.total_bytes(), sizes.iter().sum::<u64>());
            prop_assert_eq!(manifest.entries(), &entries[..]);
        }
    }
}
