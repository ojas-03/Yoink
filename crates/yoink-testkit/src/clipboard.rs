//! [`FakeClipboard`]: an in-memory [`Clipboard`] for engine tests
//! (phase-4 P4-T1, ADR 0015). Scripted [`FakeClipboard::copy`]s push
//! [`ClipboardChange`]s the way the OS would, and
//! [`FakeClipboard::paste`] returns what an app would get.
//!
//! It keeps the two rules of the real clipboard that engine bugs have
//! hidden behind: whoever empties the clipboard owns it, and a read
//! takes time ([`FakeClipboard::set_read_delay`]) — a screenshot has to
//! be fetched and encoded.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use yoink_platform::{
    Clipboard, ClipboardChange, ClipboardError, ClipboardFormat, ClipboardSnapshot, ClipboardWrite,
};

/// Payloads as `(format, bytes)`; `Text` is UTF-8.
type Formats = Vec<(ClipboardFormat, Vec<u8>)>;

#[derive(Debug, Default)]
struct State {
    seq: u64,
    contents: Formats,
    /// The content is Yoink's own write (or claim), not an app's copy.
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
        let seq = {
            let mut state = self.state();
            state.seq += 1;
            state.contents = contents;
            state.ours = ours;
            state.private = private;
            state.seq
        };
        let _ = self.changes.try_send(ClipboardChange { seq, ours });
        seq
    }

    /// Simulates a local copy: `formats` (a `Text` payload is UTF-8)
    /// become the content and a not-ours change event goes out — what a
    /// real user copy produces.
    pub fn copy(&self, formats: Formats) {
        self.put(formats, false, false);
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

    /// The formats on the clipboard, in order.
    pub fn formats(&self) -> Vec<ClipboardFormat> {
        self.state().contents.iter().map(|(f, _)| *f).collect()
    }

    /// The current sequence number: one per copy, claim or write.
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
            } else if state.contents.is_empty() {
                Err(ClipboardError::Empty)
            } else if size > max_bytes {
                Err(ClipboardError::TooLarge(size))
            } else {
                Ok(ClipboardSnapshot {
                    seq: state.seq,
                    formats: state.contents.clone(),
                })
            };
            (result, state.read_delay)
        };
        std::thread::sleep(delay);
        result
    }

    fn claim(&self) -> Result<(), ClipboardError> {
        self.put(Vec::new(), true, false);
        Ok(())
    }

    fn write(&self, write: ClipboardWrite) -> Result<u64, ClipboardError> {
        if write.claimed && !self.state().ours {
            return Err(ClipboardError::Superseded);
        }
        Ok(self.put(write.formats, true, false))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn text(s: &str) -> Formats {
        vec![(ClipboardFormat::Text, s.as_bytes().to_vec())]
    }

    fn write(s: &str, claimed: bool) -> ClipboardWrite {
        ClipboardWrite {
            formats: text(s),
            claimed,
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
        assert_eq!(clip.write(write("remote", false)), Ok(1));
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
    fn a_copy_after_a_claim_wins() {
        let clip = FakeClipboard::new();
        clip.copy(text("old"));
        clip.claim().unwrap();
        assert_eq!(clip.paste(ClipboardFormat::Text), None);
        clip.write(write("arrived", true)).unwrap();
        assert_eq!(clip.paste(ClipboardFormat::Text), Some(b"arrived".to_vec()));
        clip.claim().unwrap();
        clip.copy(text("mine"));
        assert_eq!(
            clip.write(write("late", true)),
            Err(ClipboardError::Superseded)
        );
        assert_eq!(clip.paste(ClipboardFormat::Text), Some(b"mine".to_vec()));
    }
}
