//! Display-name sanitising for names received from peers or typed by the
//! user. Names are shown in the UI and written to logs, so control and
//! bidirectional-override characters, which can hide or reorder text,
//! are removed (spec 3.6).

use crate::MAX_NAME_CHARS;

/// Shown when a peer's device name is empty after sanitising.
pub const DEFAULT_DEVICE_NAME: &str = "Yoink device";

/// Shown when a room name is empty after sanitising.
pub const DEFAULT_ROOM_NAME: &str = "Yoink room";

/// Cleans `raw` for display: line breaks and tabs become spaces, control
/// and bidi/format override characters are dropped, the ends are trimmed
/// and the result is cut to at most `max_chars` characters (never inside
/// a character). Letters, digits, spaces and punctuation such as `_` and
/// `-` are kept. The result may be empty.
pub fn sanitize_name(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}' => ' ',
            other => other,
        })
        .filter(|&c| !c.is_control() && !is_bidi_char(c))
        .collect();
    let truncated: String = cleaned.trim().chars().take(max_chars).collect();
    truncated.trim_end().to_owned()
}

/// [`sanitize_name`] with [`MAX_NAME_CHARS`], returning `fallback` when
/// nothing is left.
pub fn sanitize_name_or_default(raw: &str, fallback: &str) -> String {
    let name = sanitize_name(raw, MAX_NAME_CHARS);
    if name.is_empty() {
        fallback.to_owned()
    } else {
        name
    }
}

/// Unicode bidi and format characters that can reorder or hide text.
fn is_bidi_char(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}'   // LRE RLE PDF LRO RLO
        | '\u{2066}'..='\u{2069}' // LRI RLI FSI PDI
        | '\u{200E}' | '\u{200F}' // LRM RLM
        | '\u{061C}'              // ALM
        | '\u{FEFF}'              // zero-width no-break space (BOM)
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn preserves_underscores_and_strips_bidi_and_controls() {
        // Ordinary names survive verbatim, underscores included.
        assert_eq!(
            sanitize_name("OJAS_PREDATOR", MAX_NAME_CHARS),
            "OJAS_PREDATOR"
        );
        assert_eq!(
            sanitize_name("my-pc_2 (desk) é 日本", MAX_NAME_CHARS),
            "my-pc_2 (desk) é 日本"
        );

        // Every bidi/format override and control character is dropped.
        for c in [
            '\u{200E}', '\u{200F}', '\u{061C}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{FEFF}', '\0', '\u{7}',
            '\u{1B}', '\u{7F}', '\u{80}', '\u{9F}',
        ] {
            assert_eq!(
                sanitize_name(&format!("ab{c}cd"), MAX_NAME_CHARS),
                "abcd",
                "kept U+{:04X}",
                c as u32
            );
        }

        // Line and tab separators become spaces, then the ends are trimmed.
        assert_eq!(
            sanitize_name("a\r\nb\tc\u{2028}d\u{2029}e", MAX_NAME_CHARS),
            "a  b c d e"
        );
        assert_eq!(sanitize_name("  \t pad \n ", MAX_NAME_CHARS), "pad");

        // Truncation counts characters, not bytes, and never splits one.
        assert_eq!(sanitize_name("ééééé", 3), "ééé");
        assert_eq!(sanitize_name("ab 😀x", 4), "ab 😀");
        // Whitespace left at the cut is trimmed too.
        assert_eq!(sanitize_name("ab   cd", 3), "ab");
        let long = "x".repeat(100);
        assert_eq!(
            sanitize_name(&long, MAX_NAME_CHARS),
            "x".repeat(MAX_NAME_CHARS)
        );

        // Empty results fall back to the given default.
        assert_eq!(sanitize_name("", MAX_NAME_CHARS), "");
        assert_eq!(
            sanitize_name_or_default("", DEFAULT_DEVICE_NAME),
            DEFAULT_DEVICE_NAME
        );
        assert_eq!(
            sanitize_name_or_default(" \t\r\n ", DEFAULT_ROOM_NAME),
            DEFAULT_ROOM_NAME
        );
        assert_eq!(
            sanitize_name_or_default("\u{202E}\u{FEFF}\u{7}", DEFAULT_ROOM_NAME),
            DEFAULT_ROOM_NAME
        );
        assert_eq!(
            sanitize_name_or_default("OJAS_PREDATOR", DEFAULT_DEVICE_NAME),
            "OJAS_PREDATOR"
        );
        assert_eq!(
            sanitize_name_or_default(&long, DEFAULT_DEVICE_NAME),
            "x".repeat(MAX_NAME_CHARS)
        );
        // The defaults are themselves clean.
        for default in [DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME] {
            assert_eq!(sanitize_name(default, MAX_NAME_CHARS), default);
        }
    }
}
