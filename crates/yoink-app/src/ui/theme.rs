//! The look that everything shares, after the owner's design: colours by their names there
//! (dark), corners, spaces, type and shadows. Sizes are pixels at 100 %.

use gpui::{BoxShadow, FontWeight, Hsla, Pixels, StyleRefinement, Styled, point, px, rgb, rgba};

pub const PRIMARY: u32 = 0x94AAFF;
pub const ON_PRIMARY: u32 = 0x00257B;
pub const PRIMARY_CONTAINER: u32 = 0x809BFF;
pub const ON_PRIMARY_CONTAINER: u32 = 0x001B60;
pub const SECONDARY: u32 = 0x5FFBD6;
pub const SECONDARY_CONTAINER: u32 = 0x006B58;
pub const ON_SECONDARY_CONTAINER: u32 = 0xDEFFF3;
pub const TERTIARY: u32 = 0xFF9066;
pub const ERROR: u32 = 0xFF6E84;
pub const ERROR_CONTAINER: u32 = 0xA70138;
pub const ON_ERROR_CONTAINER: u32 = 0xFFB2B9;
/// The ground of a page.
pub const SURFACE: u32 = 0x090E1B;
/// Cards lie on that, and what is in them on the next ones.
pub const SURFACE_LOW: u32 = 0x0E1321;
pub const SURFACE_CONTAINER: u32 = 0x141929;
pub const SURFACE_HIGH: u32 = 0x1A1F31;
pub const SURFACE_HIGHEST: u32 = 0x1F2538;
pub const SURFACE_BRIGHT: u32 = 0x252B40;
pub const ON_SURFACE: u32 = 0xE2E4F8;
/// Hints and whatever is less important.
pub const ON_SURFACE_VARIANT: u32 = 0xA7AABC;
pub const OUTLINE: u32 = 0x717586;
pub const OUTLINE_VARIANT: u32 = 0x434757;

/// How something stands.
pub const ONLINE: u32 = 0x00E5B0;
pub const SYNCING: u32 = 0x6789FF;
pub const WARNING: u32 = 0xFF8C5F;
pub const IDLE: u32 = 0x8C90A2;

/// Behind a dialog.
const SCRIM: u32 = 0x0509_12B8;

pub const RADIUS_SM: f32 = 6.0;
pub const RADIUS_MD: f32 = 12.0;
pub const RADIUS_LG: f32 = 16.0;
pub const RADIUS_XL: f32 = 20.0;
pub const RADIUS_2XL: f32 = 28.0;

pub const XS: f32 = 4.0;
pub const SM: f32 = 8.0;
pub const MD: f32 = 16.0;
pub const LG: f32 = 24.0;

const DISPLAY: &str = "Alata";
const SANS: &str = "Instrument Sans";
const MONO: &str = "Source Code Pro";

/// One of the colours above.
pub fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// The same with so much of it, from 0 to 1.
pub fn faded(hex: u32, part: f32) -> Hsla {
    color(hex).opacity(part)
}

pub fn scrim() -> Hsla {
    rgba(SCRIM).into()
}

/// The hairline around cards.
pub fn hairline() -> Hsla {
    faded(OUTLINE_VARIANT, 0.25)
}

pub fn space(size: f32) -> Pixels {
    px(size)
}

/// Text in one of the styles of the design. GPUI has no letter spacing.
pub trait Typeset: Styled + Sized {
    fn headline_lg(self) -> Self {
        typeset(self, DISPLAY, (28.0, 36.0), FontWeight::NORMAL)
    }
    fn headline_md(self) -> Self {
        typeset(self, DISPLAY, (22.0, 28.0), FontWeight::NORMAL)
    }
    fn title_lg(self) -> Self {
        typeset(self, SANS, (18.0, 24.0), FontWeight::SEMIBOLD)
    }
    fn title_md(self) -> Self {
        typeset(self, SANS, (16.0, 22.0), FontWeight::SEMIBOLD)
    }
    fn body_md(self) -> Self {
        typeset(self, SANS, (14.0, 20.0), FontWeight::NORMAL)
    }
    fn label_lg(self) -> Self {
        typeset(self, SANS, (14.0, 20.0), FontWeight::SEMIBOLD)
    }
    fn label_md(self) -> Self {
        typeset(self, SANS, (12.0, 16.0), FontWeight::SEMIBOLD)
    }
    fn label_sm(self) -> Self {
        typeset(self, SANS, (12.0, 16.0), FontWeight::MEDIUM)
    }
    fn mono_lg(self) -> Self {
        typeset(self, MONO, (24.0, 32.0), FontWeight::SEMIBOLD)
    }
    fn mono_sm(self) -> Self {
        typeset(self, MONO, (12.0, 16.0), FontWeight::MEDIUM)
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

/// Below a card.
pub fn card_shadow() -> Vec<BoxShadow> {
    vec![
        shadow(faded(0, 0.65), 20.0, 44.0, -12.0),
        shadow(faded(0, 0.4), 4.0, 16.0, -4.0),
    ]
}

/// Around the card of this PC.
pub fn active_shadow() -> Vec<BoxShadow> {
    vec![
        shadow(faded(0, 0.75), 24.0, 52.0, -12.0),
        shadow(faded(PRIMARY, 0.35), 0.0, 0.0, 1.0),
        shadow(faded(SYNCING, 0.32), 0.0, 32.0, -8.0),
    ]
}

/// Below something that floats, such as a message.
pub fn floating_shadow() -> Vec<BoxShadow> {
    vec![shadow(faded(0, 0.6), 8.0, 28.0, -4.0)]
}

/// Light around something in its own colour.
pub fn glow(hex: u32) -> Vec<BoxShadow> {
    vec![shadow(faded(hex, 0.65), 0.0, 12.0, 2.0)]
}

/// What has the keyboard, once somebody uses that. Every control has a border of one pixel
/// at least, so nothing moves.
pub fn focus_ring(style: StyleRefinement) -> StyleRefinement {
    style
        .border_color(color(TERTIARY))
        .shadow(vec![shadow(faded(TERTIARY, 0.6), 0.0, 0.0, 1.0)])
}

/// For what changes its state: fast at first.
pub fn state_change(t: f32) -> f32 {
    // cubic-bezier(.2, 0, 0, 1), near enough.
    1.0 - (1.0 - t).powi(3)
}
