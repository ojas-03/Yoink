//! [`FakeClipboard`]: an in-memory [`Clipboard`] for engine tests
//! (phase-4 P4-T1). Scripted [`FakeClipboard::copy`]s push
//! [`ClipboardChange`]s the way the OS would, writes are recorded for
//! assertions, and [`FakeClipboard::paste`] simulates an app pasting —
//! deferred writes answer the render ask the engine's ticket consumer
//! supplies, like a real `WM_RENDERFORMAT`.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use yoink_platform::{
    Clipboard, ClipboardChange, ClipboardError, ClipboardFormat, ClipboardOffer, ClipboardWrite,
    RenderRequest, RenderTicket,
};

/// How long `paste` waits for an unanswered render ask before giving
/// up, like a real app's patience.
const PASTE_WAIT: Duration = Duration::from_secs(5);

/// The fake's clipboard content: payloads a `copy`/`write` placed, or a
/// deferred advertisement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum Contents {
    #[default]
    Empty,
    /// Immediate payloads.
    Set {
        /// One payload per format.
        formats: Vec<(ClipboardFormat, Vec<u8>)>,
    },
    /// `write_deferred`: formats advertised, bytes asked for on render.
    Deferred {
        /// The advertised formats.
        formats: Vec<ClipboardFormat>,
    },
}

#[derive(Debug)]
struct State {
    seq: u64,
    contents: Contents,
    /// Privacy-flag simulation: the next `read` reports `excluded`.
    excluded: bool,
    /// Render asks a `paste` resolved — lets a test assert a deferred
    /// paste fetched.
    renders: Vec<ClipboardFormat>,
    /// The ask queue of the live deferred write (`write_deferred`
    /// replaces it).
    asks: Option<mpsc::Sender<RenderRequest>>,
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
            state: Arc::new(Mutex::new(State {
                seq: 0,
                contents: Contents::Empty,
                excluded: false,
                renders: Vec::new(),
                asks: None,
            })),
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

    /// Simulates a local copy: `formats` (a `Text` payload is UTF-8)
    /// become the content and a not-ours `Changed` event goes out —
    /// what a real user copy produces.
    pub fn copy(&self, formats: Vec<(ClipboardFormat, Vec<u8>)>) {
        let seq = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.seq += 1;
            state.excluded = false;
            state.contents = Contents::Set { formats };
            state.seq
        };
        let _ = self.changes.try_send(ClipboardChange { seq, ours: false });
    }

    /// Marks the current content privacy-excluded (a password-manager
    /// copy): the next `read` reports `excluded`.
    pub fn mark_excluded(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .excluded = true;
    }

    /// A privacy-flagged copy: the flag lands atomically with the
    /// content, so a `read` racing later copies still reports the flag
    /// the way the OS's per-content privacy format does.
    pub fn copy_excluded(&self, formats: Vec<(ClipboardFormat, Vec<u8>)>) {
        let seq = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.seq += 1;
            state.excluded = true;
            state.contents = Contents::Set { formats };
            state.seq
        };
        let _ = self.changes.try_send(ClipboardChange { seq, ours: false });
    }

    /// Simulates an app pasting `format`: returns the payload for an
    /// immediate write; for a deferred write it asks the live ticket
    /// and returns whatever the engine's consumer supplied (`None`
    /// when the render was declined or timed out).
    pub fn paste(&self, format: ClipboardFormat) -> Option<Vec<u8>> {
        let asks = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &state.contents {
                Contents::Empty => return None,
                Contents::Set { formats } => {
                    return formats
                        .iter()
                        .find(|(f, _)| *f == format)
                        .map(|(_, b)| b.clone());
                }
                Contents::Deferred { formats } => {
                    if !formats.contains(&format) {
                        return None;
                    }
                    state.asks.clone()
                }
            }
        };
        let asks = asks?;
        let (reply, wait) = mpsc::sync_channel(1);
        asks.send(RenderRequest::new(format, reply)).ok()?;
        let data = wait.recv_timeout(PASTE_WAIT).ok().flatten();
        if data.is_some() {
            let seq = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.renders.push(format);
                // A fulfilled render lands bytes via the OS's own
                // SetClipboardData — the seq bumps and the update is
                // OURS, like the real pump's last_write_seq refresh
                // (without it the engine re-offered the peer's content
                // — the alpha build-16 ping-pong).
                state.seq += 1;
                state.seq
            };
            let _ = self.changes.try_send(ClipboardChange { seq, ours: true });
        }
        data
    }

    /// Every format a `paste` got rendered — lets a test assert a
    /// deferred paste fetched.
    pub fn rendered(&self) -> Vec<ClipboardFormat> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .renders
            .clone()
    }

    /// The current sequence number.
    pub fn seq(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).seq
    }
}

impl Clipboard for FakeClipboard {
    fn events(&self) -> async_channel::Receiver<ClipboardChange> {
        self.receiver.clone()
    }

    fn read(&self) -> Result<ClipboardOffer, ClipboardError> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (formats, text) = match &state.contents {
            Contents::Empty => return Err(ClipboardError::Empty),
            Contents::Set { formats } => (
                formats
                    .iter()
                    .map(|(f, b)| (*f, b.len() as u64))
                    .collect::<Vec<_>>(),
                formats
                    .iter()
                    .find(|(f, _)| *f == ClipboardFormat::Text)
                    .and_then(|(_, b)| String::from_utf8(b.clone()).ok()),
            ),
            Contents::Deferred { formats } => {
                (formats.iter().map(|f| (*f, 0u64)).collect::<Vec<_>>(), None)
            }
        };
        Ok(ClipboardOffer {
            seq: state.seq,
            excluded: state.excluded,
            formats,
            text,
        })
    }

    fn read_format(&self, format: ClipboardFormat) -> Result<Vec<u8>, ClipboardError> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &state.contents {
            Contents::Set { formats } => formats
                .iter()
                .find(|(f, _)| *f == format)
                .map(|(_, b)| b.clone())
                .ok_or(ClipboardError::Empty),
            _ => Err(ClipboardError::Empty),
        }
    }

    fn write(&self, write: ClipboardWrite) -> Result<u64, ClipboardError> {
        let seq = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.seq += 1;
            state.excluded = false;
            state.asks = None;
            state.contents = Contents::Set {
                formats: write.formats,
            };
            state.seq
        };
        let _ = self.changes.try_send(ClipboardChange { seq, ours: true });
        Ok(seq)
    }

    fn write_deferred(
        &self,
        formats: Vec<ClipboardFormat>,
    ) -> Result<(RenderTicket, u64), ClipboardError> {
        let (tx, rx) = mpsc::channel();
        let seq = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.seq += 1;
            state.excluded = false;
            state.contents = Contents::Deferred { formats };
            state.asks = Some(tx);
            state.seq
        };
        let _ = self.changes.try_send(ClipboardChange { seq, ours: true });
        Ok((RenderTicket::new(rx), seq))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::thread;

    #[test]
    fn copy_events_and_reads_back() {
        let clip = FakeClipboard::new();
        clip.copy(vec![(ClipboardFormat::Text, b"hello".to_vec())]);
        let change = clip.events().try_recv().unwrap();
        assert_eq!(
            change,
            ClipboardChange {
                seq: 1,
                ours: false
            }
        );
        let offer = clip.read().unwrap();
        assert_eq!(offer.seq, 1);
        assert!(!offer.excluded);
        assert_eq!(offer.formats, vec![(ClipboardFormat::Text, 5)]);
        assert_eq!(offer.text.as_deref(), Some("hello"));
        assert_eq!(clip.read_format(ClipboardFormat::Text).unwrap(), b"hello");
        assert_eq!(
            clip.read_format(ClipboardFormat::Image),
            Err(ClipboardError::Empty)
        );
    }

    #[test]
    fn own_writes_report_ours() {
        let clip = FakeClipboard::new();
        let seq = clip
            .write(ClipboardWrite {
                formats: vec![(ClipboardFormat::Text, b"remote".to_vec())],
            })
            .unwrap();
        assert_eq!(
            clip.events().try_recv().unwrap(),
            ClipboardChange { seq, ours: true }
        );
    }

    #[test]
    fn excluded_marks_the_offer() {
        let clip = FakeClipboard::new();
        clip.copy(vec![(ClipboardFormat::Text, b"secret".to_vec())]);
        clip.mark_excluded();
        assert!(clip.read().unwrap().excluded);
        // A real copy clears the mark.
        clip.copy(vec![(ClipboardFormat::Text, b"next".to_vec())]);
        assert!(!clip.read().unwrap().excluded);
    }

    #[test]
    fn deferred_paste_asks_the_ticket() {
        let clip = FakeClipboard::new();
        let (ticket, _) = clip.write_deferred(vec![ClipboardFormat::Image]).unwrap();
        // The engine-side consumer answers asks off the ticket.
        let clip2 = clip.clone();
        let answerer = thread::spawn(move || {
            let ask = ticket.next().expect("a render ask");
            assert_eq!(ask.format, ClipboardFormat::Image);
            ask.reply(Some(vec![0x42; 4]));
        });
        assert_eq!(clip2.paste(ClipboardFormat::Image), Some(vec![0x42; 4]));
        answerer.join().unwrap();
        assert_eq!(clip.rendered(), vec![ClipboardFormat::Image]);
        // A format never advertised pastes nothing.
        assert_eq!(clip.paste(ClipboardFormat::Text), None);
    }

    #[test]
    fn unhandled_paste_yields_nothing() {
        let clip = FakeClipboard::new();
        // A deferred write nobody answers — the sender dropped with the
        // write being replaced.
        let (_ticket, _) = clip.write_deferred(vec![ClipboardFormat::Text]).unwrap();
        clip.write(ClipboardWrite {
            formats: vec![(ClipboardFormat::Text, b"plain".to_vec())],
        })
        .unwrap();
        // The new contents read back; the old deferred set is gone.
        assert_eq!(clip.paste(ClipboardFormat::Text), Some(b"plain".to_vec()));
    }
}
