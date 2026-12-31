//! The look that everything shares: a part of Windows, in its greys, with its accent
//! colour and its fonts, light or dark as the user has it. Nothing glows. Sizes are pixels
//! at 100 %.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use gpui::{
    App, BoxShadow, FontWeight, Hsla, Pixels, StyleRefinement, Styled, point, px, rgb, rgba,
};
use yoink_platform_windows::{accent_color, dress_own_window};

/// A colour by what it is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    /// The ground of a page, and of the title bar.
    Ground,
    /// What lies deeper than that: the desk, a code.
    Inset,
    /// What lies on it: rows, dialogs.
    Card,
    /// The same below the mouse.
    CardHover,
    /// What there is to read.
    Text,
    /// What explains that.
    Quiet,
    /// What hardly matters, and the outline of a switch that is off.
    Faint,
    /// Between two rows, and around a card.
    Line,
    /// Around something to press or to type in.
    Edge,
    /// A button or a field, and the same below the mouse.
    Control,
    ControlHover,
    /// A screen on the desk, and the same below the mouse or when it is chosen.
    Screen,
    ScreenHover,
    /// What is on, chosen, or the one main button; and what is written on it.
    Accent,
    OnAccent,
    /// It works.
    Good,
    /// The user should know; and the ground of a bar that says so.
    Warning,
    WarningGround,
    /// It has failed, or cannot be undone; and the ground of a bar that says so.
    Bad,
    BadGround,
    /// Behind a dialog.
    Scrim,
}

/// Whether the user wants light programs.
static LIGHT: AtomicBool = AtomicBool::new(false);
/// His accent colour, as it is to be used on that ground.
static ACCENT: AtomicU32 = AtomicU32::new(0x4CC2FF);

/// What Windows takes when nobody has chosen another one, on dark and on light.
const ACCENTS: [u32; 2] = [0x4CC2FF, 0x005FB8];

fn choose(light: bool, accent: Option<u32>) {
    LIGHT.store(light, Ordering::Relaxed);
    let accent = accent.unwrap_or(ACCENTS[usize::from(light)]);
    ACCENT.store(accent, Ordering::Relaxed);
}

/// How bright a colour is to the eye, from 0 to 1.
fn brightness(hex: u32) -> f32 {
    let [_, r, g, b] = hex.to_be_bytes().map(|part| f32::from(part) / 255.0);
    0.299 * r + 0.587 * g + 0.114 * b
}

/// The colour as `0xRRGGBBAA`.
fn hex(ink: Ink) -> u32 {
    let light = LIGHT.load(Ordering::Relaxed);
    let accent = ACCENT.load(Ordering::Relaxed);
    let pick = |dark: u32, bright: u32| if light { bright } else { dark };
    match ink {
        Ink::Ground => pick(0x202020FF, 0xF3F3F3FF),
        Ink::Inset => pick(0x1A1A1AFF, 0xE9E9E9FF),
        Ink::Card => pick(0x2B2B2BFF, 0xFBFBFBFF),
        Ink::CardHover => pick(0x323232FF, 0xF6F6F6FF),
        Ink::Text => pick(0xFFFFFFFF, 0x1B1B1BFF),
        Ink::Quiet => pick(0xC8C8C8FF, 0x5A5A5AFF),
        Ink::Faint => pick(0x9A9A9AFF, 0x767676FF),
        Ink::Line => pick(0xFFFFFF12, 0x00000012),
        Ink::Edge => pick(0xFFFFFF1F, 0x00000029),
        Ink::Control => pick(0x373737FF, 0xFFFFFFFF),
        Ink::ControlHover => pick(0x3D3D3DFF, 0xF6F6F6FF),
        Ink::Screen => pick(0x434343FF, 0xD2D2D2FF),
        Ink::ScreenHover => pick(0x4F4F4FFF, 0xC6C6C6FF),
        Ink::Accent => accent << 8 | 0xFF,
        // Whatever the user has chosen has to be readable.
        Ink::OnAccent if brightness(accent) > 0.5 => 0x000000FF,
        Ink::OnAccent => 0xFFFFFFFF,
        Ink::Good => pick(0x6CCB5FFF, 0x0F7B0FFF),
        Ink::Warning => pick(0xFCE100FF, 0x9D5D00FF),
        Ink::WarningGround => pick(0x433519FF, 0xFFF4CEFF),
        Ink::Bad => pick(0xFF99A4FF, 0xC42B1CFF),
        Ink::BadGround => pick(0x442726FF, 0xFDE7E9FF),
        Ink::Scrim => pick(0x00000073, 0x0000004D),
    }
}

pub fn color(ink: Ink) -> Hsla {
    rgba(hex(ink)).into()
}

/// Gives the title bar of the window with this title the colour of what is below it.
pub fn dress(title: &str) {
    let light = LIGHT.load(Ordering::Relaxed);
    if let Err(error) = dress_own_window(title, hex(Ink::Ground) >> 8, light) {
        tracing::warn!(%error, "the title bar has another colour");
    }
}

/// Everything looks as the user has it in Windows' settings, from the next frame on. Gives
/// whether that is something new.
pub fn follow_windows(light: bool) -> bool {
    let before = (
        LIGHT.load(Ordering::Relaxed),
        ACCENT.load(Ordering::Relaxed),
    );
    choose(light, accent_color(light));
    before != (light, ACCENT.load(Ordering::Relaxed))
}

/// Of a button or a field.
pub const RADIUS: f32 = 4.0;
/// Of a card.
pub const RADIUS_CARD: f32 = 6.0;
/// Of the desk and of a dialog.
pub const RADIUS_LARGE: f32 = 8.0;

pub const XS: f32 = 4.0;
pub const SM: f32 = 8.0;
pub const MD: f32 = 16.0;
pub const LG: f32 = 24.0;

pub fn space(size: f32) -> Pixels {
    px(size)
}

/// The names of Windows' fonts: for text, for headings, and for icons.
struct Fonts {
    text: &'static str,
    heading: &'static str,
    icons: &'static str,
}

static FONTS: OnceLock<Fonts> = OnceLock::new();

/// Looks which of them this version of Windows has. Windows 10 has the older ones.
pub fn find_fonts(cx: &App) {
    let all = cx.text_system().all_font_names();
    let first = |names: [&'static str; 2]| {
        let there = |name: &&str| all.iter().any(|font| font == name);
        names.into_iter().find(there).unwrap_or(names[1])
    };
    let _ = FONTS.set(Fonts {
        text: first(["Segoe UI Variable Text", "Segoe UI"]),
        heading: first(["Segoe UI Variable Display", "Segoe UI"]),
        icons: first(["Segoe Fluent Icons", "Segoe MDL2 Assets"]),
    });
}

fn fonts() -> &'static Fonts {
    FONTS.get_or_init(|| Fonts {
        text: "Segoe UI",
        heading: "Segoe UI",
        icons: "Segoe MDL2 Assets",
    })
}

/// The font that icons are letters of.
pub fn icon_font() -> &'static str {
    fonts().icons
}

/// Text in one of the few styles there are.
pub trait Typeset: Styled + Sized {
    /// What a page or a dialog is.
    fn title(self) -> Self {
        typeset(self, fonts().heading, (20.0, 28.0), FontWeight::SEMIBOLD)
    }
    /// What stands above some rows.
    fn heading(self) -> Self {
        typeset(self, fonts().text, (14.0, 20.0), FontWeight::SEMIBOLD)
    }
    /// Everything else.
    fn body(self) -> Self {
        typeset(self, fonts().text, (14.0, 20.0), FontWeight::NORMAL)
    }
    /// What explains something, below it.
    fn small(self) -> Self {
        typeset(self, fonts().text, (12.0, 16.0), FontWeight::NORMAL)
    }
    /// Digits that somebody types in on another PC.
    fn digits(self) -> Self {
        typeset(self, fonts().heading, (30.0, 36.0), FontWeight::SEMIBOLD)
    }
}

impl<T: Styled> Typeset for T {}

fn typeset<T: Styled>(
    of: T,
    family: &'static str,
    (size, line): (f32, f32),
    weight: FontWeight,
) -> T {
    of.font_family(family)
        .text_size(px(size))
        .line_height(px(line))
        .font_weight(weight)
}

fn shadow(color: Hsla, y: f32, blur: f32, spread: f32) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(0.0), px(y)),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset: false,
    }
}

/// Below what floats over the page: a dialog, a message. Nothing else has one.
pub fn floating() -> Vec<BoxShadow> {
    let black = Hsla::from(rgb(0));
    let strong = if LIGHT.load(Ordering::Relaxed) {
        0.18
    } else {
        0.36
    };
    vec![shadow(black.opacity(strong), 8.0, 24.0, 0.0)]
}

/// What has the keyboard, once somebody uses that. Every control has a border of one pixel
/// at least, so nothing moves.
pub fn focus_ring(style: StyleRefinement) -> StyleRefinement {
    let ink = color(Ink::Text);
    style
        .border_color(ink)
        .shadow(vec![shadow(ink, 0.0, 0.0, 1.0)])
}

/// For what changes its state: fast at first.
pub fn state_change(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Letters on the accent colour have to be readable, whatever the user has chosen: the
    /// default ones, yellow, and a dark red.
    #[test]
    fn what_is_written_on_the_accent_can_be_read() {
        for (accent, black) in [
            (0x4CC2FF, true),
            (0x005FB8, false),
            (0xFFD800, true),
            (0x7A0010, false),
        ] {
            choose(false, Some(accent));
            let wanted = if black { 0x000000FF } else { 0xFFFFFFFF };
            assert_eq!(hex(Ink::OnAccent), wanted, "{accent:06x}");
        }
        choose(false, None);
        assert_eq!(hex(Ink::Accent), 0x4CC2FFFF);
    }
}
