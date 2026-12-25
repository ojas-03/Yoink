//! Clipboard format bookkeeping for [`super::WinClipboard`]: which OS
//! format carries which [`ClipboardFormat`], the privacy flags, and the
//! text transcoding. All pure — registered formats have runtime ids,
//! resolved once at thread start and passed in.

use yoink_platform::ClipboardFormat;

/// `CF_DIB`.
pub const CF_DIB: u32 = 8;
/// `CF_UNICODETEXT`.
pub const CF_UNICODETEXT: u32 = 13;
/// `CF_HDROP`: files copied in File Explorer.
pub const CF_HDROP: u32 = 15;
/// `CF_DIBV5`.
pub const CF_DIBV5: u32 = 17;

/// Registered clipboard format names, resolved with
/// `RegisterClipboardFormatW` once when the clipboard thread starts.
pub mod names {
    /// Standard `HTML Format` (CF_HTML).
    pub const HTML: &str = "HTML Format";
    /// Standard `Rich Text Format` (CF_RTF).
    pub const RTF: &str = "Rich Text Format";
    /// A PNG file's bytes — browsers, Office and the Snipping Tool all
    /// use this name.
    pub const PNG: &str = "PNG";
    /// Whether pasted files are copied or moved.
    pub const DROP_EFFECT: &str = "Preferred DropEffect";
    /// Its presence marks content do-not-sync (the Emacs convention
    /// Windows password managers adopted).
    pub const EXCLUDE_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
    /// A `DWORD` payload of 0 marks content out of clipboard history —
    /// history-off content is privacy-marked, so also do-not-sync.
    pub const CAN_HISTORY: &str = "CanIncludeInClipboardHistory";
    /// A `DWORD` payload of 0 marks content out of cloud sync — the
    /// same privacy signal as `CAN_HISTORY`.
    pub const CAN_CLOUD: &str = "CanUploadToCloudClipboard";
    /// OLE's links to the copying program's live object. They mean
    /// nothing once another window owns the clipboard.
    pub const OLE: [&str; 2] = ["DataObject", "Ole Private Data"];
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
    /// `Preferred DropEffect`.
    pub drop_effect: u32,
    /// `ExcludeClipboardContentFromMonitorProcessing`.
    pub exclude_monitor: u32,
    /// `CanIncludeInClipboardHistory`.
    pub can_history: u32,
    /// `CanUploadToCloudClipboard`.
    pub can_cloud: u32,
    /// The [`names::OLE`] formats.
    pub ole: [u32; 2],
}

/// Whether a format's data is a plain memory block. The others are GDI
/// objects or drawn by their owner; Windows makes the bitmap again from
/// the `CF_DIB` it offers beside it.
pub fn is_block(id: u32) -> bool {
    // Bitmap, metafile picture, palette, enhanced metafile; owner display
    // and the display-only variants; private and GDI object ranges.
    !matches!(id, 2 | 3 | 9 | 14 | 0x80..=0x8F | 0x200..=0x3FF)
}

/// The logical format an OS id carries, if it is one we read.
pub fn logical_for_os(id: u32, ids: &FormatIds) -> Option<ClipboardFormat> {
    match id {
        CF_UNICODETEXT => Some(ClipboardFormat::Text),
        CF_DIB | CF_DIBV5 => Some(ClipboardFormat::Image),
        CF_HDROP => Some(ClipboardFormat::ImageFiles),
        _ if id == ids.html => Some(ClipboardFormat::Html),
        _ if id == ids.rtf => Some(ClipboardFormat::Rtf),
        _ if id == ids.png => Some(ClipboardFormat::Png),
        _ => None,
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

/// Makes a copy fit `max_bytes`. Formatted text says what the plain text
/// beside it says, and with pictures inside it can be enormous: it is
/// left out before the whole copy stays behind. `Err` is the size of a
/// copy that is too large even so.
pub fn fit(formats: &mut Vec<(ClipboardFormat, Vec<u8>)>, max_bytes: u64) -> Result<(), u64> {
    let total = |formats: &[(ClipboardFormat, Vec<u8>)]| -> u64 {
        formats.iter().map(|(_, bytes)| bytes.len() as u64).sum()
    };
    for bulky in [ClipboardFormat::Rtf, ClipboardFormat::Html] {
        if total(formats) > max_bytes && formats.iter().any(|(f, _)| *f == ClipboardFormat::Text) {
            formats.retain(|(format, _)| *format != bulky);
        }
    }
    match total(formats) {
        size if size > max_bytes => Err(size),
        _ => Ok(()),
    }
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

/// A `CF_UNICODETEXT` payload → `String`. The text ends at the first
/// nul: the block behind it may be larger than the text. Lone surrogates
/// become the replacement character — a malformed payload cannot fail a
/// paste. `None` when there is no text.
pub fn payload_to_text(bytes: &[u8]) -> Option<String> {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|unit| *unit != 0)
        .collect();
    (!units.is_empty()).then(|| String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn os_ids_map_to_what_they_carry() {
        let ids = FormatIds {
            html: 0xC001,
            rtf: 0xC002,
            png: 0xC003,
            drop_effect: 0xC004,
            exclude_monitor: 0xC005,
            can_history: 0xC006,
            can_cloud: 0xC007,
            ole: [900, 901],
        };
        for (id, format) in [
            (13, Some(ClipboardFormat::Text)),
            (8, Some(ClipboardFormat::Image)),
            (17, Some(ClipboardFormat::Image)),
            (15, Some(ClipboardFormat::ImageFiles)),
            (0xC001, Some(ClipboardFormat::Html)),
            (0xC002, Some(ClipboardFormat::Rtf)),
            (0xC003, Some(ClipboardFormat::Png)),
            (0xC004, None),
            (0xC005, None),
            (2, None),
        ] {
            assert_eq!(logical_for_os(id, &ids), format, "{id:#x}");
        }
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
    fn only_formatted_text_is_left_out_to_fit() {
        use ClipboardFormat::{Html, Png, Rtf, Text};
        let fitted = |sizes: &[(ClipboardFormat, usize)]| {
            let mut formats: Vec<_> = sizes.iter().map(|(f, n)| (*f, vec![0; *n])).collect();
            fit(&mut formats, 100).map(|()| formats.iter().map(|(f, _)| *f).collect::<Vec<_>>())
        };
        assert_eq!(fitted(&[(Rtf, 60), (Text, 40)]), Ok(vec![Rtf, Text]));
        assert_eq!(
            fitted(&[(Rtf, 900), (Html, 50), (Text, 5)]),
            Ok(vec![Html, Text])
        );
        assert_eq!(fitted(&[(Rtf, 9), (Html, 900), (Text, 5)]), Ok(vec![Text]));
        // Never the picture itself, and nothing that has no plain twin.
        assert_eq!(fitted(&[(Html, 5), (Png, 900)]), Err(905));
        assert_eq!(fitted(&[(Rtf, 900)]), Err(900));
        assert_eq!(fitted(&[(Html, 5), (Text, 900)]), Err(900));
    }

    #[test]
    fn text_payload_roundtrip() {
        let payload = text_to_payload("héllo\r\nwörld".as_bytes()).unwrap();
        assert_eq!(payload_to_text(&payload).as_deref(), Some("héllo\r\nwörld"));
        // The block may be larger than the text; what follows the nul
        // is not text.
        let mut roomy = payload;
        roomy.extend_from_slice(&[0, 0, 0x41, 0x00, 0x42]);
        assert_eq!(payload_to_text(&roomy).as_deref(), Some("héllo\r\nwörld"));
    }

    #[test]
    fn payload_rejects_garbage() {
        assert_eq!(payload_to_text(&[]), None);
        assert_eq!(payload_to_text(&[0x61]), None); // half a character
        assert_eq!(payload_to_text(&[0, 0]), None); // empty text
        // Lone surrogate: replaced, not an error.
        let s = payload_to_text(&[0x00, 0xD8]).unwrap();
        assert_eq!(s, "\u{FFFD}");
        assert!(text_to_payload(&[0xFF]).is_none()); // invalid UTF-8
    }
}
