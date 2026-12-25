//! Copied image files as one clipboard payload (ADR 0015): names and
//! bytes in a small length-prefixed container.
//!
//! The payload arrives from the network, so decoding is strict: counts
//! and lengths are bounded before anything is allocated, a name can
//! never leave the folder it is written to, and only image extensions
//! are accepted (I8).

use std::fmt;

/// Most files one copy carries.
pub const MAX_IMAGE_FILES: usize = 64;

/// Longest file name kept, in characters, extension included.
const MAX_FILE_NAME_CHARS: usize = 120;

/// First byte of the container.
const CONTAINER_VERSION: u8 = 1;

/// Extensions that count as an image. SVG is left out on purpose: it can
/// carry scripts.
const IMAGE_EXTENSIONS: [&str; 13] = [
    "png", "jpg", "jpeg", "jfif", "gif", "bmp", "webp", "tif", "tiff", "ico", "heic", "heif",
    "avif",
];

/// One copied image file.
#[derive(Clone, PartialEq, Eq)]
pub struct ImageFile {
    /// The file's name, without any folder.
    pub name: String,
    /// The file's contents.
    pub bytes: Vec<u8>,
}

// I6: neither the name nor the contents may land in a `Debug` dump.
impl fmt::Debug for ImageFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageFile")
            .field("bytes", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// Whether `name` ends in one of the accepted image extensions.
pub fn is_image_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        IMAGE_EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(ext))
    })
}

/// Packs `files` into one payload. Files past [`MAX_IMAGE_FILES`] are
/// not carried; callers check the count first.
pub fn encode_image_files(files: &[ImageFile]) -> Vec<u8> {
    let files = &files[..files.len().min(MAX_IMAGE_FILES)];
    let size: usize = files.iter().map(|f| 6 + f.name.len() + f.bytes.len()).sum();
    let mut out = Vec::with_capacity(3 + size);
    out.push(CONTAINER_VERSION);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    for file in files {
        out.extend_from_slice(&(file.name.len() as u16).to_le_bytes());
        out.extend_from_slice(file.name.as_bytes());
        out.extend_from_slice(&(file.bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&file.bytes);
    }
    out
}

/// Unpacks a payload from a peer. `None` when it is malformed, holds no
/// file or names something that is not an image. Names come back safe to
/// create in a folder and distinct from each other.
pub fn decode_image_files(payload: &[u8]) -> Option<Vec<ImageFile>> {
    let mut rest = payload;
    let version = take(&mut rest, 1)?;
    let count = usize::from(u16::from_le_bytes(take(&mut rest, 2)?.try_into().ok()?));
    if version != [CONTAINER_VERSION] || count == 0 || count > MAX_IMAGE_FILES {
        return None;
    }
    let mut files: Vec<ImageFile> = Vec::with_capacity(count);
    for _ in 0..count {
        let name_len = u16::from_le_bytes(take(&mut rest, 2)?.try_into().ok()?);
        let name = std::str::from_utf8(take(&mut rest, usize::from(name_len))?).ok()?;
        let name = unique_name(safe_image_name(name)?, &files);
        let len = u32::from_le_bytes(take(&mut rest, 4)?.try_into().ok()?);
        let bytes = take(&mut rest, len as usize)?.to_vec();
        files.push(ImageFile { name, bytes });
    }
    rest.is_empty().then_some(files)
}

/// Splits the next `len` bytes off `rest`; `None` when it is shorter.
fn take<'a>(rest: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, tail) = rest.split_at_checked(len)?;
    *rest = tail;
    Some(head)
}

/// `raw` as a name that is safe to create on Windows: the last path
/// component without reserved characters, control and direction marks,
/// trailing dots or device names. `None` unless it is an image name.
fn safe_image_name(raw: &str) -> Option<String> {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let clean: String = last.chars().filter(|c| allowed_in_name(*c)).collect();
    let (stem, ext) = clean.rsplit_once('.')?;
    if !is_image_name(&clean) {
        return None;
    }
    let stem: String = stem
        .trim_matches([' ', '.'])
        .chars()
        .take(MAX_FILE_NAME_CHARS - 1 - ext.len())
        .collect();
    let stem = match stem.trim_end_matches([' ', '.']) {
        "" => "image",
        stem => stem,
    };
    let guard = if names_a_device(stem) { "_" } else { "" };
    Some(format!("{guard}{stem}.{ext}"))
}

/// Characters a file name keeps: no reserved ones, no control
/// characters, and no invisible or direction marks that could disguise
/// the extension.
fn allowed_in_name(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
        && !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// Whether Windows would open a device instead of a file for `stem`:
/// `CON`, `NUL`, `COM1`…, whatever follows the first dot.
fn names_a_device(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem).trim_end();
    let base = base.to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (base.chars().count() == 4 && (base.starts_with("COM") || base.starts_with("LPT")))
}

/// `name`, or `name (2)`, `name (3)`… when `taken` already has it
/// (Windows compares names without case).
fn unique_name(name: String, taken: &[ImageFile]) -> String {
    let used = |candidate: &str| {
        taken
            .iter()
            .any(|f| f.name.to_lowercase() == candidate.to_lowercase())
    };
    let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, "png"));
    std::iter::once(name.clone())
        .chain((2..).map(|n| format!("{stem} ({n}).{ext}")))
        .find(|candidate| !used(candidate))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn file(name: &str, bytes: &[u8]) -> ImageFile {
        ImageFile {
            name: name.to_owned(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn files_roundtrip() {
        let files = vec![
            file("holiday.JPG", &[1, 2, 3]),
            file("скриншот 1.png", b""),
            file("photo.final.webp", &[9; 5000]),
        ];
        assert_eq!(decode_image_files(&encode_image_files(&files)), Some(files));
    }

    #[test]
    fn names_from_a_peer_cannot_escape_or_run() {
        let name = |raw: &str| safe_image_name(raw);
        assert_eq!(name(r"..\..\Startup\a.png").as_deref(), Some("a.png"));
        assert_eq!(name("/etc/x/b.jpg").as_deref(), Some("b.jpg"));
        assert_eq!(name(r"C:\Windows\c.gif").as_deref(), Some("c.gif"));
        assert_eq!(name("d<>:\"|?*.png").as_deref(), Some("d.png"));
        assert_eq!(name("  e. .png").as_deref(), Some("e.png"));
        assert_eq!(name("...png").as_deref(), Some("image.png"));
        // A right-to-left mark must not disguise the extension.
        assert_eq!(name("gpj\u{202E}.png").as_deref(), Some("gpj.png"));
        // Device names are not files.
        assert_eq!(name("con.png").as_deref(), Some("_con.png"));
        assert_eq!(name("LPT1.png").as_deref(), Some("_LPT1.png"));
        assert_eq!(name("nul.tar.png").as_deref(), Some("_nul.tar.png"));
        assert_eq!(name("comet.png").as_deref(), Some("comet.png"));
        for bad in [
            "run.exe",
            "a.png.lnk",
            "a.svg",
            "a.png:evil.exe",
            "noext",
            "",
            ".",
            "png",
        ] {
            assert_eq!(name(bad), None, "{bad}");
        }
        let long = name(&format!("{}.jpeg", "é".repeat(400))).unwrap();
        assert_eq!(long.chars().count(), MAX_FILE_NAME_CHARS);
    }

    #[test]
    fn equal_names_are_told_apart() {
        let sent = [
            file("a.png", b"1"),
            file("A.PNG", b"2"),
            file(r"x\a.png", b"3"),
        ];
        let names: Vec<String> = decode_image_files(&encode_image_files(&sent))
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["a.png", "A (2).PNG", "a (3).png"]);
    }

    #[test]
    fn malformed_payloads_are_refused() {
        let good = encode_image_files(&[file("a.png", &[7; 40])]);
        assert!(decode_image_files(&good).is_some());
        for len in 0..good.len() {
            assert_eq!(decode_image_files(&good[..len]), None, "cut at {len}");
        }
        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(decode_image_files(&trailing), None);
        let mut version = good.clone();
        version[0] = 9;
        assert_eq!(decode_image_files(&version), None);
        // A huge declared length must fail, not allocate.
        let mut huge = good;
        let at = 3 + 2 + "a.png".len();
        huge[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode_image_files(&huge), None);
        // One bad name spoils the whole copy: nothing arrives in part.
        let mixed = encode_image_files(&[file("a.png", b"1"), file("b.exe", b"2")]);
        assert_eq!(decode_image_files(&mixed), None);
        assert_eq!(decode_image_files(&[1, 0, 0]), None, "no files");
        assert_eq!(decode_image_files(&[1, 65, 0]), None, "too many files");
    }

    #[test]
    fn debug_shows_neither_name_nor_contents() {
        let dump = format!("{:?}", file("passport.png", b"secret"));
        assert!(!dump.contains("passport"), "{dump}");
        assert!(!dump.contains("secret"), "{dump}");
    }
}
