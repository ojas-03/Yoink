//! Clipboard watching, reading and writing (spec §3.4, phase-4 P4-T1).
//!
//! The backend watches the system clipboard and surfaces every change
//! as a [`ClipboardChange`]; the engine then [`Clipboard::read`]s an
//! offer describing the formats present — never content until it must
//! be (I6). Incoming offers land through [`Clipboard::write`] for
//! immediately available payloads and [`Clipboard::write_deferred`] for
//! formats fetched only when something pastes.
//!
//! All of this is platform-callable from any thread; the implementation
//! owns its OLE/clipboard thread internally. Every call has a bounded
//! wait and a typed error — the engine never hangs on a busy clipboard.

use std::fmt;
use std::sync::mpsc;

/// The formats Yoink carries (phase-4 P4-T1). The wire mapping lives in
/// `yoink-proto`; unknown or unhandled formats are simply not offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClipboardFormat {
    /// `CF_UNICODETEXT` — text verbatim, encodings and line endings
    /// preserved.
    Text,
    /// `HTML Format` — the raw CF_HTML bytes, fragment markers kept.
    Html,
    /// `Rich Text Format` — raw RTF bytes.
    Rtf,
    /// A device-independent bitmap (`CF_DIB`/`CF_DIBV5`), passed
    /// through verbatim — Windows synthesises `CF_BITMAP` for apps that
    /// want it.
    Image,
    /// A PNG file's bytes (the registered `PNG` format). Windows' own
    /// screenshot tool (Win+Shift+S) keeps its image only here — its
    /// bitmap form can be empty — so an image without it never left
    /// the PC (alpha build 20).
    Png,
}

impl ClipboardFormat {
    /// A stable wire id for `yoink-proto` (never the OS format id).
    pub const fn wire_id(self) -> u8 {
        match self {
            Self::Text => 1,
            Self::Html => 2,
            Self::Rtf => 3,
            Self::Image => 4,
            Self::Png => 5,
        }
    }

    /// The format for a wire id, if it is one we carry.
    pub const fn from_wire_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Text),
            2 => Some(Self::Html),
            3 => Some(Self::Rtf),
            4 => Some(Self::Image),
            5 => Some(Self::Png),
            _ => None,
        }
    }
}

/// What a clipboard change exposed, produced by [`Clipboard::read`]:
/// the recognised formats with their sizes, the text payload when it is
/// small enough to inline, and whether the owner marked it do-not-sync.
#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardOffer {
    /// The clipboard sequence number this snapshot belongs to — lets
    /// the engine tell a change it already handled from a newer one.
    pub seq: u64,
    /// The change's owner asked that it not be watched or synced —
    /// password managers mark copies this way. The engine must never
    /// offer or fetch such content.
    pub excluded: bool,
    /// Every recognised format present, with its byte size.
    pub formats: Vec<(ClipboardFormat, u64)>,
    /// The text payload, present only when `Text` is offered and it fit
    /// under the implementation's inline cap.
    pub text: Option<String>,
}

// I6: clipboard content never lands in a `Debug` dump.
impl fmt::Debug for ClipboardOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardOffer")
            .field("seq", &self.seq)
            .field("excluded", &self.excluded)
            .field("formats", &self.formats)
            .field("text", &self.text.as_ref().map(|t| t.len()))
            .finish()
    }
}

/// One clipboard-change notification: the new content's sequence number
/// and whether the change is one of our own writes. The engine skips
/// `ours` events rather than offer its own write straight back (the
/// phase-4 echo rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardChange {
    /// The clipboard's sequence number for the new content.
    pub seq: u64,
    /// Whether the change came from a [`Clipboard::write`] or
    /// [`Clipboard::write_deferred`] this process performed.
    pub ours: bool,
}

/// Payloads to place on the clipboard immediately (phase-4 P4-T3).
/// One entry per format; the implementation empties the clipboard first.
#[derive(Clone)]
pub struct ClipboardWrite {
    /// `(format, bytes)` pairs, all available now. A `Text` payload is
    /// UTF-8; the implementation transcodes.
    pub formats: Vec<(ClipboardFormat, Vec<u8>)>,
}

impl fmt::Debug for ClipboardWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardWrite")
            .field(
                "formats",
                &self
                    .formats
                    .iter()
                    .map(|(fmt, bytes)| (*fmt, bytes.len()))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Why a clipboard call failed. `Busy` and `Timeout` are expected under
/// contention — the engine gives up quietly (phase-4 edge case), only
/// `Os` and `Closed` are logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardError {
    /// Another app held the clipboard open past the retry bound, or the
    /// backend's reply never arrived within the call's budget.
    #[error("the clipboard was busy")]
    Busy,
    /// The clipboard had no content for the call (a `read` on an empty
    /// or unrecognised clipboard).
    #[error("the clipboard has nothing to read")]
    Empty,
    /// A Win32 error code from the failing call.
    #[error("clipboard call failed: os error {0}")]
    Os(u32),
    /// The backend's thread exited; no further calls will succeed.
    #[error("the clipboard backend is gone")]
    Closed,
}

/// A paste-side render ask for one deferred format (phase-4 P4-T4): the
/// implementation is parked waiting for an answer; answer it through
/// [`RenderRequest::reply`] — `None` means the data could not be
/// fetched and the paste yields nothing.
pub struct RenderRequest {
    /// The format being rendered.
    pub format: ClipboardFormat,
    reply: mpsc::SyncSender<Option<Vec<u8>>>,
}

impl fmt::Debug for RenderRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderRequest")
            .field("format", &self.format)
            .finish()
    }
}

impl RenderRequest {
    /// One ask — for fake/test backends that synthesise pastes.
    pub fn new(format: ClipboardFormat, reply: mpsc::SyncSender<Option<Vec<u8>>>) -> Self {
        Self { format, reply }
    }

    /// Supplies the bytes (`Some`) or declines (`None`). Dropping the
    /// request without calling `reply` counts as `None`.
    pub fn reply(self, data: Option<Vec<u8>>) {
        let _ = self.reply.send(data);
    }
}

/// Handle for a live deferred write (phase-4 P4-T4): every paste of a
/// promised format arrives here as a [`RenderRequest`]. Dropping the
/// ticket does not un-advertise the formats — a paste after that yields
/// nothing.
pub struct RenderTicket {
    requests: mpsc::Receiver<RenderRequest>,
}

impl fmt::Debug for RenderTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderTicket").finish_non_exhaustive()
    }
}

impl RenderTicket {
    /// Wraps a request queue — for fake/test backends.
    pub fn new(requests: mpsc::Receiver<RenderRequest>) -> Self {
        Self { requests }
    }

    /// The next render ask, or `None` once the backend is gone. Single
    /// consumer: the engine's clipboard task.
    pub fn next(&self) -> Option<RenderRequest> {
        self.requests.recv().ok()
    }

    /// The next render ask within `wait`; `None` on timeout or once the
    /// backend is gone — the timeout lets a pump check a stop flag.
    pub fn next_timeout(&self, wait: std::time::Duration) -> Option<RenderRequest> {
        self.requests.recv_timeout(wait).ok()
    }
}

/// The system clipboard as the engine sees it (spec §3.4, phase-4
/// P4-T1). `Send` but not `Sync`: every call may block for its bounded
/// retry/reply budget and the engine calls them serially.
pub trait Clipboard: Send {
    /// Clipboard-change notifications. Like the other platform event
    /// channels, clones share one queue rather than broadcast: use a
    /// single consumer.
    fn events(&self) -> async_channel::Receiver<ClipboardChange>;

    /// A snapshot of the current clipboard: recognised formats and
    /// sizes, privacy flags, and small text inlined. `Empty` on an
    /// empty or unrecognised clipboard.
    fn read(&self) -> Result<ClipboardOffer, ClipboardError>;

    /// One format's bytes. `Empty` when the format is not present.
    fn read_format(&self, format: ClipboardFormat) -> Result<Vec<u8>, ClipboardError>;

    /// Replaces the clipboard with `write`'s payloads; returns the new
    /// content's sequence number so the engine can match the change
    /// event that follows.
    fn write(&self, write: ClipboardWrite) -> Result<u64, ClipboardError>;

    /// Replaces the clipboard with `formats` advertised but not yet
    /// populated; each paste comes back as a [`RenderRequest`] on the
    /// ticket. Returns the ticket and the new sequence number.
    fn write_deferred(
        &self,
        formats: Vec<ClipboardFormat>,
    ) -> Result<(RenderTicket, u64), ClipboardError>;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// I6: no clipboard content may appear in a `Debug` dump (spec 4.4
    /// requires the assertion on every sensitive type).
    #[test]
    fn debug_output_is_redacted() {
        let offer = ClipboardOffer {
            seq: 7,
            excluded: false,
            formats: vec![(ClipboardFormat::Text, 12)],
            text: Some("hunter2 password".to_string()),
        };
        let write = ClipboardWrite {
            formats: vec![(ClipboardFormat::Text, b"hunter2 password".to_vec())],
        };
        for dump in [format!("{offer:?}"), format!("{write:?}")] {
            assert!(!dump.contains("hunter2"), "{dump}");
            assert!(!dump.contains("password"), "{dump}");
        }
    }

    #[test]
    fn wire_ids_roundtrip() {
        for format in [
            ClipboardFormat::Text,
            ClipboardFormat::Html,
            ClipboardFormat::Rtf,
            ClipboardFormat::Image,
            ClipboardFormat::Png,
        ] {
            assert_eq!(
                ClipboardFormat::from_wire_id(format.wire_id()),
                Some(format)
            );
        }
        assert_eq!(ClipboardFormat::from_wire_id(0), None);
        assert_eq!(ClipboardFormat::from_wire_id(99), None);
    }
}
