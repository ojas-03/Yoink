//! [`FakeClipboard`]: an in-memory [`Clipboard`] for engine tests
//! (phase-4 P4-T1, ADR 0015). Scripted [`FakeClipboard::copy`]s push
//! [`ClipboardChange`]s the way the OS would, and
//! [`FakeClipboard::paste`] returns what an app would get.
//!
//! It keeps the two rules of the real clipboard that engine bugs have
//! hidden behind: whoever empties the clipboard owns it, and a read
//! takes time ([`FakeClipboard::set_read_delay`]) — a screenshot has to
//! be fetched and encoded.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use yoink_platform::{
    Clipboard, ClipboardChange, ClipboardContent, ClipboardError, ClipboardFiles, ClipboardFormat,
    ClipboardSnapshot, ClipboardWrite, ClipboardWritten, KeptClipboard,
};

/// Stands for copied files in a [`KeptClipboard`]: one path per line.
const KEPT_FILES: u32 = 15;

/// Payloads as `(format, bytes)`; `Text` is UTF-8.
type Formats = Vec<(ClipboardFormat, Vec<u8>)>;

#[derive(Debug, Default)]
struct State {
    seq: u64,
    contents: Formats,
    files: Option<ClipboardFiles>,
    /// The content is Yoink's own write, not an app's copy.
    ours: bool,
    /// The copy is privacy-flagged.
    private: bool,
    read_delay: Duration,
    /// How often [`Clipboard::read`] ran.
    reads: usize,
}

/// The fake clipboard. Clone it before boxing into a device: clones
/// share state with the one the engine holds.
#[derive(Debug, Clone)]
pub struct FakeClipboard {
    state: Arc<Mutex<State>>,
    changes: async_channel::Sender<ClipboardChange>,
    receiver: async_channel::Receiver<ClipboardChange>,
}

impl Default for FakeClipboard {
    fn default() -> Self {
        let (changes, receiver) = async_channel::unbounded();
        Self {
            state: Arc::default(),
            changes,
            receiver,
        }
    }
}

impl FakeClipboard {
    /// An empty fake.
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replaces the content and reports the change, like the OS does.
    fn put(&self, contents: Formats, ours: bool, private: bool) -> u64 {
        self.replace(self.state(), contents, None, ours, private)
    }

    /// [`Self::put`] for a caller who has looked at the content: like an
    /// open clipboard, `state` lets nobody in between.
    fn replace(
        &self,
        mut state: MutexGuard<'_, State>,
        contents: Formats,
        files: Option<ClipboardFiles>,
        ours: bool,
        private: bool,
    ) -> u64 {
        state.seq += 1;
        state.contents = contents;
        state.files = files;
        state.ours = ours;
        state.private = private;
        let seq = state.seq;
        let _ = self.changes.try_send(ClipboardChange { seq, ours });
        seq
    }

    /// Simulates a local copy: `formats` (a `Text` payload is UTF-8)
    /// become the content and a not-ours change event goes out — what a
    /// real user copy produces.
    pub fn copy(&self, formats: Formats) {
        self.put(formats, false, false);
    }

    /// Simulates copying files and folders in File Explorer.
    pub fn copy_files(&self, paths: Vec<PathBuf>) {
        let files = Some(ClipboardFiles::Here(paths));
        self.replace(self.state(), Vec::new(), files, false, false);
    }

    /// A privacy-flagged copy, the way password managers mark theirs.
    pub fn copy_excluded(&self, formats: Formats) {
        self.put(formats, false, true);
    }

    /// Makes every later [`Clipboard::read`] take this long.
    pub fn set_read_delay(&self, delay: Duration) {
        self.state().read_delay = delay;
    }

    /// What an app pasting `format` gets right now.
    pub fn paste(&self, format: ClipboardFormat) -> Option<Vec<u8>> {
        self.state()
            .contents
            .iter()
            .find(|(f, _)| *f == format)
            .map(|(_, bytes)| bytes.clone())
    }

    /// The files an app can paste right now.
    pub fn paste_files(&self) -> Option<ClipboardFiles> {
        self.state().files.clone()
    }

    /// The formats on the clipboard, in order.
    pub fn formats(&self) -> Vec<ClipboardFormat> {
        self.state().contents.iter().map(|(f, _)| *f).collect()
    }

    /// The current sequence number: one per copy or write.
    pub fn seq(&self) -> u64 {
        self.state().seq
    }

    /// How often the engine has read the clipboard.
    pub fn reads(&self) -> usize {
        self.state().reads
    }
}

impl Clipboard for FakeClipboard {
    fn events(&self) -> async_channel::Receiver<ClipboardChange> {
        self.receiver.clone()
    }

    fn read(&self, max_bytes: u64) -> Result<ClipboardSnapshot, ClipboardError> {
        // The content is taken first, then the time passes: the caller
        // gets what was there when it asked.
        let (result, delay) = {
            let mut state = self.state();
            state.reads += 1;
            let size: u64 = state.contents.iter().map(|(_, b)| b.len() as u64).sum();
            let result = if state.ours {
                Err(ClipboardError::Ours)
            } else if state.private {
                Err(ClipboardError::Private)
            } else if state.contents.is_empty() && state.files.is_none() {
                Err(ClipboardError::Empty)
            } else if size > max_bytes {
                Err(ClipboardError::TooLarge(size))
            } else {
                Ok(ClipboardSnapshot {
                    seq: state.seq,
                    formats: state.contents.clone(),
                    files: match &state.files {
                        Some(ClipboardFiles::Here(paths) | ClipboardFiles::Fetched(paths)) => {
                            paths.clone()
                        }
                        _ => Vec::new(),
                    },
                })
            };
            (result, state.read_delay)
        };
        std::thread::sleep(delay);
        result
    }

    fn seq(&self) -> u64 {
        self.state().seq
    }

    fn write(&self, write: ClipboardWrite) -> Result<ClipboardWritten, ClipboardError> {
        let state = self.state();
        if !state.ours && state.seq != write.over {
            return Err(ClipboardError::Superseded);
        }
        let kept = (write.keep && !state.private).then(|| {
            let raw = state.contents.iter();
            let raw = raw.map(|(f, bytes)| (u32::from(f.wire_id()), bytes.clone()));
            let files = state.files.iter().filter_map(|files| match files {
                ClipboardFiles::Here(paths) | ClipboardFiles::Fetched(paths) => {
                    let paths: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
                    Some((KEPT_FILES, paths.join("\n").into_bytes()))
                }
                ClipboardFiles::Away(_) => None,
            });
            KeptClipboard(Arc::new(raw.chain(files).collect()))
        });
        let (formats, files) = match write.content {
            ClipboardContent::Formats(formats) => (formats, None),
            ClipboardContent::Files(files, formats) => (formats, Some(files)),
            ClipboardContent::Kept(kept) => {
                let formats = kept.0.iter().filter_map(|(id, bytes)| {
                    let format = ClipboardFormat::from_wire_id(u8::try_from(*id).ok()?)?;
                    Some((format, bytes.clone()))
                });
                let files = kept.0.iter().find(|(id, _)| *id == KEPT_FILES);
                let files = files.map(|(_, paths)| {
                    let paths = String::from_utf8_lossy(paths);
                    ClipboardFiles::Here(paths.lines().map(PathBuf::from).collect())
                });
                (formats.collect(), files)
            }
        };
        let seq = self.replace(state, formats, files, true, false);
        Ok(ClipboardWritten { seq, kept })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn text(s: &str) -> Formats {
        vec![(ClipboardFormat::Text, s.as_bytes().to_vec())]
    }

    fn write(s: &str, over: u64) -> ClipboardWrite {
        ClipboardWrite {
            content: ClipboardContent::Formats(text(s)),
            over,
            keep: true,
            discreet: false,
        }
    }

    #[test]
    fn copy_events_and_reads_back() {
        let clip = FakeClipboard::new();
        assert_eq!(clip.read(100), Err(ClipboardError::Empty));
        clip.copy(text("hello"));
        assert_eq!(
            clip.events().try_recv().unwrap(),
            ClipboardChange {
                seq: 1,
                ours: false
            }
        );
        assert_eq!(clip.read(5).unwrap().formats, text("hello"));
        assert_eq!(clip.read(4), Err(ClipboardError::TooLarge(5)));
        assert_eq!(clip.reads(), 3);
        assert_eq!(clip.paste(ClipboardFormat::Image), None);
    }

    #[test]
    fn own_writes_report_ours_and_are_not_read_back() {
        let clip = FakeClipboard::new();
        assert_eq!(clip.write(write("remote", 0)).unwrap().seq, 1);
        assert_eq!(
            clip.events().try_recv().unwrap(),
            ClipboardChange { seq: 1, ours: true }
        );
        assert_eq!(clip.read(100), Err(ClipboardError::Ours));
        assert_eq!(clip.paste(ClipboardFormat::Text), Some(b"remote".to_vec()));
    }

    #[test]
    fn private_copies_are_flagged_until_the_next_copy() {
        let clip = FakeClipboard::new();
        clip.copy_excluded(text("secret"));
        assert_eq!(clip.read(100), Err(ClipboardError::Private));
        clip.copy(text("next"));
        assert_eq!(clip.read(100).unwrap().formats, text("next"));
    }

    #[test]
    fn copied_files_are_named_and_come_back() {
        let clip = FakeClipboard::new();
        let paths = vec![PathBuf::from("C:/a b.txt"), PathBuf::from("C:/folder")];
        clip.copy_files(paths.clone());
        let snapshot = clip.read(1).unwrap();
        assert_eq!(
            (snapshot.formats, snapshot.files),
            (Vec::new(), paths.clone())
        );
        let kept = clip.write(write("theirs", 1)).unwrap().kept.unwrap();
        assert!(clip.paste_files().is_none());
        let back = ClipboardWrite {
            content: ClipboardContent::Kept(kept),
            ..write("", 0)
        };
        clip.write(back).unwrap();
        let Some(ClipboardFiles::Here(back)) = clip.paste_files() else {
            panic!("{clip:?}");
        };
        assert_eq!(back, paths);
    }

    #[test]
    fn a_write_displaces_only_what_it_was_meant_to() {
        let clip = FakeClipboard::new();
        clip.copy(text("old"));
        clip.copy(text("mine"));
        assert_eq!(
            clip.write(write("late", 1)),
            Err(ClipboardError::Superseded)
        );
        let kept = clip.write(write("theirs", 2)).unwrap().kept.unwrap();
        // Over our own write the number does not matter.
        let back = ClipboardWrite {
            content: ClipboardContent::Kept(kept),
            ..write("", 0)
        };
        clip.write(back).unwrap();
        assert_eq!(clip.paste(ClipboardFormat::Text), Some(b"mine".to_vec()));
        clip.copy_excluded(text("secret"));
        assert_eq!(clip.write(write("x", clip.seq())).unwrap().kept, None);
    }
}
