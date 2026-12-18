//! A modal dialog: a scrim over the whole parent with a centered card
//! holding a title, body content and a row of buttons.
//!
//! Keyboard: Escape ([`Cancel`]) runs `on_cancel`; Enter ([`Confirm`])
//! runs `on_confirm` unless a focused button or text input inside handles
//! it first; Tab / Shift+Tab cycle through the dialog's tab stops only.
//!
//! The modal holds no state. The owner keeps an `open` flag, renders the
//! modal as the LAST child of a full-size `relative()` container while
//! open, focuses the first field when opening (`window.focus(..)`) and
//! restores focus when closing.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ElementId, FocusHandle, IntoElement, RenderOnce, SharedString, Window, div,
    prelude::*,
};

use super::button::{Button, Handler};
use super::keys::{Cancel, Confirm, FocusNext, FocusPrev, MODAL_CONTEXT};
use super::theme::{self, color, color_alpha, space};

/// Upper bound on focus hops while searching for the next tab stop inside
/// the dialog. Far more than any screen has.
const MAX_TAB_HOPS: usize = 256;

/// A modal dialog. Build it in `render`, e.g.
/// `Modal::new("join", "Join a room", &self.modal_focus).child(input).button(ok).on_cancel(..)`.
#[derive(IntoElement)]
pub struct Modal {
    id: ElementId,
    title: SharedString,
    focus: FocusHandle,
    body: Vec<AnyElement>,
    buttons: Vec<AnyElement>,
    on_cancel: Option<Handler<()>>,
    on_confirm: Option<Handler<()>>,
}

impl Modal {
    /// A dialog titled `title`. `focus` is a plain (non tab stop) handle the
    /// owner keeps for the dialog's lifetime; it marks the dialog's extent
    /// for the Tab trap.
    pub fn new(
        id: impl Into<ElementId>,
        title: impl Into<SharedString>,
        focus: &FocusHandle,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            focus: focus.clone(),
            body: Vec::new(),
            buttons: Vec::new(),
            on_cancel: None,
            on_confirm: None,
        }
    }

    /// Appends body content (stacked vertically).
    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.body.push(child.into_any_element());
        self
    }

    /// Appends a button to the footer row (right-aligned, in order).
    pub fn button(mut self, button: Button) -> Self {
        self.buttons.push(button.into_any_element());
        self
    }

    /// Runs on Escape. Usually closes the dialog.
    pub fn on_cancel(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_cancel = Some(Rc::new(handler));
        self
    }

    /// Runs on Enter when no focused button or input inside handled it.
    pub fn on_confirm(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_confirm = Some(Rc::new(handler));
        self
    }
}

/// Moves focus to the next (or previous) tab stop inside `container`,
/// skipping stops outside it. GPUI's tab order spans the whole window and
/// tab groups do not confine it, so this walks the order until it lands
/// inside. If the container has no tab stops, focus goes to the container.
pub fn focus_within(container: &FocusHandle, forward: bool, window: &mut Window, cx: &mut App) {
    for _ in 0..MAX_TAB_HOPS {
        if forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
        if container.contains_focused(window, cx) && !container.is_focused(window) {
            return;
        }
    }
    window.focus(container, cx);
}

impl RenderOnce for Modal {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let next_focus = self.focus.clone();
        let prev_focus = self.focus.clone();
        let mut dialog = div()
            .id(self.id)
            .track_focus(&self.focus)
            .key_context(MODAL_CONTEXT)
            .on_action(move |_: &FocusNext, window, cx| focus_within(&next_focus, true, window, cx))
            .on_action(move |_: &FocusPrev, window, cx| {
                focus_within(&prev_focus, false, window, cx)
            });
        if let Some(handler) = self.on_cancel {
            dialog = dialog.on_action(move |_: &Cancel, window, cx| handler(&(), window, cx));
        }
        if let Some(handler) = self.on_confirm {
            dialog = dialog.on_action(move |_: &Confirm, window, cx| handler(&(), window, cx));
        }
        let dialog = dialog
            .flex()
            .flex_col()
            .gap(space(theme::SPACE_4))
            .w(space(theme::DIALOG_WIDTH))
            .p(space(theme::SPACE_6))
            .rounded(space(theme::RADIUS * 2.0))
            .border_1()
            .border_color(color(theme::BORDER))
            .bg(color(theme::SURFACE))
            .text_color(color(theme::TEXT))
            .child(div().text_lg().child(self.title))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(space(theme::SPACE_3))
                    .text_sm()
                    .children(self.body),
            )
            .when(!self.buttons.is_empty(), |dialog| {
                dialog.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(space(theme::SPACE_2))
                        .children(self.buttons),
                )
            });
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(color_alpha(theme::SCRIM))
            .occlude()
            .child(dialog)
    }
}
