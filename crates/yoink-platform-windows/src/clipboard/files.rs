//! Copied image files for [`super::WinClipboard`] (ADR 0015): reading
//! the ones the user copied here, and keeping the ones that arrived from
//! a peer on disk for as long as they may be pasted.

use std::fs;
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use yoink_platform::{ClipboardError, ImageFile, MAX_IMAGE_FILES, is_image_name};

/// Bound on reading the copied files: a file on a dead network share
/// must not hold up every later copy.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Received copies kept on disk. More than one, because an app may still
/// be reading the previous copy's files when the next arrives.
const KEPT_COPIES: u32 = 4;

/// Bytes in a `DROPFILES` header.
const DROPFILES_BYTES: u32 = 20;

/// Whether every one of `paths` is named like an image, and there are
/// not too many. A mixed selection is not carried in part.
pub fn all_images(paths: &[PathBuf]) -> bool {
    (1..=MAX_IMAGE_FILES).contains(&paths.len())
        && paths.iter().all(|path| {
            path.file_name()
                .is_some_and(|name| is_image_name(&name.to_string_lossy()))
        })
}

/// Reads the copied files, at most `max_bytes` in total, within
/// [`READ_TIMEOUT`].
pub fn read_images(paths: Vec<PathBuf>, max_bytes: u64) -> Result<Vec<ImageFile>, ClipboardError> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("yoink-clipboard-files".to_string())
        .spawn(move || {
            let _ = tx.send(read_all(&paths, max_bytes));
        })
        .map_err(os_error)?;
    rx.recv_timeout(READ_TIMEOUT)
        .unwrap_or(Err(ClipboardError::Busy))
}

fn read_all(paths: &[PathBuf], max_bytes: u64) -> Result<Vec<ImageFile>, ClipboardError> {
    let mut total = 0;
    for path in paths {
        let meta = fs::metadata(path).map_err(os_error)?;
        if !meta.is_file() {
            return Err(ClipboardError::Empty);
        }
        total += meta.len();
    }
    if total > max_bytes {
        return Err(ClipboardError::TooLarge(total));
    }
    let mut left = max_bytes;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let mut bytes = Vec::new();
        // One byte over the limit tells a file that grew meanwhile.
        fs::File::open(path)
            .and_then(|file| file.take(left + 1).read_to_end(&mut bytes))
            .map_err(os_error)?;
        left = left
            .checked_sub(bytes.len() as u64)
            .ok_or(ClipboardError::TooLarge(max_bytes + 1))?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        files.push(ImageFile {
            name: name.into_owned(),
            bytes,
        });
    }
    Ok(files)
}

fn os_error(e: io::Error) -> ClipboardError {
    ClipboardError::Os(e.raw_os_error().unwrap_or_default() as u32)
}

/// The `CF_HDROP` payload naming `paths`.
pub fn drop_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&DROPFILES_BYTES.to_le_bytes());
    out.extend_from_slice(&[0; 12]); // drop point, "not client area"
    out.extend_from_slice(&1u32.to_le_bytes()); // wide characters
    let names = paths
        .iter()
        .flat_map(|path| path.as_os_str().encode_wide().chain([0]));
    for unit in names.chain([0]) {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// The folder received files live in while they may be pasted. Emptied
/// on start, in case the last run crashed, and removed on exit (I10).
#[derive(Debug)]
pub struct FileCache {
    root: PathBuf,
    next: AtomicU32,
}

impl FileCache {
    /// Takes over `root`, dropping whatever an earlier run left there.
    pub fn new(root: PathBuf) -> Self {
        let cache = Self {
            root,
            next: AtomicU32::new(0),
        };
        cache.clear();
        cache
    }

    /// Writes `files` into a new folder of their own and returns their
    /// paths. The names come from
    /// [`decode_image_files`](yoink_platform::decode_image_files), which
    /// made them safe.
    pub fn store(&self, files: &[ImageFile]) -> io::Result<Vec<PathBuf>> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let folder = self.root.join(format!("copy-{number}"));
        fs::create_dir_all(&folder)?;
        let paths = files
            .iter()
            .map(|file| {
                let path = folder.join(&file.name);
                fs::write(&path, &file.bytes).map(|()| path)
            })
            .collect();
        if let Some(old) = number.checked_sub(KEPT_COPIES) {
            remove(&self.root.join(format!("copy-{old}")));
        }
        paths
    }

    /// Removes every stored file.
    pub fn clear(&self) {
        remove(&self.root);
    }
}

/// Removes a folder that may not exist; a file an app still holds open
/// stays until the next sweep.
fn remove(folder: &Path) {
    if let Err(e) = fs::remove_dir_all(folder)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::debug!(error = %e, "clipboard cache folder not removed");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// A fresh folder under the temp dir, removed on drop.
    struct Folder(PathBuf);

    impl Folder {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!("yoink-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_whole_image_selections_count() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert!(all_images(&paths(&[r"C:\a\x.PNG", r"\\nas\p\y.jpeg"])));
        assert!(!all_images(&paths(&[r"C:\a\x.png", r"C:\a\notes.txt"])));
        assert!(!all_images(&paths(&[r"C:\a\folder"])));
        assert!(!all_images(&[]));
        let too_many = vec![PathBuf::from("a.png"); MAX_IMAGE_FILES + 1];
        assert!(!all_images(&too_many));
    }

    #[test]
    fn files_are_read_whole_or_not_at_all() {
        let dir = Folder::new("read");
        let (a, b) = (dir.file("a.png", b"12345"), dir.file("b.png", b"678"));
        let read = read_images(vec![a.clone(), b.clone()], 8).unwrap();
        assert_eq!(read[0].name, "a.png");
        assert_eq!(read[1].bytes, b"678");
        assert_eq!(
            read_images(vec![a.clone(), b], 7),
            Err(ClipboardError::TooLarge(8))
        );
        // Deleted between copy and crossing: an error, never half a copy.
        assert!(matches!(
            read_images(vec![a, dir.0.join("gone.png")], 100),
            Err(ClipboardError::Os(_))
        ));
        // A folder that happens to be called like an image.
        fs::create_dir(dir.0.join("dir.png")).unwrap();
        assert_eq!(
            read_images(vec![dir.0.join("dir.png")], 100),
            Err(ClipboardError::Empty)
        );
    }

    #[test]
    fn drop_list_is_a_wide_double_nul_terminated_list() {
        let list = drop_list(&[PathBuf::from(r"C:\é.png"), PathBuf::from("b")]);
        assert_eq!(&list[..4], &20u32.to_le_bytes());
        assert_eq!(&list[16..20], &1u32.to_le_bytes());
        let wide: Vec<u16> = list[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let expected: Vec<u16> = "C:\\é.png\0b\0\0".encode_utf16().collect();
        assert_eq!(wide, expected);
    }

    #[test]
    fn cache_keeps_the_latest_copies_and_cleans_up() {
        let dir = Folder::new("cache");
        let root = dir.0.join("clipboard");
        fs::create_dir_all(root.join("copy-77")).unwrap();
        let cache = FileCache::new(root.clone());
        assert!(!root.exists(), "leftovers of a crashed run are swept");
        let picture = [ImageFile {
            name: "p.png".to_owned(),
            bytes: vec![1, 2, 3],
        }];
        let stored: Vec<PathBuf> = (0..6)
            .map(|_| cache.store(&picture).unwrap().remove(0))
            .collect();
        assert_eq!(fs::read(&stored[5]).unwrap(), [1, 2, 3]);
        assert!(!stored[1].exists(), "old copies go");
        assert!(stored[2].exists(), "recent ones stay readable");
        cache.clear();
        assert!(!root.exists());
    }
}
