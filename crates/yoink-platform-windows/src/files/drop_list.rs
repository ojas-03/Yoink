//! The list of paths that Windows calls `CF_HDROP`.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

/// Bytes in a `DROPFILES` header.
const DROPFILES_BYTES: u32 = 20;

/// The `CF_HDROP` payload naming `paths`.
pub fn drop_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&DROPFILES_BYTES.to_le_bytes());
    out.extend_from_slice(&[0; 12]); // drop point, "not client area"
    out.extend_from_slice(&1u32.to_le_bytes()); // wide characters
    let names = paths
        .iter()
        .flat_map(|path| path.as_os_str().encode_wide().chain([0]));
    for unit in names.chain([0]) {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// The paths in such a list.
///
/// # Safety
///
/// `list` is a valid one until this returns.
pub unsafe fn dropped_paths(list: HDROP) -> Vec<PathBuf> {
    // SAFETY: valid as the caller says; index -1 asks for the count.
    let count = unsafe { DragQueryFileW(list, u32::MAX, None) };
    (0..count)
        .map(|index| {
            // SAFETY: a valid index; no buffer asks for the length.
            let len = unsafe { DragQueryFileW(list, index, None) } as usize;
            let mut path = vec![0u16; len + 1];
            // SAFETY: `path` has room for the name and its terminator.
            unsafe { DragQueryFileW(list, index, Some(&mut path)) };
            PathBuf::from(OsString::from_wide(&path[..len]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn drop_list_is_a_wide_double_nul_terminated_list() {
        let list = drop_list(&[PathBuf::from(r"C:\é.png"), PathBuf::from("b")]);
        assert_eq!(&list[..4], &20u32.to_le_bytes());
        assert_eq!(&list[16..20], &1u32.to_le_bytes());
        let wide: Vec<u16> = list[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let expected = concat!(r"C:\é.png", "\0b\0\0");
        let expected: Vec<u16> = expected.encode_utf16().collect();
        assert_eq!(wide, expected);
    }
}
