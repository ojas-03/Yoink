//! What a copy of files consists of (phase-5 plan P5-T2): one entry per
//! file or folder, in an order in which each can be created. And the
//! messages that bring it to another PC (P5-T3).
//!
//! The PC that wants the files opens a channel, names the copy it was
//! offered ([`TransferMessage::Open`]) and asks for the list, or for the
//! contents from some place on. The other one sends everything from there
//! to the end without being asked again: thousands of small files would
//! each cost a round trip otherwise.
//!
//! A [`Manifest`] is built entry by entry and checked on the way, on the
//! PC that offers it and again on the one that receives it (invariant
//! I8). What passes cannot leave the folder it is pasted into, open a
//! device or use up the memory. File names are personal: `Debug` never
//! prints them (invariant I6).

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::frame::{decode_within, encode_within, split_frame_within};
use crate::messages::{check_name, sanitize_device};
use crate::{CodecError, Hello, ProtocolVersion, WireErrorCode};

/// Most files and folders in one copy.
pub const MAX_FILE_ENTRIES: usize = 100_000;

/// Longest path inside a copy, in UTF-16 units: what Windows' own list of
/// virtual files has room for.
pub const MAX_FILE_PATH_UTF16: usize = 259;

/// Largest piece of a file in one message.
pub const FILE_BLOCK_BYTES: usize = 256 * 1024;

/// Largest payload a frame on the transfer channel may carry: one block
/// and the rest of its message.
pub const MAX_TRANSFER_FRAME_BYTES: usize = FILE_BLOCK_BYTES + 1_024;

/// Most bytes an entry takes in a message, apart from its path.
const ENTRY_BYTES: usize = 25;

/// The highest [`FileEntry::zone`] there is.
pub const MAX_FILE_ZONE: u8 = 4;

/// One file or folder of a copy.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Where it goes below the folder it is pasted into. Parts are
    /// separated by `/`, whatever the system does.
    pub path: String,
    /// Its size in bytes, 0 for a folder.
    pub size: u64,
    /// When it was last changed: 100-nanosecond steps since 1601, as
    /// Windows counts, or 0 when unknown.
    pub modified: u64,
    /// A folder.
    pub dir: bool,
    /// Where Windows has noted that it comes from, so that it warns before
    /// opening it: 3 is the internet. 0 when it has noted nothing.
    pub zone: u8,
}

impl fmt::Debug for FileEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileEntry")
            .field("path", &format_args!("<{} bytes>", self.path.len()))
            .field("size", &self.size)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// The files and folders of one copy. Every entry in it is safe to
/// create, and every folder comes before what is in it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    entries: Vec<FileEntry>,
    /// How many files and bytes come before each entry.
    starts: Vec<(usize, u64)>,
    folders: HashSet<String>,
    files: usize,
    total: u64,
    left_out: u32,
}

impl fmt::Debug for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Manifest")
            .field("entries", &self.entries.len())
            .field("total", &self.total)
            .field("left_out", &self.left_out)
            .finish_non_exhaustive()
    }
}

impl Manifest {
    /// An empty one.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `entry` if it is safe and its folder is there already.
    pub fn push(&mut self, entry: FileEntry) -> Result<(), CodecError> {
        if self.entries.len() >= MAX_FILE_ENTRIES {
            return Err(CodecError::Invalid("too many files"));
        }
        check_path(&entry.path)?;
        if let Some((folder, _)) = entry.path.rsplit_once('/')
            && !self.folders.contains(folder)
        {
            return Err(CodecError::Invalid("file outside the copied folders"));
        }
        if entry.zone > MAX_FILE_ZONE {
            return Err(CodecError::Invalid("unknown security zone"));
        }
        let total = self.total.checked_add(entry.size);
        let total = match total.filter(|_| !entry.dir || entry.size == 0) {
            // Sizes and places in files are signed in Windows.
            Some(total) if i64::try_from(total).is_ok() => total,
            _ => return Err(CodecError::Invalid("impossible file size")),
        };
        self.starts.push((self.files, self.total));
        self.files += usize::from(!entry.dir);
        self.total = total;
        if entry.dir {
            self.folders.insert(entry.path.clone());
        }
        self.entries.push(entry);
        Ok(())
    }

    /// Notes that `count` more files or folders were copied that cannot be
    /// offered: links, whatever could not be looked at, and names no other
    /// PC would take.
    pub fn leave_out(&mut self, count: u32) {
        self.left_out = self.left_out.saturating_add(count);
    }

    /// How many of the copied files and folders are missing here.
    pub fn left_out(&self) -> usize {
        self.left_out as usize
    }

    /// The entries, folders before their contents.
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// All file sizes together.
    pub fn total_bytes(&self) -> u64 {
        self.total
    }

    /// How many files there are, folders not counted.
    pub fn files(&self) -> usize {
        self.files
    }

    /// The sizes of all files before `entry` together.
    pub fn bytes_before(&self, entry: usize) -> u64 {
        self.starts.get(entry).map_or(self.total, |start| start.1)
    }

    /// How many files come before `entry`.
    pub fn files_before(&self, entry: usize) -> usize {
        self.starts.get(entry).map_or(self.files, |start| start.0)
    }

    /// The first file from `entry` on that has contents. Both PCs go
    /// through a copy this way.
    pub fn file_from(&self, entry: usize) -> Option<usize> {
        let rest = self.entries.get(entry..)?;
        rest.iter().position(|e| e.size > 0).map(|n| entry + n)
    }

    /// The entries in pieces that fit into a message each, at least one.
    pub fn parts(&self) -> impl Iterator<Item = &[FileEntry]> {
        let mut rest = Some(&self.entries[..]);
        std::iter::from_fn(move || {
            let entries = rest?;
            let mut bytes = 0;
            let fits = entries.iter().take_while(|entry| {
                bytes += entry.path.len() + ENTRY_BYTES;
                bytes <= FILE_BLOCK_BYTES
            });
            // One path is far shorter than a block.
            let fits = fits.count().max(1).min(entries.len());
            let (part, after) = entries.split_at(fits);
            rest = (!after.is_empty()).then_some(after);
            Some(part)
        })
    }
}

impl TryFrom<Vec<FileEntry>> for Manifest {
    type Error = CodecError;

    fn try_from(entries: Vec<FileEntry>) -> Result<Self, CodecError> {
        entries
            .into_iter()
            .try_fold(Self::new(), |mut manifest, entry| {
                manifest.push(entry)?;
                Ok(manifest)
            })
    }
}

/// Why a file of a copy cannot be had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileTrouble {
    /// It is gone, or another program does not let go of it.
    Unreadable,
    /// It is no longer the file that was copied.
    Changed,
}

/// Messages on a file-transfer channel, `yoink/1` only. "Asks" are from
/// the PC that wants the files, which opens the channel.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferMessage {
    /// The first message in each direction, as on every channel.
    Hello(Hello),
    /// The sender refuses the peer's `Hello`.
    HelloReject {
        /// Why.
        code: WireErrorCode,
        /// The sender's version, so the peer can explain the mismatch.
        local_version: ProtocolVersion,
    },
    /// Says which copy the channel is about, before anything is asked.
    Open {
        /// The unguessable id it was offered under (invariant I7).
        copy: u64,
    },
    /// Asks for the list of files.
    GetList,
    /// A piece of that list.
    List {
        /// The next entries.
        entries: Vec<FileEntry>,
        /// Another piece follows.
        more: bool,
        /// How many of the copied files are not in the list. See
        /// [`Manifest::leave_out`].
        left_out: u32,
    },
    /// Asks for the contents of a file from a place on, and of all files
    /// after it. A later one replaces an earlier one.
    Get {
        /// The file's place in the list.
        entry: u32,
        /// How much of it to leave out.
        offset: u64,
    },
    /// The next piece of contents.
    Block {
        /// The file.
        entry: u32,
        /// Where in the file.
        offset: u64,
        /// At most [`FILE_BLOCK_BYTES`], never none.
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// No more of this file; the next one follows.
    Failed {
        /// The file.
        entry: u32,
        /// Why.
        why: FileTrouble,
    },
    /// There is no such copy, or not any more.
    Gone,
}

impl TransferMessage {
    /// Checks the protocol limits (invariant I8). The entries of a list
    /// are checked when they go into a [`Manifest`].
    pub fn check_limits(&self) -> Result<(), CodecError> {
        match self {
            Self::Hello(hello) => check_name(&hello.device.name),
            Self::Block { offset, bytes, .. } => {
                let end = offset.checked_add(bytes.len() as u64);
                if bytes.is_empty() || bytes.len() > FILE_BLOCK_BYTES || end.is_none() {
                    Err(CodecError::Invalid("impossible file block"))
                } else {
                    Ok(())
                }
            }
            Self::HelloReject { .. }
            | Self::Open { .. }
            | Self::GetList
            | Self::List { .. }
            | Self::Get { .. }
            | Self::Failed { .. }
            | Self::Gone => Ok(()),
        }
    }

    /// [`check_limits`](Self::check_limits), then sanitises the `Hello`
    /// device name in place.
    pub fn validate(&mut self) -> Result<(), CodecError> {
        self.check_limits()?;
        if let Self::Hello(hello) = self {
            sanitize_device(&mut hello.device);
        }
        Ok(())
    }
}

impl fmt::Debug for TransferMessage {
    /// Neither names nor contents (invariant I6), nor the id.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hello(hello) => f.debug_tuple("Hello").field(hello).finish(),
            Self::HelloReject {
                code,
                local_version,
            } => f
                .debug_struct("HelloReject")
                .field("code", code)
                .field("local_version", local_version)
                .finish(),
            Self::Open { .. } => f.write_str("Open"),
            Self::GetList => f.write_str("GetList"),
            Self::List {
                entries,
                more,
                left_out,
            } => f
                .debug_struct("List")
                .field("entries", &entries.len())
                .field("more", more)
                .field("left_out", left_out)
                .finish(),
            Self::Get { entry, offset } => f
                .debug_struct("Get")
                .field("entry", entry)
                .field("offset", offset)
                .finish(),
            Self::Block {
                entry,
                offset,
                bytes,
            } => f
                .debug_struct("Block")
                .field("entry", entry)
                .field("offset", offset)
                .field("bytes", &format_args!("<{} bytes>", bytes.len()))
                .finish(),
            Self::Failed { entry, why } => f
                .debug_struct("Failed")
                .field("entry", entry)
                .field("why", why)
                .finish(),
            Self::Gone => f.write_str("Gone"),
        }
    }
}

/// Encodes `msg` as one frame, header included, after checking its limits.
pub fn encode_transfer(msg: &TransferMessage) -> Result<Vec<u8>, CodecError> {
    msg.check_limits()?;
    encode_within(msg, MAX_TRANSFER_FRAME_BYTES)
}

/// Decodes one transfer payload (without its header) and validates it.
pub fn decode_transfer_payload(payload: &[u8]) -> Result<TransferMessage, CodecError> {
    let mut msg: TransferMessage = decode_within(payload, MAX_TRANSFER_FRAME_BYTES)?;
    msg.validate()?;
    Ok(msg)
}

/// Decodes the first transfer frame in `framed` and returns it with the
/// bytes that follow it.
pub fn decode_transfer_frame(framed: &[u8]) -> Result<(TransferMessage, &[u8]), CodecError> {
    let (payload, rest) = split_frame_within(framed, MAX_TRANSFER_FRAME_BYTES)?;
    Ok((decode_transfer_payload(payload)?, rest))
}

/// Checks that `path` stays inside the folder it is pasted into and that
/// Windows can create every part of it as named.
pub fn check_path(path: &str) -> Result<(), CodecError> {
    if path.encode_utf16().count() > MAX_FILE_PATH_UTF16 {
        return Err(CodecError::Invalid("file path too long"));
    }
    path.split('/').try_for_each(check_part)
}

/// Checks one part of a path: the name of a file or folder.
fn check_part(name: &str) -> Result<(), CodecError> {
    // Windows drops dots and spaces at the end, which also makes "." and
    // ".." of what looks like something else.
    if name.is_empty() || name.ends_with(['.', ' ']) {
        return Err(CodecError::Invalid("file name Windows would change"));
    }
    if name.contains(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c)) {
        return Err(CodecError::Invalid("character no file name may have"));
    }
    // They hide what a file is: "photo[RLO]gpj.exe" reads "photoexe.jpg".
    if name.contains(|c: char| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')) {
        return Err(CodecError::Invalid("disguised file name"));
    }
    if opens_a_device(name) {
        return Err(CodecError::Invalid("name of a device"));
    }
    Ok(())
}

/// Whether Windows opens a device instead of a file for `name`: `CON`,
/// `NUL`, `COM1` and so on, whatever follows the first dot.
fn opens_a_device(name: &str) -> bool {
    const PORTS: [char; 13] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³',
    ];
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = |port: &str| {
        stem.strip_prefix(port)
            .is_some_and(|n| n.chars().count() == 1 && n.contains(PORTS))
    };
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use proptest::prelude::*;

    use super::*;

    fn file(path: &str, size: u64) -> FileEntry {
        FileEntry {
            path: path.to_owned(),
            size,
            modified: 133_800_000_000_000_000,
            dir: false,
            zone: 0,
        }
    }

    fn folder(path: &str) -> FileEntry {
        FileEntry {
            dir: true,
            ..file(path, 0)
        }
    }

    #[test]
    fn paths_cannot_leave_the_folder() {
        for path in [
            "",
            "/",
            "/etc",
            "a//b",
            "a/",
            ".",
            "..",
            "../x",
            "a/../../x",
            "a/..",
            "...",
            ".. ",
            r"..\x",
            r"a\b",
            r"\server\share\x",
            "C:",
            "C:/Windows/x",
            r"C:\x",
            "notes.txt:hidden",
            "a\0b",
        ] {
            assert!(check_path(path).is_err(), "{path:?} passed");
        }
        for path in [
            "a",
            "a/b/c.txt",
            ".gitignore",
            "..a",
            "a..b",
            "ünï côdé 日本.txt",
            "emoji 😀.png",
            "~$report.docx",
            "100% (final) [v2] {x} #1 & co.txt",
        ] {
            assert_eq!(check_path(path), Ok(()), "{path:?}");
        }
    }

    #[test]
    fn reserved_and_odd_names_are_refused() {
        for name in [
            "CON",
            "con",
            "nul.txt",
            "NUL .txt",
            "aux.tar.gz",
            "COM1",
            "com9.log",
            "LPT0",
            "COM¹",
            "CONIN$",
            "name.",
            "name ",
            "a<b",
            "a|b",
            "a?b",
            "a*b",
            "a\"b",
            "tab\tname",
            "bell\u{7}",
            "photo\u{202E}gpj.exe",
            "x\u{2066}y",
        ] {
            assert!(check_path(name).is_err(), "{name:?} passed");
            assert!(check_path(&format!("{name}/x")).is_err(), "{name:?} passed");
            assert!(check_path(&format!("x/{name}")).is_err(), "{name:?} passed");
        }
        for name in [
            "CONSOLE",
            "COM10",
            "COM",
            "nullable",
            "com1x",
            "auxiliary.c",
        ] {
            assert_eq!(check_path(name), Ok(()), "{name:?}");
        }
        // The limit counts as Windows does: this character takes two.
        let long = "😀".repeat(MAX_FILE_PATH_UTF16 / 2);
        assert_eq!(check_path(&long), Ok(()));
        assert!(check_path(&format!("{long}ab")).is_err());
    }

    #[test]
    fn a_folder_comes_before_what_is_in_it() {
        let mut manifest = Manifest::new();
        manifest.push(folder("trip")).unwrap();
        manifest.push(folder("trip/empty")).unwrap();
        manifest.push(file("trip/a.jpg", 5)).unwrap();
        manifest.push(file("loose.txt", 7)).unwrap();
        assert_eq!(manifest.total_bytes(), 12);
        for stray in ["other/a.jpg", "trip/day 2/a.jpg", "loose.txt/x"] {
            assert!(manifest.push(file(stray, 1)).is_err(), "{stray} passed");
        }
        assert_eq!(manifest.entries().len(), 4);
    }

    #[test]
    fn sizes_that_cannot_be_are_refused() {
        let mut manifest = Manifest::new();
        manifest.push(file("huge", i64::MAX as u64)).unwrap();
        assert!(manifest.push(file("more", 1)).is_err());
        assert!(manifest.push(file("most", u64::MAX)).is_err());
        manifest.push(file("empty", 0)).unwrap();
        assert_eq!(manifest.total_bytes(), i64::MAX as u64);
        let heavy = FileEntry {
            size: 1,
            ..folder("folder")
        };
        assert!(Manifest::new().push(heavy).is_err());
        for (zone, fine) in [(MAX_FILE_ZONE, true), (MAX_FILE_ZONE + 1, false)] {
            let marked = FileEntry {
                zone,
                ..file("setup.exe", 1)
            };
            assert_eq!(Manifest::new().push(marked).is_ok(), fine);
        }
    }

    #[test]
    fn the_number_of_files_is_limited() {
        let entries = (0..MAX_FILE_ENTRIES).map(|n| file(&n.to_string(), 1));
        let mut manifest = Manifest::try_from(entries.collect::<Vec<_>>()).unwrap();
        assert!(manifest.push(file("one more", 1)).is_err());
    }

    #[test]
    fn files_with_contents_are_found_in_order() {
        let mut manifest = Manifest::new();
        for entry in [
            folder("d"),
            file("d/a", 3),
            file("d/empty", 0),
            folder("d/e"),
            file("d/b", 4),
            file("last", 0),
        ] {
            manifest.push(entry).unwrap();
        }
        let next: Vec<_> = (0..8).map(|n| manifest.file_from(n)).collect();
        let (a, b) = (Some(1), Some(4));
        assert_eq!(next, [a, a, b, b, b, None, None, None]);
        let before: Vec<_> = (0..7).map(|n| manifest.bytes_before(n)).collect();
        assert_eq!(before, [0, 0, 3, 3, 3, 7, 7]);
        let before: Vec<_> = (0..7).map(|n| manifest.files_before(n)).collect();
        assert_eq!(before, [0, 0, 1, 2, 2, 3, 4]);
        assert_eq!(manifest.files(), 4);
    }

    /// Even the longest names fit, and nothing is lost between pieces.
    #[test]
    fn a_long_list_goes_in_pieces_that_fit() {
        let long = "日".repeat(MAX_FILE_PATH_UTF16 - 6);
        let entries = (0..2_000).map(|n| FileEntry {
            modified: u64::MAX,
            zone: MAX_FILE_ZONE,
            ..file(&format!("{n:06}{long}"), 1 << 40)
        });
        let manifest = Manifest::try_from(entries.collect::<Vec<_>>()).unwrap();
        let mut back = Vec::new();
        for part in manifest.parts() {
            let entries = part.to_vec();
            let framed = encode_transfer(&TransferMessage::List {
                entries,
                more: true,
                left_out: u32::MAX,
            });
            let framed = framed.unwrap();
            let (message, rest) = decode_transfer_frame(&framed).unwrap();
            assert!(rest.is_empty());
            let TransferMessage::List { entries, .. } = message else {
                panic!("{message:?}");
            };
            back.extend(entries);
        }
        assert_eq!(back, manifest.entries());
        let empty = Manifest::new();
        assert_eq!(empty.parts().map(<[_]>::len).collect::<Vec<_>>(), [0]);
    }

    #[test]
    fn transfer_messages_roundtrip_within_their_limits() {
        let block = |offset, len| TransferMessage::Block {
            entry: 7,
            offset,
            bytes: vec![1; len],
        };
        for message in [
            TransferMessage::Open { copy: u64::MAX },
            TransferMessage::GetList,
            TransferMessage::Get {
                entry: u32::MAX,
                offset: u64::MAX,
            },
            block(1 << 40, 1),
            block(u64::MAX - FILE_BLOCK_BYTES as u64, FILE_BLOCK_BYTES),
            TransferMessage::Failed {
                entry: 3,
                why: FileTrouble::Changed,
            },
            TransferMessage::Gone,
        ] {
            let framed = encode_transfer(&message).unwrap();
            let (back, rest) = decode_transfer_frame(&framed).unwrap();
            assert_eq!(back, message);
            assert!(rest.is_empty());
        }
        let impossible = [
            block(0, 0),
            block(0, FILE_BLOCK_BYTES + 1),
            block(u64::MAX, 1),
        ];
        for message in impossible {
            assert!(encode_transfer(&message).is_err());
            // Nor when a peer sends it all the same.
            let payload = postcard::to_allocvec(&message).unwrap();
            assert!(decode_transfer_payload(&payload).is_err());
        }
    }

    /// Names are personal and never logged (I6).
    #[test]
    fn debug_shows_no_names() {
        let mut manifest = Manifest::new();
        manifest.push(folder("salary")).unwrap();
        manifest.push(file("salary/2026.xlsx", 5)).unwrap();
        let list = TransferMessage::List {
            entries: manifest.entries().to_vec(),
            more: false,
            left_out: 0,
        };
        let block = TransferMessage::Block {
            entry: 1,
            offset: 0,
            bytes: b"salary 2026".to_vec(),
        };
        let open = TransferMessage::Open { copy: 2026 };
        let dump = format!("{manifest:?} {list:?} {block:?} {open:?}");
        assert!(!dump.contains("salary") && !dump.contains("2026"), "{dump}");
    }

    proptest! {
        /// Whatever a peer sends: what passes stays below the folder it
        /// is pasted into.
        #[test]
        fn a_path_that_passes_stays_inside(path in r"[a-c./\\: ]{0,12}|\PC{0,40}") {
            if check_path(&path).is_ok() {
                let joined = std::path::Path::new("base").join(&path);
                let parts: Vec<_> = joined.components().collect();
                prop_assert_eq!(parts.len(), 1 + path.split('/').count());
                prop_assert!(parts.iter().all(|p| matches!(p, std::path::Component::Normal(_))));
            }
        }

        #[test]
        fn manifest_roundtrip_proptest(
            sizes in proptest::collection::vec(0u64..1 << 40, 0..40),
            modified in any::<u64>(),
        ) {
            let mut entries = vec![folder("d"), folder("d/é")];
            entries.extend(sizes.iter().enumerate().map(|(n, &size)| FileEntry {
                modified,
                ..file(&format!("d/é/{n}.bin"), size)
            }));
            let bytes = postcard::to_allocvec(&entries).unwrap();
            let back: Vec<FileEntry> = postcard::from_bytes(&bytes).unwrap();
            prop_assert_eq!(&back, &entries);
            let manifest = Manifest::try_from(back).unwrap();
            prop_assert_eq!(manifest.total_bytes(), sizes.iter().sum::<u64>());
            prop_assert_eq!(manifest.entries(), &entries[..]);
        }
    }
}
