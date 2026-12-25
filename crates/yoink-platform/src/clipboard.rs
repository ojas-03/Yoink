//! Clipboard watching, reading and writing (spec §3.4, phase-4 P4-T1,
//! ADR 0015).
//!
//! The backend watches the system clipboard and surfaces every change
//! as a [`ClipboardChange`]. [`Clipboard::read`] returns a snapshot with
//! its payloads, so what is offered to a peer is exactly what is served
//! later, whatever happens to the clipboard in between. Copies from a
//! peer land through [`Clipboard::write`] as real data, never as
//! delayed-render promises.
//!
//! All of this is platform-callable from any thread; the implementation
//! owns its clipboard thread internally. Every call has a bounded wait
//! and a typed error — the engine never hangs on a busy clipboard.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::virtual_files::VirtualFiles;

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
    /// A raw device-independent bitmap (`CF_DIB`). Builds up to 21 sent
    /// these; now only a bitmap that cannot be turned into a PNG is.
    Image,
    /// A picture as PNG bytes — screenshots and "copy image".
    Png,
    /// Image files copied in File Explorer, packed by
    /// [`encode_image_files`](crate::image_files::encode_image_files).
    /// Builds before 0.3 sent these; now files travel as files.
    ImageFiles,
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
            Self::ImageFiles => 6,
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
            6 => Some(Self::ImageFiles),
            _ => None,
        }
    }

    /// Whether this format is a picture: the clipboard is cleared while
    /// one is on its way, so a paste never gives the previous picture.
    pub const fn is_picture(self) -> bool {
        matches!(self, Self::Image | Self::Png | Self::ImageFiles)
    }
}

/// What the clipboard held when [`Clipboard::read`] looked: every
/// format Yoink carries with its payload, in the order the copying app
/// placed them (`Text` is UTF-8).
#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    /// The clipboard's sequence number for this content: a
    /// [`ClipboardChange`] up to it reports nothing newer.
    pub seq: u64,
    /// `(format, bytes)` pairs, each format at most once.
    pub formats: Vec<(ClipboardFormat, Vec<u8>)>,
    /// Files and folders copied in File Explorer. Only their names were
    /// read.
    pub files: Vec<PathBuf>,
}

// I6: clipboard content never lands in a `Debug` dump.
impl fmt::Debug for ClipboardSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardSnapshot")
            .field("formats", &sizes(&self.formats))
            .field("files", &self.files.len())
            .finish()
    }
}

/// `(format, size)` pairs: what may be logged about a payload list.
fn sizes(formats: &[(ClipboardFormat, Vec<u8>)]) -> Vec<(ClipboardFormat, usize)> {
    formats.iter().map(|(f, bytes)| (*f, bytes.len())).collect()
}

/// One clipboard-change notification: the new content's sequence number
/// and whether the change is one of our own writes. The engine skips
/// `ours` events rather than offer its own write straight back (the
/// phase-4 echo rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardChange {
    /// The clipboard's sequence number for the new content.
    pub seq: u64,
    /// Whether the change came from this process's own
    /// [`Clipboard::write`].
    pub ours: bool,
}

/// Everything that was on the clipboard, as the OS stores it, so that it
/// can be put back after someone else's content was shown (ADR 0017). It
/// never leaves this PC.
#[derive(Clone, PartialEq, Eq)]
pub struct KeptClipboard(
    /// `(OS format id, bytes)` pairs in the order they were placed.
    pub Arc<Vec<(u32, Vec<u8>)>>,
);

// I6: format ids and sizes only.
impl fmt::Debug for KeptClipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(id, bytes)| (id, bytes.len())))
            .finish()
    }
}

/// Files a [`ClipboardWrite`] places.
#[derive(Clone)]
pub enum ClipboardFiles {
    /// Files and folders on this PC.
    Here(Vec<PathBuf>),
    /// Also on this PC, but only until Yoink ends: then they come off the
    /// clipboard.
    Fetched(Vec<PathBuf>),
    /// Files that are elsewhere. Their contents are fetched when they are
    /// pasted, which not every program can do.
    Away(Arc<dyn VirtualFiles>),
}

// I6: names are not logged either.
impl fmt::Debug for ClipboardFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Here(paths) => write!(f, "Here(<{} paths>)", paths.len()),
            Self::Fetched(paths) => write!(f, "Fetched(<{} paths>)", paths.len()),
            Self::Away(_) => f.write_str("Away"),
        }
    }
}

/// What a [`ClipboardWrite`] places.
#[derive(Clone)]
pub enum ClipboardContent {
    /// `(format, bytes)` pairs in the order they are written; none empties
    /// the clipboard. A `Text` payload is UTF-8, the implementation
    /// transcodes.
    Formats(Vec<(ClipboardFormat, Vec<u8>)>),
    /// Files, and such pairs beside them.
    Files(ClipboardFiles, Vec<(ClipboardFormat, Vec<u8>)>),
    /// What an earlier write displaced.
    Kept(KeptClipboard),
}

impl fmt::Debug for ClipboardContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Formats(formats) => sizes(formats).fmt(f),
            Self::Files(files, formats) => (files, sizes(formats)).fmt(f),
            Self::Kept(kept) => kept.fmt(f),
        }
    }
}

/// A replacement for the clipboard's content.
#[derive(Debug, Clone)]
pub struct ClipboardWrite {
    /// The new content.
    pub content: ClipboardContent,
    /// Write only while the clipboard still holds our own write or the
    /// content with this sequence number: a copy the user made in the
    /// meantime wins and the call fails with
    /// [`ClipboardError::Superseded`].
    pub over: u64,
    /// Return the displaced content, unless it is marked private.
    pub keep: bool,
    /// Leave no trace in the OS clipboard history.
    pub discreet: bool,
}

/// A write that landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardWritten {
    /// The sequence number the clipboard settled at.
    pub seq: u64,
    /// What was there before, when asked for.
    pub kept: Option<KeptClipboard>,
}

/// Why a clipboard call did not deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardError {
    /// Another app held the clipboard open past the retry bound, or the
    /// backend's reply never arrived within the call's budget.
    #[error("the clipboard was busy")]
    Busy,
    /// Nothing on the clipboard is a format Yoink carries.
    #[error("the clipboard has nothing to read")]
    Empty,
    /// The clipboard still holds what Yoink itself put there.
    #[error("the clipboard holds Yoink's own write")]
    Ours,
    /// The copying app asked that this content not be synced — password
    /// managers mark copies this way. Its payload was not read.
    #[error("the clipboard content is marked private")]
    Private,
    /// The content is this many bytes, more than the caller's limit.
    #[error("the clipboard content is too large ({0} bytes)")]
    TooLarge(u64),
    /// The clipboard changed since [`ClipboardWrite::over`].
    #[error("a newer copy is on the clipboard")]
    Superseded,
    /// A Win32 error code from the failing call.
    #[error("clipboard call failed: os error {0}")]
    Os(u32),
    /// The backend's thread exited; no further calls will succeed.
    #[error("the clipboard backend is gone")]
    Closed,
}

/// The system clipboard as the engine sees it (spec §3.4, phase-4
/// P4-T1). `Send` but not `Sync`: every call may block for its bounded
/// retry/reply budget and the engine calls them serially.
pub trait Clipboard: Send {
    /// Clipboard-change notifications. Like the other platform event
    /// channels, clones share one queue rather than broadcast: use a
    /// single consumer.
    fn events(&self) -> async_channel::Receiver<ClipboardChange>;

    /// A snapshot of the current clipboard, payloads included, of at
    /// most `max_bytes` in total. Private content is reported without
    /// reading it, and copied files are named, whatever their size.
    fn read(&self, max_bytes: u64) -> Result<ClipboardSnapshot, ClipboardError>;

    /// The clipboard's current sequence number.
    fn seq(&self) -> u64;

    /// Replaces the clipboard's content.
    fn write(&self, write: ClipboardWrite) -> Result<ClipboardWritten, ClipboardError>;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// I6: no clipboard content may appear in a `Debug` dump (spec 4.4
    /// requires the assertion on every sensitive type).
    #[test]
    fn debug_output_is_redacted() {
        let formats = vec![(ClipboardFormat::Text, b"hunter2 password".to_vec())];
        let snapshot = ClipboardSnapshot {
            seq: 1,
            formats: formats.clone(),
            files: vec!["C:/hunter2 password.txt".into()],
        };
        let files = ClipboardFiles::Here(snapshot.files.clone());
        let write = |content| ClipboardWrite {
            content,
            over: 0,
            keep: true,
            discreet: true,
        };
        let kept = KeptClipboard(Arc::new(vec![(1, b"hunter2 password".to_vec())]));
        for dump in [
            format!("{snapshot:?}"),
            format!(
                "{:?}",
                write(ClipboardContent::Files(files, formats.clone()))
            ),
            format!("{:?}", write(ClipboardContent::Formats(formats))),
            format!("{:?}", write(ClipboardContent::Kept(kept))),
        ] {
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
            ClipboardFormat::ImageFiles,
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
