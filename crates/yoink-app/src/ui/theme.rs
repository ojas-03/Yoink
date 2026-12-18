//! The dark palette, spacing scale and focus-ring style shared by every
//! kit component. Colors are `0xRRGGBB` (or `0xRRGGBBAA` for [`SCRIM`])
//! and are turned into GPUI colors with `gpui::rgb` / `gpui::rgba`.

use gpui::{Pixels, Rgba, StyleRefinement, Styled, px, rgb, rgba};

/// Window background.
pub const BG: u32 = 0x14161d;
/// Cards, inputs and dialogs.
pub const SURFACE: u32 = 0x1c1f28;
/// Hovered surfaces and secondary buttons.
pub const SURFACE_RAISED: u32 = 0x262a36;
/// Hairline borders around inputs, cards and secondary buttons.
pub const BORDER: u32 = 0x363c4c;
/// Body text.
pub const TEXT: u32 = 0xd8dee9;
/// Labels, hints and placeholders.
pub const TEXT_MUTED: u32 = 0x8b93a6;
/// Text on accent and danger buttons.
pub const TEXT_ON_ACCENT: u32 = 0xffffff;
/// Primary actions.
pub const ACCENT: u32 = 0x4c7bd9;
/// Primary actions under the pointer.
pub const ACCENT_HOVER: u32 = 0x5d8ae3;
/// Destructive actions.
pub const DANGER: u32 = 0xbf4b55;
/// Destructive actions under the pointer.
pub const DANGER_HOVER: u32 = 0xcc5b65;
/// Keyboard focus ring. High contrast against every surface above.
pub const FOCUS_RING: u32 = 0xf0c674;
/// Text selection highlight inside a text input.
pub const SELECTION: u32 = 0x4c7bd966;
/// Overlay behind a modal dialog (black at 55 % opacity).
pub const SCRIM: u32 = 0x0000008c;

/// 4 px: tight gaps inside a control.
pub const SPACE_1: f32 = 4.0;
/// 8 px: gaps between related controls.
pub const SPACE_2: f32 = 8.0;
/// 12 px: padding inside controls.
pub const SPACE_3: f32 = 12.0;
/// 16 px: padding inside cards and dialogs.
pub const SPACE_4: f32 = 16.0;
/// 24 px: gaps between sections.
pub const SPACE_6: f32 = 24.0;
/// Corner radius of buttons, inputs and dialogs.
pub const RADIUS: f32 = 6.0;
/// Height of a button or a single-line input.
pub const CONTROL_HEIGHT: f32 = 32.0;
/// Width of a modal dialog.
pub const DIALOG_WIDTH: f32 = 420.0;

/// Shorthand for `px(value)` on the constants above.
pub fn space(value: f32) -> Pixels {
    px(value)
}

/// Shorthand for `rgb(color)` on the constants above.
pub fn color(color: u32) -> Rgba {
    rgb(color)
}

/// Shorthand for `rgba(color)` for the alpha constants above.
pub fn color_alpha(color: u32) -> Rgba {
    rgba(color)
}

/// The focused style every focusable control applies: a 2 px border in
/// [`FOCUS_RING`]. Controls always reserve a 2 px border so focusing never
/// shifts the layout. Use with `.focus(theme::focus_ring)`.
pub fn focus_ring(style: StyleRefinement) -> StyleRefinement {
    style.border_color(rgb(FOCUS_RING))
}
