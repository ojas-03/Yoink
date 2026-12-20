//! Clipboard format bookkeeping for [`super::WinClipboard`]: the
//! mapping between [`ClipboardFormat`] and OS format ids, the
//! privacy-flag evaluation, and the text transcoding. All pure —
//! the OS ids are resolved once at thread start (registered formats
//! have runtime ids) and passed in.

use yoink_platform::ClipboardFormat;

/// `CF_UNICODETEXT` — `CLIPBOARD_FORMAT(13)`.
pub const CF_UNICODETEXT: u32 = 13;
/// `CF_DIB` — `CLIPBOARD_FORMAT(8)`.
pub const CF_DIB: u32 = 8;
/// `CF_DIBV5` — `CLIPBOARD_FORMAT(17)`.
pub const CF_DIBV5: u32 = 17;

/// Registered clipboard format names, resolved with
/// `RegisterClipboardFormatW` once when the clipboard thread starts.
pub mod names {
    /// Standard `HTML Format` (CF_HTML).
    pub const HTML: &str = "HTML Format";
    /// Standard `Rich Text Format` (CF_RTF).
    pub const RTF: &str = "Rich Text Format";
    /// A PNG file's bytes — browsers, Office and Windows' screenshot
    /// tool all use this name.
    pub const PNG: &str = "PNG";
    /// Its presence marks content do-not-sync (the Emacs convention
    /// Windows password managers adopted).
    pub const EXCLUDE_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
    /// A `DWORD` payload of 0 marks content out of clipboard history —
    /// history-off content is privacy-marked, so also do-not-sync.
    pub const CAN_HISTORY: &str = "CanIncludeInClipboardHistory";
    /// A `DWORD` payload of 0 marks content out of cloud sync — the
    /// same privacy signal as `CAN_HISTORY`.
    pub const CAN_CLOUD: &str = "CanUploadToCloudClipboard";
}

/// The runtime ids of the registered formats (P4-T1).
#[derive(Debug, Clone, Copy)]
pub struct FormatIds {
    /// `HTML Format`.
    pub html: u32,
    /// `Rich Text Format`.
    pub rtf: u32,
    /// `PNG`.
    pub png: u32,
    /// `ExcludeClipboardContentFromMonitorProcessing`.
    pub exclude_monitor: u32,
    /// `CanIncludeInClipboardHistory`.
    pub can_history: u32,
    /// `CanUploadToCloudClipboard`.
    pub can_cloud: u32,
}

/// The OS format ids a [`ClipboardFormat`] writes under, promised-first
/// order. `Image` advertises both DIB flavours: sources store V5 when
/// they have it, and Windows synthesises `CF_BITMAP` from either.
/// Registered formats live in [`registered_os_ids`].
pub fn os_ids_for(format: ClipboardFormat) -> &'static [u32] {
    match format {
        ClipboardFormat::Text => &[CF_UNICODETEXT],
        ClipboardFormat::Image => &[CF_DIBV5, CF_DIB],
        ClipboardFormat::Html | ClipboardFormat::Rtf | ClipboardFormat::Png => &[],
    }
}

/// The OS ids for the registered formats — separate from
/// [`os_ids_for`] because the ids are runtime values.
pub fn registered_os_ids(format: ClipboardFormat, ids: &FormatIds) -> Option<u32> {
    match format {
        ClipboardFormat::Html => Some(ids.html),
        ClipboardFormat::Rtf => Some(ids.rtf),
        ClipboardFormat::Png => Some(ids.png),
        _ => None,
    }
}

/// Every OS id a logical format may occupy, in preference order: the
/// read path scans them and takes the first present.
pub fn candidates_for(format: ClipboardFormat, ids: &FormatIds) -> Vec<u32> {
    let mut out = os_ids_for(format).to_vec();
    out.extend(registered_os_ids(format, ids));
    out
}

/// The logical format an OS id belongs to, for `WM_RENDERFORMAT` —
/// both DIB flavours map to `Image`.
pub fn logical_for_os(id: u32, ids: &FormatIds) -> Option<ClipboardFormat> {
    if id == CF_UNICODETEXT {
        Some(ClipboardFormat::Text)
    } else if id == CF_DIB || id == CF_DIBV5 {
        Some(ClipboardFormat::Image)
    } else if id == ids.html {
        Some(ClipboardFormat::Html)
    } else if id == ids.rtf {
        Some(ClipboardFormat::Rtf)
    } else if id == ids.png {
        Some(ClipboardFormat::Png)
    } else {
        None
    }
}

/// Privacy flags gathered from the clipboard (P4-T1): whether the
/// explicit exclude format is present, and the `DWORD` values of the
/// two can-flags when present (`None` = format absent). Excluded means
/// "never sync" — password managers mark copies this way.
pub fn excluded(
    has_exclude_monitor: bool,
    can_history: Option<u32>,
    can_cloud: Option<u32>,
) -> bool {
    has_exclude_monitor || can_history == Some(0) || can_cloud == Some(0)
}

/// UTF-8 clipboard text → the `CF_UNICODETEXT` payload (UTF-16LE with a
/// terminating nul, byte-exact line endings kept).
pub fn text_to_payload(text: &[u8]) -> Option<Vec<u8>> {
    let s = std::str::from_utf8(text).ok()?;
    let mut out = Vec::with_capacity(s.len() * 2 + 2);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&[0, 0]);
    Some(out)
}

/// A `CF_UNICODETEXT` payload → `String`. A trailing nul is stripped;
/// lone surrogates become the replacement character — a malformed
/// payload cannot fail a paste.
pub fn payload_to_text(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    if units.last() == Some(&0) {
        units.pop();
    }
    Some(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn ids() -> FormatIds {
        FormatIds {
            html: 0xC001,
            rtf: 0xC002,
            exclude_monitor: 0xC003,
            can_history: 0xC004,
            can_cloud: 0xC005,
            png: 0xC006,
        }
    }

    #[test]
    fn os_id_mapping_is_bidirectional() {
        let ids = ids();
        assert_eq!(candidates_for(ClipboardFormat::Text, &ids), vec![13]);
        assert_eq!(candidates_for(ClipboardFormat::Image, &ids), vec![17, 8]);
        assert_eq!(candidates_for(ClipboardFormat::Html, &ids), vec![0xC001]);
        assert_eq!(candidates_for(ClipboardFormat::Rtf, &ids), vec![0xC002]);
        assert_eq!(logical_for_os(13, &ids), Some(ClipboardFormat::Text));
        assert_eq!(logical_for_os(8, &ids), Some(ClipboardFormat::Image));
        assert_eq!(logical_for_os(17, &ids), Some(ClipboardFormat::Image));
        assert_eq!(logical_for_os(0xC001, &ids), Some(ClipboardFormat::Html));
        assert_eq!(logical_for_os(0xC002, &ids), Some(ClipboardFormat::Rtf));
        assert_eq!(candidates_for(ClipboardFormat::Png, &ids), vec![0xC006]);
        assert_eq!(logical_for_os(0xC006, &ids), Some(ClipboardFormat::Png));
        assert_eq!(logical_for_os(0xC003, &ids), None);
        assert_eq!(logical_for_os(42, &ids), None);
    }

    #[test]
    fn exclusion_flags() {
        assert!(excluded(true, None, None));
        assert!(excluded(false, Some(0), None));
        assert!(excluded(false, None, Some(0)));
        assert!(!excluded(false, Some(1), Some(1)));
        assert!(!excluded(false, None, None));
    }

    #[test]
    fn text_payload_roundtrip() {
        let payload = text_to_payload("héllo\r\nwörld".as_bytes()).unwrap();
        assert_eq!(payload_to_text(&payload).as_deref(), Some("héllo\r\nwörld"));
    }

    #[test]
    fn payload_rejects_garbage() {
        assert_eq!(payload_to_text(&[]), None);
        assert_eq!(payload_to_text(&[0x61]), None); // odd length
        // Lone surrogate: replaced, not an error.
        let s = payload_to_text(&[0x00, 0xD8]).unwrap();
        assert_eq!(s, "\u{FFFD}");
        assert!(text_to_payload(&[0xFF]).is_none()); // invalid UTF-8
    }
}
