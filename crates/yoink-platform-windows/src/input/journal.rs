//! The held-key crash journal (phase-3 §1.5, I10).
//!
//! While the injector holds keys down the set is mirrored to
//! `state/held-keys` under the data dir, so a process killed mid-session
//! leaves a record of what it pressed. On construction the injector
//! sweeps: key-ups are injected for every recorded key and the file is
//! removed. Writes go through [`atomic_write`] — a crash mid-write
//! leaves the previous file or a stray temp file, never a torn one —
//! and all I/O is best-effort: a lost journal only loses a
//! crash-recovery opportunity, never an injected event.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use yoink_platform::{HeldKey, atomic_write, read_bounded};

/// Upper bound on the journal file. A record is [`RECORD_LEN`] bytes and
/// a keyboard holds at most ~110 keys, so this bounds ~800 held keys.
const MAX_JOURNAL_BYTES: u64 = 4 * 1024;

/// Bytes per record: scan code (u16 LE), vk (u16 LE), extended flag (u8).
const RECORD_LEN: usize = 5;

/// The `state/held-keys` file under the data dir.
#[derive(Debug)]
pub(crate) struct HeldKeyJournal {
    path: PathBuf,
}

impl HeldKeyJournal {
    /// The journal for `data_dir`.
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("state").join("held-keys"),
        }
    }

    /// Mirrors `keys` to disk: a non-empty set is written atomically, an
    /// empty set removes the file. Failures are ignored — journaling is
    /// best-effort next to real injection.
    pub(crate) fn sync(&self, keys: &BTreeSet<HeldKey>) {
        if keys.is_empty() {
            let _ = std::fs::remove_file(&self.path);
        } else {
            let _ = atomic_write(&self.path, &encode(keys));
        }
    }

    /// Reads the stale journal and removes the file, whatever its state.
    /// A corrupt or unreadable file still comes away — it cannot recover
    /// anyway — so the sweep never wedges on it.
    pub(crate) fn take(&self) -> Vec<HeldKey> {
        let keys = match read_bounded(&self.path, MAX_JOURNAL_BYTES) {
            Ok(Some(bytes)) => decode(&bytes),
            _ => Vec::new(),
        };
        let _ = std::fs::remove_file(&self.path);
        keys
    }
}

/// The record format: one [`RECORD_LEN`]-byte record per key, in set order.
fn encode(keys: &BTreeSet<HeldKey>) -> Vec<u8> {
    let mut out = Vec::with_capacity(keys.len() * RECORD_LEN);
    for key in keys {
        out.extend_from_slice(&key.scan_code.to_le_bytes());
        out.extend_from_slice(&key.vk.to_le_bytes());
        out.push(u8::from(key.extended));
    }
    out
}

/// Reads [`encode`]'s records back; a trailing partial record is ignored.
fn decode(bytes: &[u8]) -> Vec<HeldKey> {
    bytes
        .as_chunks::<RECORD_LEN>()
        .0
        .iter()
        .map(|r| HeldKey {
            scan_code: u16::from_le_bytes([r[0], r[1]]),
            vk: u16::from_le_bytes([r[2], r[3]]),
            extended: r[4] != 0,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::input::inject::{Out, WinInputInjector};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE};
    use yoink_platform::InputInjector;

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

    #[test]
    fn journal_written_cleared_and_swept_on_start() {
        let dir = TestDir::new("journal");
        let journal = HeldKeyJournal::new(dir.path());
        let file = dir.path().join("state").join("held-keys");

        let mut keys = BTreeSet::new();
        keys.insert(HeldKey {
            scan_code: 0x1e,
            vk: 0x41,
            extended: false,
        });
        keys.insert(HeldKey {
            scan_code: 0,
            vk: 0x13,
            extended: true,
        });

        // Written while keys are held, decodable back to the same set.
        journal.sync(&keys);
        assert!(file.exists());
        assert_eq!(
            decode(&fs::read(&file).unwrap()),
            keys.iter().copied().collect::<Vec<_>>()
        );

        // Emptied set removes the file.
        journal.sync(&BTreeSet::new());
        assert!(!file.exists());

        // A file left behind — the killed-mid-session case — is swept by
        // a new injector: the recorded keys get ups through SendInput
        // (stubbed) and the file is removed.
        journal.sync(&keys);
        let mut ups: Vec<Out> = Vec::new();
        {
            let injector =
                WinInputInjector::new_with(dir.path().to_path_buf(), |outs: &[Out]| {
                    ups.extend_from_slice(outs);
                    Ok(())
                });
            assert!(injector.held().keys.is_empty());
        }
        assert!(!file.exists());
        assert_eq!(ups.len(), 2);
        // The vk-only recorded key replays via the vk path, the scancode
        // key via the scancode path — both as key-ups.
        assert!(ups.iter().any(|o| matches!(
            o,
            Out::Key { vk: 0x13, scan: 0, flags } if flags.contains(KEYEVENTF_KEYUP)
        )));
        assert!(ups.iter().any(|o| matches!(
            o,
            Out::Key { vk: 0, scan: 0x1e, flags }
                if flags.contains(KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP)
        )));
    }
}
