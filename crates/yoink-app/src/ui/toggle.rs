//! An on/off switch with its label next to it.
//!
//! The whole row (switch + label) is one tab stop and one click target, so
//! the label is the accessible name. Space ([`Activate`]), Enter
//! ([`Confirm`]) and clicks flip it. The toggle holds no state: the owner
//! passes the current value and stores the new one from `on_toggle`.

use std::rc::Rc;

use gpui::{
    App, ElementId, FocusHandle, IntoElement, RenderOnce, SharedString, Window, div, prelude::*,
};

use super::button::Handler;
use super::keys::{Activate, Confirm, PRESSABLE_CONTEXT};
use super::theme::{self, color, space};

/// Width of the switch track.
const TRACK_WIDTH: f32 = 36.0;
/// Height of the switch track.
const TRACK_HEIGHT: f32 = 20.0;
/// Diameter of the knob.
const KNOB: f32 = 14.0;

/// An on/off switch. Build it in `render`, e.g.
/// `Toggle::new("pause", "Pause sharing", self.paused).on_toggle(cx.listener(|this, on: &bool, _, cx| ..))`.
#[derive(IntoElement)]
pub struct Toggle {
    id: ElementId,
    label: SharedString,
    on: bool,
    disabled: bool,
    focus: Option<FocusHandle>,
    on_toggle: Option<Handler<bool>>,
}

impl Toggle {
    /// A toggle showing `on`. `id` must be unique among siblings and stable.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, on: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            on,
            disabled: false,
            focus: None,
            on_toggle: None,
        }
    }

    /// A disabled toggle is dimmed, not a tab stop and ignores input.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Uses `handle` as the focus handle (see `Button::track_focus`).
    pub fn track_focus(mut self, handle: &FocusHandle) -> Self {
        self.focus = Some(handle.clone());
        self
    }

    /// Runs `handler` with the new value when the user flips the toggle.
    pub fn on_toggle(mut self, handler: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for Toggle {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let on = self.on;
        let track = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .w(space(TRACK_WIDTH))
            .h(space(TRACK_HEIGHT))
            .px(space((TRACK_HEIGHT - KNOB) / 2.0 - 1.0))
            .rounded_full()
            .border_1()
            .border_color(color(if on { theme::ACCENT } else { theme::BORDER }))
            .bg(color(if on {
                theme::ACCENT
            } else {
                theme::SURFACE_RAISED
            }))
            .when(on, |track| track.justify_end())
            .child(div().size(space(KNOB)).rounded_full().bg(color(if on {
                theme::TEXT_ON_ACCENT
            } else {
                theme::TEXT_MUTED
            })));
        let state = if on { "On" } else { "Off" };
        let row = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(space(theme::SPACE_2))
            .px(space(theme::SPACE_2))
            .py(space(theme::SPACE_1))
            .rounded(space(theme::RADIUS))
            .border_2()
            .border_color(gpui::transparent_black())
            .text_sm()
            .text_color(color(theme::TEXT))
            .child(track)
            .child(self.label)
            .child(div().text_color(color(theme::TEXT_MUTED)).child(state));
        if self.disabled {
            return row.opacity(0.45).cursor_not_allowed();
        }
        let row = match &self.focus {
            Some(handle) => row.track_focus(&handle.clone().tab_stop(true)),
            None => row.tab_index(0),
        };
        let row = row
            .key_context(PRESSABLE_CONTEXT)
            .cursor_pointer()
            .hover(|style| style.bg(color(theme::SURFACE)))
            .focus(theme::focus_ring);
        match self.on_toggle {
            Some(handler) => {
                let on_confirm = Rc::clone(&handler);
                let on_activate = Rc::clone(&handler);
                row.on_click(move |_, window, cx| handler(&!on, window, cx))
                    .on_action(move |_: &Confirm, window, cx| on_confirm(&!on, window, cx))
                    .on_action(move |_: &Activate, window, cx| on_activate(&!on, window, cx))
            }
            None => row,
        }
    }
}
