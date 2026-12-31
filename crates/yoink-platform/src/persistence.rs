//! Where Yoink keeps its files, and the file primitives every store uses
//! (spec 3.9): atomic replace, size-bounded reads and moving a corrupt
//! file aside. Pure `std::fs`; the file formats belong to the callers.
//! Nothing here reads or logs file contents beyond returning them.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The folder created under the per-user config and data directories.
const APP_DIR_NAME: &str = "Yoink";

/// How many times a rename onto the target is attempted. Windows refuses
/// the replace with `PermissionDenied` while another handle has the target
/// open or a concurrent rename onto it is in flight; those windows are
/// short, so a few yields are enough and no sleep is needed.
const RENAME_ATTEMPTS: u32 = 20;

/// The highest numbered suffix tried when quarantine names collide. A
/// file that fails to load this many times in one second points to a
/// bigger problem; giving up beats overwriting an earlier copy.
pub const MAX_QUARANTINE_SUFFIX: u32 = 100;

/// Makes temp file names unique between threads of this process; the
/// process id makes them unique between processes.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The per-user directories Yoink stores its files in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// Roaming settings, identity, trust store and saved rooms
    /// (`%APPDATA%\Yoink`).
    pub config_dir: PathBuf,
    /// Machine-local data such as logs (`%LOCALAPPDATA%\Yoink`).
    pub local_data_dir: PathBuf,
    /// Where files go that others send to this PC: the user's Downloads folder.
    pub downloads_dir: PathBuf,
}

impl AppPaths {
    /// The real locations for the current user, or `None` if the OS does
    /// not report them. Creates nothing.
    pub fn detect() -> Option<Self> {
        let local_data_dir = dirs::data_local_dir()?.join(APP_DIR_NAME);
        Some(Self {
            config_dir: dirs::config_dir()?.join(APP_DIR_NAME),
            downloads_dir: dirs::download_dir().unwrap_or_else(|| downloads_in(&local_data_dir)),
            local_data_dir,
        })
    }

    /// Explicit roots, for tests and portable setups.
    pub fn with_root(config_dir: PathBuf, local_data_dir: PathBuf) -> Self {
        Self {
            config_dir,
            downloads_dir: downloads_in(&local_data_dir),
            local_data_dir,
        }
    }

    /// The settings file.
    pub fn config_toml(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// The encrypted device identity.
    pub fn identity_bin(&self) -> PathBuf {
        self.config_dir.join("identity.bin")
    }

    /// The trust store of paired devices.
    pub fn trust_json(&self) -> PathBuf {
        self.config_dir.join("trust.json")
    }

    /// The saved rooms list.
    pub fn rooms_json(&self) -> PathBuf {
        self.config_dir.join("rooms.json")
    }

    /// The host's last accepted monitor layout.
    pub fn layouts_json(&self) -> PathBuf {
        self.config_dir.join("layouts.json")
    }

    /// Files from other PCs that may still be pasted. Emptied on start and
    /// removed on exit.
    pub fn files_cache(&self) -> PathBuf {
        self.local_data_dir.join("files")
    }

    /// The rolling log directory.
    pub fn logs_dir(&self) -> PathBuf {
        self.local_data_dir.join("logs")
    }
}

/// For a copy of Yoink that has nothing to do with the user's own folders.
fn downloads_in(local_data_dir: &Path) -> PathBuf {
    local_data_dir.join("Downloads")
}

/// Why a persistence operation failed. Messages name paths and sizes,
/// never file contents.
#[derive(Debug, thiserror::Error)]
pub enum PersistenceError {
    /// The OS refused an operation on `path`.
    #[error("io error at {path}: {source}")]
    Io {
        /// The file or directory the failed operation was on.
        path: PathBuf,
        /// The underlying OS error.
        #[source]
        source: io::Error,
    },

    /// A value could not be encoded, or breaks a limit and was not written.
    #[error("serialize error: {0}")]
    Serialize(String),

    /// A file is larger than the caller allows, so it was not read.
    #[error("file at {path} is {len} bytes, over the {max}-byte limit")]
    TooLarge {
        /// The oversized file.
        path: PathBuf,
        /// Its size in bytes, or at least how much was seen of it.
        len: u64,
        /// The limit it broke.
        max: u64,
    },
}

/// Builds a [`PersistenceError::Io`] for `path`.
fn io_error(path: &Path) -> impl FnOnce(io::Error) -> PersistenceError + '_ {
    move |source| PersistenceError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The final component of `path`, or an `Io` error if it has none.
fn file_name_of(path: &Path) -> Result<&std::ffi::OsStr, PersistenceError> {
    path.file_name().ok_or_else(|| {
        io_error(path)(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no file name",
        ))
    })
}

/// Replaces the file at `path` with `bytes` so that a reader, or the disk
/// after a crash, sees either the old content or the new, never a mix.
/// Creates the parent directory if needed. Writes a uniquely named temp
/// file next to the target, flushes it to disk and renames it over the
/// target; on any failure the temp file is removed.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), PersistenceError> {
    let file_name = file_name_of(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(io_error(parent))?;

    let mut temp_name = OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = parent.join(temp_name);

    let result = write_synced(&temp, bytes)
        .map_err(io_error(&temp))
        .and_then(|()| rename_with_retry(&temp, path).map_err(io_error(path)));
    if result.is_err() {
        // Best effort: the temp file may not exist if creating it failed.
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Creates `path`, which must not exist, writes `bytes` and flushes them
/// to disk. The handle is closed on return.
fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Renames `from` onto `to`, replacing it, retrying while Windows reports
/// the target as busy.
fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 1;
    loop {
        match fs::rename(from, to) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < RENAME_ATTEMPTS => {
                attempt += 1;
                std::thread::yield_now();
            }
            other => return other,
        }
    }
}

/// Moves a file that failed to load aside, to
/// `<file name>.corrupt.<unix_secs>` in the same directory, adding `.1`,
/// `.2`, ... up to [`MAX_QUARANTINE_SUFFIX`] if that name is taken. Returns
/// the new path so the caller can tell the user where it went.
pub fn quarantine_corrupt_file(path: &Path, unix_secs: u64) -> Result<PathBuf, PersistenceError> {
    let mut base = file_name_of(path)?.to_os_string();
    base.push(format!(".corrupt.{unix_secs}"));
    for suffix in 0..=MAX_QUARANTINE_SUFFIX {
        let mut name = base.clone();
        if suffix > 0 {
            name.push(format!(".{suffix}"));
        }
        let target = path.with_file_name(name);
        // Yoink runs as a single instance, so nothing else creates
        // quarantine files between this check and the rename.
        if target.try_exists().map_err(io_error(&target))? {
            continue;
        }
        fs::rename(path, &target).map_err(io_error(path))?;
        return Ok(target);
    }
    Err(io_error(path)(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every quarantine name for this file is taken",
    )))
}

/// Reads the whole file at `path` if it is at most `max_bytes` long.
/// Returns `Ok(None)` if it does not exist and [`PersistenceError::TooLarge`]
/// without reading the content if it is larger, including a file that
/// grows past the limit while it is being read.
pub fn read_bounded(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, PersistenceError> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(path)(e)),
    };
    let too_large = |len| PersistenceError::TooLarge {
        path: path.to_path_buf(),
        len,
        max: max_bytes,
    };
    let len = file.metadata().map_err(io_error(path))?.len();
    if len > max_bytes {
        return Err(too_large(len));
    }
    // `len` is within the caller's limit, so preallocating it is bounded.
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io_error(path))?;
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read > max_bytes {
        return Err(too_large(read));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Distinguishes test directories created by one test process.
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh directory under the system temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("yoink-test-{}-{n}-{label}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The names of every entry in `dir`, sorted.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn app_paths_with_root_builds_expected_file_names() {
        let paths = AppPaths::with_root(PathBuf::from("C:/cfg"), PathBuf::from("C:/local"));
        assert_eq!(paths.config_dir, PathBuf::from("C:/cfg"));
        assert_eq!(paths.local_data_dir, PathBuf::from("C:/local"));
        assert_eq!(paths.config_toml(), Path::new("C:/cfg").join("config.toml"));
        assert_eq!(
            paths.identity_bin(),
            Path::new("C:/cfg").join("identity.bin")
        );
        assert_eq!(paths.trust_json(), Path::new("C:/cfg").join("trust.json"));
        assert_eq!(paths.rooms_json(), Path::new("C:/cfg").join("rooms.json"));
        assert_eq!(
            paths.layouts_json(),
            Path::new("C:/cfg").join("layouts.json")
        );
        assert_eq!(paths.logs_dir(), Path::new("C:/local").join("logs"));

        // The real locations end in the app folder; nothing is created.
        if let Some(real) = AppPaths::detect() {
            assert!(real.config_dir.ends_with("Yoink"));
            assert!(real.local_data_dir.ends_with("Yoink"));
            assert_ne!(real.config_dir, real.local_data_dir);
        }
    }

    #[test]
    fn atomic_write_leaves_no_temp_files_after_overwrite() {
        let dir = TestDir::new("overwrite");
        // The parent directory is created when missing.
        let nested = dir.path().join("nested");
        let target = nested.join("config.toml");
        atomic_write(&target, b"first version").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first version");
        atomic_write(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        assert_eq!(entries(&nested), ["config.toml"]);
        // An empty payload is a valid write.
        atomic_write(&target, b"").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"");
        assert_eq!(entries(&nested), ["config.toml"]);
    }

    #[test]
    fn atomic_write_into_blocked_directory_returns_typed_io_error_and_no_temp_file() {
        let dir = TestDir::new("blocked");
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"a regular file").unwrap();

        for target in [
            blocker.join("config.toml"),
            blocker.join("sub").join("x.json"),
        ] {
            match atomic_write(&target, b"payload") {
                Err(PersistenceError::Io { path, .. }) => assert!(path.starts_with(&blocker)),
                other => panic!("expected an Io error, got {other:?}"),
            }
        }
        // The blocker is untouched and nothing else was created.
        assert_eq!(fs::read(&blocker).unwrap(), b"a regular file");
        assert_eq!(entries(dir.path()), ["blocker"]);

        // A target that is a directory cannot be replaced; the temp file
        // written next to it is cleaned up.
        let taken = dir.path().join("taken");
        fs::create_dir(&taken).unwrap();
        match atomic_write(&taken, b"payload") {
            Err(PersistenceError::Io { path, .. }) => assert_eq!(path, taken),
            other => panic!("expected an Io error, got {other:?}"),
        }
        assert_eq!(entries(dir.path()), ["blocker", "taken"]);
    }

    #[test]
    fn quarantine_renames_aside_with_timestamp_and_avoids_collisions() {
        const SECS: u64 = 1_700_000_000;
        let dir = TestDir::new("quarantine");
        let target = dir.path().join("rooms.json");

        fs::write(&target, b"bad one").unwrap();
        let first = quarantine_corrupt_file(&target, SECS).unwrap();
        assert_eq!(first, dir.path().join("rooms.json.corrupt.1700000000"));
        assert!(!target.exists());
        assert_eq!(fs::read(&first).unwrap(), b"bad one");

        // Same second again: the earlier copy is kept, a suffix is added.
        fs::write(&target, b"bad two").unwrap();
        let second = quarantine_corrupt_file(&target, SECS).unwrap();
        assert_eq!(second, dir.path().join("rooms.json.corrupt.1700000000.1"));
        fs::write(&target, b"bad three").unwrap();
        let third = quarantine_corrupt_file(&target, SECS).unwrap();
        assert_eq!(third, dir.path().join("rooms.json.corrupt.1700000000.2"));
        assert_eq!(fs::read(&first).unwrap(), b"bad one");
        assert_eq!(fs::read(&second).unwrap(), b"bad two");
        assert_eq!(fs::read(&third).unwrap(), b"bad three");

        // A missing file is a typed error.
        assert!(matches!(
            quarantine_corrupt_file(&target, SECS + 1),
            Err(PersistenceError::Io { .. })
        ));

        // Once every suffix is taken it gives up instead of overwriting.
        for n in 3..=MAX_QUARANTINE_SUFFIX {
            let taken = dir.path().join(format!("rooms.json.corrupt.{SECS}.{n}"));
            fs::write(taken, b"").unwrap();
        }
        fs::write(&target, b"bad last").unwrap();
        assert!(matches!(
            quarantine_corrupt_file(&target, SECS),
            Err(PersistenceError::Io { .. })
        ));
        assert_eq!(fs::read(&target).unwrap(), b"bad last");
        assert_eq!(fs::read(&first).unwrap(), b"bad one");
    }

    #[test]
    fn read_bounded_returns_none_for_missing_and_too_large_for_oversized() {
        let dir = TestDir::new("bounded");
        let target = dir.path().join("trust.json");
        assert!(read_bounded(&target, 16).unwrap().is_none());

        fs::write(&target, b"0123456789abcdef").unwrap();
        assert_eq!(
            read_bounded(&target, 16).unwrap().unwrap(),
            b"0123456789abcdef"
        );
        match read_bounded(&target, 15) {
            Err(PersistenceError::TooLarge { path, len, max }) => {
                assert_eq!((path, len, max), (target.clone(), 16, 15));
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }

        // A directory is an I/O error, not "missing".
        assert!(matches!(
            read_bounded(dir.path(), 16),
            Err(PersistenceError::Io { .. })
        ));
    }

    #[test]
    fn concurrent_writers_last_write_wins_without_torn_file() {
        const THREADS: u8 = 8;
        const WRITES_PER_THREAD: u8 = 5;
        const PAYLOAD_BYTES: usize = 64 * 1024;

        let dir = TestDir::new("concurrent");
        let target = dir.path().join("rooms.json");
        // Every payload is one distinct byte repeated, so a torn or mixed
        // file is detectable.
        let payload =
            |thread: u8, write: u8| vec![thread * WRITES_PER_THREAD + write; PAYLOAD_BYTES];

        let oks: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|thread| {
                    let target = &target;
                    scope.spawn(move || {
                        let mut oks = 0;
                        for write in 0..WRITES_PER_THREAD {
                            match atomic_write(target, &payload(thread, write)) {
                                Ok(()) => oks += 1,
                                Err(PersistenceError::Io { .. }) => {}
                                Err(other) => panic!("unexpected error {other:?}"),
                            }
                        }
                        oks
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert!(oks >= 1);

        let content = fs::read(&target).unwrap();
        assert_eq!(content.len(), PAYLOAD_BYTES);
        let first = content[0];
        assert!(first < THREADS * WRITES_PER_THREAD);
        assert!(content.iter().all(|&b| b == first), "torn file");
        assert_eq!(entries(dir.path()), ["rooms.json"]);
    }
}
