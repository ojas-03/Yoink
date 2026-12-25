//! The list of files that come with a paste, as Windows wants it: a
//! `FILEGROUPDESCRIPTORW`.

use yoink_platform::VirtualFile;

/// Size of one `FILEDESCRIPTORW`.
const ENTRY: usize = 592;
/// Where its fields are. It has no gaps.
const ATTRIBUTES: usize = 36;
const WRITTEN: usize = 56;
const SIZE_HIGH: usize = 64;
const SIZE_LOW: usize = 68;
const NAME: usize = 72;

/// What is filled in. Without `FD_PROGRESSUI`: Yoink shows the progress
/// itself (ADR 0018).
const FD_ATTRIBUTES: u32 = 0x4;
const FD_WRITESTIME: u32 = 0x20;
const FD_FILESIZE: u32 = 0x40;
const FD_UNICODE: u32 = 0x8000_0000;

/// Separates the parts of a path in Yoink, and in Windows.
const SLASH: u16 = 0x2F;
const BACKSLASH: u16 = 0x5C;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// The size of the list for `count` files.
pub fn list_size(count: usize) -> usize {
    size_of::<u32>() + count * ENTRY
}

/// Writes the list of `files` to `out`, which has [`list_size`] bytes, all
/// zero.
pub fn write_list(files: &[VirtualFile], out: &mut [u8]) {
    let (count, entries) = out.split_at_mut(size_of::<u32>());
    count.copy_from_slice(&(files.len() as u32).to_le_bytes());
    for (file, entry) in files.iter().zip(entries.as_chunks_mut::<ENTRY>().0) {
        let mut put = |at: usize, value: u32| {
            entry[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        let (attributes, mut filled) = if file.dir {
            (FILE_ATTRIBUTE_DIRECTORY, FD_UNICODE | FD_ATTRIBUTES)
        } else {
            let filled = FD_UNICODE | FD_ATTRIBUTES | FD_FILESIZE;
            (FILE_ATTRIBUTE_NORMAL, filled)
        };
        if file.modified != 0 {
            filled |= FD_WRITESTIME;
        }
        put(0, filled);
        put(ATTRIBUTES, attributes);
        put(WRITTEN, file.modified as u32);
        put(WRITTEN + 4, (file.modified >> 32) as u32);
        put(SIZE_HIGH, (file.size >> 32) as u32);
        put(SIZE_LOW, file.size as u32);
        // The list was checked: every path fits, with a zero behind it.
        let room = entry[NAME..ENTRY - 2].as_chunks_mut::<2>().0;
        for (unit, to) in file.path.encode_utf16().zip(room) {
            let unit = if unit == SLASH { BACKSLASH } else { unit };
            *to = unit.to_le_bytes();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use windows::Win32::UI::Shell::{
        FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW,
    };

    use super::*;

    /// Read back the way Windows does.
    #[test]
    fn the_list_is_what_windows_reads() {
        assert_eq!(size_of::<FILEDESCRIPTORW>(), ENTRY);
        let files = [
            VirtualFile {
                path: "trip".into(),
                size: 0,
                modified: 0,
                dir: true,
            },
            VirtualFile {
                path: "trip/day 1/ünï 😀.jpg".into(),
                size: 0x1_2345_6789,
                modified: 0x01DC_ABCD_1234_5678,
                dir: false,
            },
            VirtualFile {
                path: "x".repeat(259),
                size: 7,
                modified: 1,
                dir: false,
            },
        ];
        let mut list = vec![0; list_size(files.len())];
        write_list(&files, &mut list);
        assert_eq!(list[..4], 3u32.to_le_bytes());
        let entries: Vec<FILEDESCRIPTORW> = list[4..]
            .as_chunks::<ENTRY>()
            .0
            .iter()
            // SAFETY: plain data of exactly this size, read unaligned.
            .map(|entry| unsafe { entry.as_ptr().cast::<FILEDESCRIPTORW>().read_unaligned() })
            .collect();
        let name = |entry: &FILEDESCRIPTORW| {
            let name = entry.cFileName;
            let end = name.iter().position(|c| *c == 0).unwrap();
            String::from_utf16(&name[..end]).unwrap()
        };
        let backslash = char::from(92).to_string();
        for (file, entry) in files.iter().zip(&entries) {
            assert_eq!(name(entry), file.path.replace('/', &backslash));
            let (high, low) = (entry.nFileSizeHigh, entry.nFileSizeLow);
            assert_eq!((u64::from(high) << 32) | u64::from(low), file.size);
            let written = entry.ftLastWriteTime;
            let (high, low) = (written.dwHighDateTime, written.dwLowDateTime);
            assert_eq!((u64::from(high) << 32) | u64::from(low), file.modified);
            assert_eq!(entry.dwFileAttributes & 0x10 != 0, file.dir);
            let filled = entry.dwFlags;
            let has = |flag: i32| filled & flag as u32 != 0;
            assert!(has(FD_UNICODE.0) && has(FD_ATTRIBUTES.0) && !has(FD_PROGRESSUI.0));
            assert_eq!(has(FD_FILESIZE.0), !file.dir);
            assert_eq!(has(FD_WRITESTIME.0), file.modified != 0);
        }
    }
}
