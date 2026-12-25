//! A keyboard-accessible push button.
//!
//! The button is a tab stop (unless disabled), shows the theme focus ring
//! when focused, and is pressed by a click, Enter ([`Confirm`]) or Space
//! ([`Activate`]). Handling those actions on the button itself means Enter
//! on a focused button never falls through to an enclosing modal.

use std::rc::Rc;

use gpui::{
    App, ElementId, FocusHandle, IntoElement, RenderOnce, SharedString, Window, div, prelude::*,
};

use super::keys::{Activate, Confirm, PRESSABLE_CONTEXT};
use super::theme::{self, color, space};

/// Callback run when a button is pressed or a toggle flipped.
pub(crate) type Handler<T> = Rc<dyn Fn(&T, &mut Window, &mut App)>;

/// The visual weight of a [`Button`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    /// The main action of a screen or dialog (filled accent).
    #[default]
    Primary,
    /// Any other action (outlined).
    Secondary,
    /// A destructive action such as "Leave room" or "Forget device".
    Danger,
}

/// A push button. Build it in `render`, e.g.
/// `Button::new("join", "Join").on_press(cx.listener(|this, _, window, cx| ..))`.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    variant: ButtonVariant,
    disabled: bool,
    dimmed: bool,
    focus: Option<FocusHandle>,
    on_press: Option<Handler<()>>,
}

impl Button {
    /// A primary button. `id` must be unique among its siblings and stable
    /// across frames (GPUI keeps the button's focus state under it).
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            variant: ButtonVariant::Primary,
            disabled: false,
            dimmed: false,
            focus: None,
            on_press: None,
        }
    }

    /// Sets the visual variant.
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    /// A disabled button is dimmed, not a tab stop and ignores input.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A dimmed button looks disabled but can be pressed, to say why it
    /// cannot do its job right now.
    pub fn dimmed(mut self, dimmed: bool) -> Self {
        self.dimmed = dimmed;
        self
    }

    /// Uses `handle` as the button's focus handle so the owner can focus it
    /// with `window.focus(..)` (e.g. to restore focus after a modal). The
    /// button makes it a tab stop. Without this GPUI manages a handle keyed
    /// by the button id.
    pub fn track_focus(mut self, handle: &FocusHandle) -> Self {
        self.focus = Some(handle.clone());
        self
    }

    /// Runs `handler` on click, Enter or Space. Use `cx.listener(|this, _: &(), window, cx| ..)`.
    pub fn on_press(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_press = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let (bg, hover_bg, fg, border) = match self.variant {
            ButtonVariant::Primary => (
                theme::ACCENT,
                theme::ACCENT_HOVER,
                theme::TEXT_ON_ACCENT,
                theme::ACCENT,
            ),
            ButtonVariant::Secondary => (
                theme::SURFACE,
                theme::SURFACE_RAISED,
                theme::TEXT,
                theme::BORDER,
            ),
            ButtonVariant::Danger => (
                theme::DANGER,
                theme::DANGER_HOVER,
                theme::TEXT_ON_ACCENT,
                theme::DANGER,
            ),
        };
        let base = div()
            .id(self.id)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .h(space(theme::CONTROL_HEIGHT))
            .px(space(theme::SPACE_4))
            .rounded(space(theme::RADIUS))
            .border_2()
            .border_color(color(border))
            .bg(color(bg))
            .text_color(color(fg))
            .text_sm()
            .child(self.label);
        if self.disabled {
            return base.opacity(0.45).cursor_not_allowed();
        }
        let base = base.when(self.dimmed, |base| base.opacity(0.45));
        let base = match &self.focus {
            Some(handle) => base.track_focus(&handle.clone().tab_stop(true)),
            None => base.tab_index(0),
        };
        let base = base
            .key_context(PRESSABLE_CONTEXT)
            .cursor_pointer()
            .hover(move |style| style.bg(color(hover_bg)))
            .focus(theme::focus_ring);
        match self.on_press {
            Some(handler) => {
                let on_confirm = Rc::clone(&handler);
                let on_activate = Rc::clone(&handler);
                base.on_click(move |_, window, cx| handler(&(), window, cx))
                    .on_action(move |_: &Confirm, window, cx| on_confirm(&(), window, cx))
                    .on_action(move |_: &Activate, window, cx| on_activate(&(), window, cx))
            }
            None => base,
        }
    }
}
