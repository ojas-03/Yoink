//! The small things that pages are made of: rows on cards, texts, dots, bars.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use gpui::{AnyElement, Div, ElementId, SharedString, Text, div, prelude::*};
use yoink_ui_model::Tone;

use super::icon::Icon;
use super::theme::{self, Ink, Typeset, color, space};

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

/// Rows on a card, with a line between each two.
pub fn card(rows: impl IntoIterator<Item = AnyElement>) -> Div {
    let rows = rows.into_iter().enumerate().map(|(n, row)| {
        div()
            .when(n > 0, |row| row.border_t_1().border_color(color(Ink::Line)))
            .child(row)
    });
    div()
        .flex()
        .flex_col()
        .rounded(space(theme::RADIUS_CARD))
        .border_1()
        .border_color(color(Ink::Line))
        .bg(color(Ink::Card))
        .children(rows)
}

/// One of them.
pub fn row() -> Div {
    line(theme::MD)
        .min_h(space(52.0))
        .px(space(theme::MD))
        .py(space(10.0))
}

/// A heading and the card below it.
pub fn section(title: impl Into<SharedString>, card: Div) -> Div {
    column(theme::SM).child(heading(title)).child(card)
}

/// What stands above some rows.
pub fn heading(title: impl Into<SharedString>) -> Div {
    div().heading().truncate().child(said(title))
}

/// Text that explains.
pub fn quiet(text: impl Into<SharedString>) -> Div {
    div().text_color(color(Ink::Quiet)).child(said(text))
}

/// The same, smaller.
pub fn small(text: impl Into<SharedString>) -> Div {
    quiet(text).small()
}

/// Why something did not work.
pub fn trouble(text: impl Into<SharedString>) -> Div {
    div().small().text_color(color(Ink::Bad)).child(said(text))
}

/// The colour of a tone.
fn tone_ink(tone: Tone) -> Ink {
    match tone {
        Tone::Good => Ink::Good,
        Tone::Busy => Ink::Accent,
        Tone::Warning => Ink::Warning,
        Tone::Quiet => Ink::Faint,
    }
}

/// How something stands, at a glance.
pub fn dot(tone: Tone) -> Div {
    div()
        .flex_none()
        .size(space(8.0))
        .rounded_full()
        .bg(color(tone_ink(tone)))
}

/// A combination of keys.
pub fn keys(text: impl Into<SharedString>) -> Div {
    small(text)
        .flex_none()
        .px(space(7.0))
        .py(space(1.0))
        .rounded(space(theme::RADIUS))
        .border_1()
        .border_color(color(Ink::Edge))
}

/// How far something is, from 0 to 1.
pub fn progress(part: f32) -> Div {
    let done = div()
        .h_full()
        .w(gpui::relative(part.clamp(0.0, 1.0)))
        .rounded_full()
        .bg(color(Ink::Accent));
    div()
        .h(space(3.0))
        .w_full()
        .rounded_full()
        .bg(color(Ink::Edge))
        .child(done)
}

/// A title over a line that says more, both cut off where the room ends.
pub fn two_lines(title: impl Into<SharedString>, below: impl Into<SharedString>) -> Div {
    column(0.0)
        .flex_1()
        .min_w_0()
        .child(div().truncate().child(said(title)))
        .child(small(below).truncate())
}

/// A setting: its name, and what it means below that. Both wrap.
pub fn setting(title: impl Into<SharedString>, about: impl Into<SharedString>) -> Div {
    column(0.0)
        .flex_1()
        .min_w_0()
        .child(div().child(said(title)))
        .child(small(about))
}

/// How much a [`bar`] matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    /// Good to know.
    Plain,
    Warning,
    Bad,
}

/// A bar over the page that says something, with room for a button at its end.
pub fn bar(weight: Weight, text: impl Into<SharedString>) -> Div {
    let (ground, icon, ink) = match weight {
        Weight::Plain => (Ink::Card, Icon::Info, Ink::Accent),
        Weight::Warning => (Ink::WarningGround, Icon::Warning, Ink::Warning),
        Weight::Bad => (Ink::BadGround, Icon::Error, Ink::Bad),
    };
    line(theme::MD)
        .min_h(space(48.0))
        .pl(space(theme::MD))
        .pr(space(theme::SM))
        .py(space(7.0))
        .rounded(space(theme::RADIUS_CARD))
        .border_1()
        .border_color(color(Ink::Line))
        .bg(color(ground))
        .child(icon.draw(16.0, ink))
        // Without the zero minimum a long text runs past the end instead of wrapping.
        .child(div().flex_1().min_w_0().child(said(text)))
}
