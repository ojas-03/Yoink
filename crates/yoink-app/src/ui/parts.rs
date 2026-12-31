//! The small things that pages are made of: cards, chips, dots, hints.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use gpui::{Div, ElementId, SharedString, Text, div, prelude::*};
use yoink_ui_model::Tone;

use super::assets::Icon;
use super::theme::{self, Typeset, color, faded, space};

/// Text that a screen reader finds too. The same words twice in one place are read once.
pub fn said(text: impl Into<SharedString>) -> Text {
    let text = text.into();
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    Text::new(ElementId::Integer(hasher.finish()), text)
}

/// A column with this much room between its parts.
pub fn column(gap: f32) -> Div {
    div().flex().flex_col().gap(space(gap))
}

/// A line of things, with this much room between them.
pub fn line(gap: f32) -> Div {
    div().flex().items_center().gap(space(gap))
}

/// A line with one thing at each end.
pub fn apart(gap: f32) -> Div {
    line(gap).justify_between()
}

/// A card on the page.
pub fn card() -> Div {
    column(theme::MD)
        .p(space(theme::LG))
        .rounded(space(theme::RADIUS_XL))
        .border_1()
        .border_color(theme::hairline())
        .bg(color(theme::SURFACE_CONTAINER))
        .shadow(theme::card_shadow())
}

/// What stands at the top of a card: an icon in this colour, and its name.
pub fn heading(icon: Icon, hex: u32, title: impl Into<SharedString>) -> Div {
    line(theme::SM).min_w_0().child(icon.draw(18.0, hex)).child(
        div()
            .title_lg()
            .min_w_0()
            .truncate()
            .text_color(color(theme::ON_SURFACE))
            .child(said(title)),
    )
}

/// A box in a card.
pub fn inset() -> Div {
    div()
        .p(space(theme::MD))
        .rounded(space(theme::RADIUS_LG))
        .bg(color(theme::SURFACE_HIGH))
}

/// Text that explains.
pub fn hint(text: impl Into<SharedString>) -> Div {
    div()
        .body_md()
        .text_color(color(theme::ON_SURFACE_VARIANT))
        .child(said(text))
}

/// The same, smaller.
pub fn note(text: impl Into<SharedString>) -> Div {
    div()
        .label_sm()
        .text_color(color(theme::ON_SURFACE_VARIANT))
        .child(said(text))
}

/// An id, an address or something else to be read letter by letter.
pub fn code(text: impl Into<SharedString>) -> Div {
    div()
        .mono_sm()
        .flex_none()
        .text_color(color(theme::ON_SURFACE_VARIANT))
        .child(said(text))
}

/// Why something did not work, below it.
pub fn trouble(text: impl Into<SharedString>) -> Div {
    div()
        .label_sm()
        .text_color(color(theme::ERROR))
        .child(said(text))
}

/// The line between two things in a card.
pub fn divider() -> Div {
    div()
        .h(space(1.0))
        .flex_none()
        .bg(faded(theme::OUTLINE_VARIANT, 0.35))
}

/// The colour of a tone.
pub fn tone_color(tone: Tone) -> u32 {
    match tone {
        Tone::Good => theme::ONLINE,
        Tone::Busy => theme::SYNCING,
        Tone::Warning => theme::WARNING,
        Tone::Quiet => theme::IDLE,
    }
}

/// A light that shows how something stands. Only what is going on glows.
pub fn dot(size: f32, tone: Tone) -> Div {
    let hex = tone_color(tone);
    let dot = div()
        .flex_none()
        .size(space(size))
        .rounded_full()
        .bg(color(hex));
    dot.when(tone != Tone::Quiet, |dot| dot.shadow(theme::glow(hex)))
}

/// A label on a ground of its own colour.
pub fn chip(ground: u32, ink: u32) -> Div {
    line(theme::XS)
        .label_md()
        .flex_none()
        .px(space(theme::SM))
        .py(space(theme::XS))
        .rounded_full()
        .bg(color(ground))
        .text_color(color(ink))
}

/// The ground and the ink of a chip that says how something stands.
pub fn tone_chip(tone: Tone) -> Div {
    match tone {
        Tone::Good => chip(theme::SECONDARY_CONTAINER, theme::ON_SECONDARY_CONTAINER),
        Tone::Busy => chip(theme::PRIMARY_CONTAINER, theme::ON_PRIMARY_CONTAINER),
        Tone::Warning => chip(theme::SURFACE_HIGHEST, theme::WARNING),
        Tone::Quiet => chip(theme::SURFACE_HIGHEST, theme::ON_SURFACE_VARIANT),
    }
}

/// A combination of keys.
pub fn keys(text: impl Into<SharedString>) -> Div {
    code(text)
        .px(space(theme::SM))
        .py(space(theme::XS))
        .rounded(space(theme::RADIUS_SM))
        .bg(color(theme::SURFACE_HIGHEST))
}

/// How far something is, from 0 to 1.
pub fn progress(part: f32) -> Div {
    let done = div()
        .h_full()
        .w(gpui::relative(part.clamp(0.0, 1.0)))
        .rounded_full()
        .bg(color(theme::PRIMARY));
    div()
        .h(space(4.0))
        .w_full()
        .rounded_full()
        .bg(color(theme::SURFACE_HIGHEST))
        .child(done)
}

/// A title over a line that says more, both cut off where the room ends.
pub fn two_lines(title: impl Into<SharedString>, below: impl Into<SharedString>) -> Div {
    let title = div()
        .label_md()
        .truncate()
        .text_color(color(theme::ON_SURFACE))
        .child(said(title));
    column(2.0)
        .flex_1()
        .min_w_0()
        .child(title)
        .child(note(below).truncate())
}
