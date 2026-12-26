//! Finds all that belongs to a copy of files and folders.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::found_files::{FindFilesError, FoundFile, FoundFiles, file_time};

/// Lists the files and folders `copied` and all that is in them, at most
/// `most`. Setting `stop` ends it soon. It may take seconds and belongs
/// on a thread of its own.
pub fn find_files(
    copied: &[PathBuf],
    most: usize,
    stop: &AtomicBool,
) -> Result<FoundFiles, FindFilesError> {
    let mut found = FoundFiles::default();
    let mut names = HashSet::new();
    for root in copied {
        let Some(name) = root.file_name().and_then(OsStr::to_str) else {
            found.unnamed += 1;
            continue;
        };
        // Search results may hold equal names from different folders.
        let mut todo = vec![(root.clone(), free_name(name, &mut names))];
        while let Some((source, path)) = todo.pop() {
            if stop.load(Ordering::Relaxed) {
                return Err(FindFilesError::Stopped);
            }
            let Ok(meta) = fs::symlink_metadata(&source) else {
                found.unreadable += 1;
                continue;
            };
            // Also true for junctions, but not for the files OneDrive
            // keeps online: those are read like any other.
            if meta.is_symlink() {
                found.links += 1;
                continue;
            }
            if meta.is_dir() {
                let first = todo.len();
                match fs::read_dir(&source) {
                    Ok(children) => {
                        for child in children {
                            match child.map(|c| (c.path(), c.file_name().into_string())) {
                                Ok((at, Ok(name))) => todo.push((at, format!("{path}/{name}"))),
                                Ok((_, Err(_))) => found.unnamed += 1,
                                Err(_) => found.unreadable += 1,
                            }
                            if found.files.len() + todo.len() >= most {
                                return Err(FindFilesError::TooMany);
                            }
                        }
                    }
                    Err(_) => found.unreadable += 1,
                }
                // The last one is taken first.
                todo[first..].reverse();
            }
            if found.files.len() >= most {
                return Err(FindFilesError::TooMany);
            }
            found.files.push(FoundFile {
                path,
                source,
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified: file_time(&meta),
                dir: meta.is_dir(),
                zone: 0,
            });
        }
    }
    Ok(found)
}

/// `name`, or `name (2)` and so on when `taken` already has it. Windows
/// compares names without case.
fn free_name(name: &str, taken: &mut HashSet<String>) -> String {
    let (stem, ending) = match name.rsplit_once('.') {
        Some((stem, ending)) if !stem.is_empty() => (stem, format!(".{ending}")),
        _ => (name, String::new()),
    };
    std::iter::once(name.to_owned())
        .chain((2..).map(|n| format!("{stem} ({n}){ending}")))
        .find(|candidate| taken.insert(candidate.to_lowercase()))
        .unwrap_or_else(|| name.to_owned())
}

#[cfg(all(test, windows))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::os::windows::fs::MetadataExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::AtomicU32;

    use super::*;

    /// A folder of its own for one test, removed afterwards.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("yoink-find-files-{}-{n}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, path: &str, bytes: usize) -> PathBuf {
            let at = self.0.join(path);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(&at, vec![7; bytes]).unwrap();
            at
        }

        fn folder(&self, path: &str) -> PathBuf {
            let at = self.0.join(path);
            fs::create_dir_all(&at).unwrap();
            at
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn junction(link: &Path, target: &Path) {
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    fn find(copied: &[PathBuf]) -> FoundFiles {
        find_files(copied, 1_000, &AtomicBool::new(false)).unwrap()
    }

    fn paths(found: &FoundFiles) -> Vec<&str> {
        found.files.iter().map(|f| f.path.as_str()).collect()
    }

    #[test]
    fn a_tree_is_listed_folders_first() {
        let dir = Folder::new();
        dir.file("trip/b.txt", 20);
        dir.file("trip/a day/x.bin", 0);
        dir.file("trip/a day/y.bin", 3);
        let loose = dir.file("loose ünï.txt", 5);
        let found = find(&[dir.0.join("trip"), loose.clone()]);
        assert_eq!(
            paths(&found),
            [
                "trip",
                "trip/a day",
                "trip/a day/x.bin",
                "trip/a day/y.bin",
                "trip/b.txt",
                "loose ünï.txt",
            ]
        );
        let sizes: Vec<_> = found.files.iter().map(|f| (f.size, f.dir)).collect();
        let (file, folder) = (false, true);
        let wanted = [
            (0, folder),
            (0, folder),
            (0, file),
            (3, file),
            (20, file),
            (5, file),
        ];
        assert_eq!(sizes, wanted);
        let last = found.files.last().unwrap();
        assert_eq!(last.source, loose);
        assert_eq!(
            last.modified,
            fs::metadata(&loose).unwrap().last_write_time()
        );
        assert_eq!((found.links, found.unreadable, found.unnamed), (0, 0, 0));
    }

    #[test]
    fn empty_folders_are_kept() {
        let dir = Folder::new();
        dir.folder("empty/also empty");
        assert_eq!(
            paths(&find(&[dir.0.join("empty")])),
            ["empty", "empty/also empty"]
        );
    }

    /// A link may lead anywhere: out of what was copied, or in a circle.
    #[test]
    fn walk_skips_links() {
        let dir = Folder::new();
        let secret = dir.folder("elsewhere");
        dir.file("elsewhere/secret.txt", 9);
        let copied = dir.folder("copied");
        dir.file("copied/a.txt", 1);
        junction(&copied.join("out"), &secret);
        junction(&copied.join("circle"), &copied);
        let found = find(&[copied]);
        assert_eq!(paths(&found), ["copied", "copied/a.txt"]);
        assert_eq!(found.links, 2);
        // A copied link itself is none either.
        junction(&dir.0.join("link"), &secret);
        let found = find(&[dir.0.join("link")]);
        assert_eq!((found.files.len(), found.links), (0, 1));
    }

    #[test]
    fn deep_folders_are_followed_past_260_characters() {
        let dir = Folder::new();
        let deep = ["a folder with quite a long name"; 12].join("/");
        dir.file(&format!("top/{deep}/end.txt"), 4);
        let found = find(&[dir.0.join("top")]);
        assert_eq!(found.files.len(), 14);
        let end = found.files.last().unwrap();
        assert_eq!(
            (end.size, end.path.len()),
            (4, "top//end.txt".len() + deep.len())
        );
        assert_eq!(fs::read(&end.source).unwrap(), [7; 4]);
    }

    #[test]
    fn equal_names_from_different_folders_are_told_apart() {
        let dir = Folder::new();
        let copied = [
            dir.file("one/a.txt", 1),
            dir.file("two/A.TXT", 2),
            dir.file("three/a.txt", 3),
            dir.folder("one/.git"),
            dir.folder("two/.git"),
        ];
        let found = find(&copied);
        assert_eq!(
            paths(&found),
            ["a.txt", "A (2).TXT", "a (3).txt", ".git", ".git (2)"]
        );
    }

    #[test]
    fn missing_files_and_whole_drives_are_counted() {
        let dir = Folder::new();
        let copied = [
            dir.0.join("gone.txt"),
            PathBuf::from("C:\\"),
            dir.file("a", 1),
        ];
        let found = find(&copied);
        assert_eq!(paths(&found), ["a"]);
        assert_eq!((found.unreadable, found.unnamed), (1, 1));
    }

    #[test]
    fn it_ends_at_the_limit_and_on_request() {
        let dir = Folder::new();
        for n in 0..5 {
            dir.file(&format!("many/{n}.txt"), 1);
        }
        let many = [dir.0.join("many")];
        let go = AtomicBool::new(false);
        assert_eq!(find_files(&many, 6, &go).unwrap().files.len(), 6);
        assert_eq!(find_files(&many, 5, &go), Err(FindFilesError::TooMany));
        let stop = AtomicBool::new(true);
        assert_eq!(find_files(&many, 6, &stop), Err(FindFilesError::Stopped));
    }
}
