//! The held-key crash journal (phase-3 §1.5, I10).
//!
//! While the injector holds keys or mouse buttons down the set is mirrored
//! to `state/held-keys` under the data dir, so a process killed mid-session
//! leaves a record of what it pressed. On construction the injector
//! sweeps: ups are injected for everything recorded and the file is
//! removed. A write replaces the file in one step, so a crash leaves the
//! previous one or the new one, never a torn one. It does not wait for the
//! disk: after a power cut nothing is held any more. All I/O is best-effort: a
//! lost journal only loses a crash-recovery opportunity, never an injected
//! event.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use yoink_platform::{HeldKey, HeldState, MouseButton, read_bounded};

/// Upper bound on the journal file. A record is [`RECORD_LEN`] bytes and
/// a keyboard holds at most ~110 keys, so this bounds ~800 held keys.
const MAX_JOURNAL_BYTES: u64 = 4 * 1024;

/// Bytes per record: scan code (u16 LE), vk (u16 LE), extended flag (u8).
const RECORD_LEN: usize = 5;

/// Windows has virtual-key codes for mouse buttons too, which no key uses.
pub(crate) const BUTTON_KEYS: [(MouseButton, u16); 5] = [
    (MouseButton::Left, 0x01),
    (MouseButton::Right, 0x02),
    (MouseButton::Middle, 0x04),
    (MouseButton::X1, 0x05),
    (MouseButton::X2, 0x06),
];

/// The `state/held-keys` file under the data dir.
#[derive(Debug)]
pub(crate) struct HeldKeyJournal {
    path: PathBuf,
}

impl HeldKeyJournal {
    /// The journal for `data_dir`.
    pub(crate) fn new(data_dir: &Path) -> Self {
        let folder = data_dir.join("state");
        let _ = std::fs::create_dir_all(&folder);
        Self {
            path: folder.join("held-keys"),
        }
    }

    /// Mirrors what is `held` to disk: a non-empty set is written
    /// atomically, an empty set removes the file. Failures are ignored —
    /// journaling is best-effort next to real injection.
    pub(crate) fn sync(&self, held: &HeldState) {
        let buttons = BUTTON_KEYS.iter().filter(|(b, _)| held.buttons.contains(b));
        let buttons = buttons.map(|(_, vk)| HeldKey {
            scan_code: 0,
            vk: *vk,
            extended: false,
        });
        let keys: BTreeSet<HeldKey> = held.keys.iter().copied().chain(buttons).collect();
        if keys.is_empty() {
            let _ = std::fs::remove_file(&self.path);
        } else {
            let next = self.path.with_extension("next");
            let _ = std::fs::write(&next, encode(&keys))
                .and_then(|()| std::fs::rename(&next, &self.path));
        }
    }

    /// Reads the stale journal and removes the file, whatever its state.
    /// A corrupt or unreadable file still comes away — it cannot recover
    /// anyway — so the sweep never wedges on it.
    pub(crate) fn take(&self) -> HeldState {
        let mut held = HeldState::default();
        if let Ok(Some(bytes)) = read_bounded(&self.path, MAX_JOURNAL_BYTES) {
            for key in decode(&bytes) {
                match BUTTON_KEYS.iter().find(|(_, vk)| *vk == key.vk) {
                    Some((button, _)) => held.buttons.insert(*button),
                    None => held.keys.insert(key),
                };
            }
        }
        let _ = std::fs::remove_file(&self.path);
        held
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
        let keys = HeldState {
            keys,
            buttons: BTreeSet::new(),
        };
        journal.sync(&keys);
        assert!(file.exists());
        assert_eq!(
            decode(&fs::read(&file).unwrap()),
            keys.keys.iter().copied().collect::<Vec<_>>()
        );

        // And written anew.
        let one = HeldState {
            buttons: BTreeSet::from([MouseButton::Left]),
            ..HeldState::default()
        };
        journal.sync(&one);
        assert_eq!(journal.take(), one);
        let left: Vec<_> = fs::read_dir(file.parent().unwrap()).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");

        // Emptied set removes the file.
        journal.sync(&HeldState::default());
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

    /// A drag that a crash has cut short leaves a button down. One that has
    /// been clicked since is up again, and stays alone.
    #[test]
    fn a_button_left_down_is_released_on_the_next_start() {
        let dir = TestDir::new("journal-button");
        let journal = HeldKeyJournal::new(dir.path());
        for down in [true, false] {
            let held = HeldState {
                keys: BTreeSet::new(),
                buttons: BTreeSet::from([MouseButton::Left, MouseButton::X2]),
            };
            journal.sync(&held);
            let mut ups: Vec<Out> = Vec::new();
            let send = |outs: &[Out]| {
                ups.extend_from_slice(outs);
                Ok(())
            };
            WinInputInjector::sweep(&journal, send, |b| down && b == MouseButton::Left);
            assert_eq!(ups.len(), usize::from(down));
            assert_eq!(journal.take(), HeldState::default());
        }
    }
}
