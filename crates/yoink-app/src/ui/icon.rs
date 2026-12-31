//! Icons: letters of the font that Windows has for its own.

use gpui::{Div, div, prelude::*, px};

use super::theme::{self, Ink, color, space};

macro_rules! icons {
    ($($(#[$about:meta])* $name:ident = $letter:literal),* $(,)?) => {
        /// An icon by what it stands for.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Icon {
            $($(#[$about])* $name),*
        }

        impl Icon {
            #[cfg(test)]
            const ALL: &[Self] = &[$(Self::$name),*];

            const fn letter(self) -> char {
                match self {
                    $(Self::$name => $letter),*
                }
            }
        }
    };
}

// The same letters stand for the same things in the font of Windows 10.
icons! {
    Add = '\u{E710}',
    Check = '\u{E73E}',
    Clipboard = '\u{E77F}',
    Close = '\u{E711}',
    /// Closed, and to be opened.
    ChevronDown = '\u{E70D}',
    ChevronUp = '\u{E70E}',
    Copy = '\u{E8C8}',
    Cursor = '\u{E8B0}',
    Error = '\u{EA39}',
    File = '\u{E8A5}',
    Info = '\u{E946}',
    Left = '\u{E72B}',
    Pause = '\u{E769}',
    Pc = '\u{E7F8}',
    Play = '\u{E768}',
    Right = '\u{E72A}',
    /// Files that go to another PC.
    Send = '\u{E724}',
    Warning = '\u{E7BA}',
    Window = '\u{E737}',
}

impl Icon {
    /// So large, in this colour.
    pub fn draw(self, size: f32, ink: Ink) -> Div {
        div()
            .flex_none()
            .font_family(theme::icon_font())
            .font_weight(gpui::FontWeight::NORMAL)
            .text_size(space(size))
            .line_height(px(size))
            .text_color(color(ink))
            .child(self.letter().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All of them lie where Windows' fonts have their icons, and none stands for two
    /// things.
    #[test]
    fn every_icon_is_one_of_windows() {
        for (n, icon) in Icon::ALL.iter().enumerate() {
            let letter = icon.letter();
            assert!(('\u{E700}'..='\u{F8FF}').contains(&letter), "{icon:?}");
            let twin = Icon::ALL[..n].iter().find(|other| other.letter() == letter);
            assert_eq!(twin, None, "{icon:?}");
        }
    }
}
