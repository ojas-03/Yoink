//! Buttons: a labelled one in several weights, and one with only an icon.
//!
//! Keyboard: a button is a tab stop; Enter ([`Confirm`]) and Space
//! ([`Activate`]) press it, exactly like a click. A disabled button is not
//! a tab stop and ignores the mouse and the keyboard.
//!
//! A button holds no state: the owner passes the handler and re-renders.

use std::rc::Rc;

use gpui::{
    AccessibleAction, AnyView, App, Context, Div, ElementId, FocusHandle, IntoElement, Render,
    RenderOnce, Role, SharedString, Stateful, Window, div, prelude::*,
};

use super::icon::Icon;
use super::keys::{Activate, Confirm, PRESSABLE_CONTEXT};
use super::theme::{self, Ink, Typeset, color, space};

/// A shared handler: buttons register it for the mouse, Enter and Space.
pub type Handler<T> = Rc<dyn Fn(&T, &mut Window, &mut App)>;

/// What a screen reader says of a button or a switch that cannot be used now.
pub const NOT_NOW: &str = "Not available right now";

/// How much a [`Button`] stands out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    /// Most of them.
    #[default]
    Standard,
    /// The one that somebody most likely wants, at most once in sight.
    Accent,
    /// Only its words, until the mouse is over it.
    Subtle,
    /// What cannot simply be undone.
    Danger,
}

/// A push button. Build it in `render`, e.g.
/// `Button::new("join", "Join").on_press(cx.listener(|this, _, window, cx| ..))`.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<Icon>,
    variant: ButtonVariant,
    disabled: bool,
    focus: Option<FocusHandle>,
    on_press: Option<Handler<()>>,
}

impl Button {
    /// A standard button. `id` must be unique among its siblings and stable
    /// across frames (GPUI keeps the button's focus state under it).
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            variant: ButtonVariant::Standard,
            disabled: false,
            focus: None,
            on_press: None,
        }
    }

    /// Sets how much it stands out.
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    /// An icon before the label.
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    /// A disabled button is dimmed, not a tab stop and ignores input.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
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

/// Makes `base` something to press, by mouse, keyboard and screen reader.
pub fn pressable(
    base: Stateful<Div>,
    focus: Option<&FocusHandle>,
    on_press: Option<Handler<()>>,
) -> Stateful<Div> {
    let base = match focus {
        Some(handle) => base.track_focus(&handle.clone().tab_stop(true)),
        None => base.tab_index(0),
    };
    let base = base
        .key_context(PRESSABLE_CONTEXT)
        .cursor_default()
        .focus_visible(theme::focus_ring);
    let Some(handler) = on_press else {
        return base;
    };
    let (on_confirm, on_activate) = (Rc::clone(&handler), Rc::clone(&handler));
    // GPUI would click where it is on the page. That may be out of sight, below
    // something else.
    let on_asked = Rc::clone(&handler);
    base.on_click(move |_, window, cx| handler(&(), window, cx))
        .on_action(move |_: &Confirm, window, cx| on_confirm(&(), window, cx))
        .on_action(move |_: &Activate, window, cx| on_activate(&(), window, cx))
        .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
            on_asked(&(), window, cx);
        })
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let (ground, ink) = match self.variant {
            ButtonVariant::Standard => (color(Ink::Control), Ink::Text),
            ButtonVariant::Accent => (color(Ink::Accent), Ink::OnAccent),
            ButtonVariant::Subtle => (gpui::transparent_black(), Ink::Text),
            ButtonVariant::Danger => (color(Ink::Control), Ink::Bad),
        };
        let edge = match self.variant {
            ButtonVariant::Standard | ButtonVariant::Danger => color(Ink::Edge),
            ButtonVariant::Accent | ButtonVariant::Subtle => ground,
        };
        let base = div()
            .id(self.id)
            .role(Role::Button)
            .aria_label(self.label.clone())
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap(space(theme::SM))
            .h(space(32.0))
            .px(space(11.0))
            .rounded(space(theme::RADIUS))
            .border_1()
            .border_color(edge)
            .bg(ground)
            .text_color(color(ink))
            .body()
            .whitespace_nowrap()
            .children(self.icon.map(|icon| icon.draw(16.0, ink)))
            .child(self.label);
        if self.disabled {
            // GPUI cannot say that in any other way.
            let base = base.aria_description(NOT_NOW);
            return base.opacity(0.4).cursor_default();
        }
        let below = if self.variant == ButtonVariant::Accent {
            ground.opacity(0.9)
        } else {
            color(Ink::ControlHover)
        };
        let base = base.hover(move |style| style.bg(below));
        pressable(base, self.focus.as_ref(), self.on_press)
    }
}

/// A square button with an icon. What it does is said when the mouse rests on it.
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: Icon,
    label: &'static str,
    on_press: Option<Handler<()>>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: Icon, label: &'static str) -> Self {
        Self {
            id: id.into(),
            icon,
            label,
            on_press: None,
        }
    }

    /// See [`Button::on_press`].
    pub fn on_press(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_press = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let label = self.label;
        let base = div()
            .id(self.id)
            .role(Role::Button)
            .aria_label(label)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(space(32.0))
            .rounded(space(theme::RADIUS))
            .border_1()
            .border_color(gpui::transparent_black())
            .hover(|style| style.bg(color(Ink::ControlHover)))
            .tooltip(move |_, cx| tip(label.into(), cx))
            .child(self.icon.draw(14.0, Ink::Text));
        pressable(base, None, self.on_press)
    }
}

/// What the mouse finds out about something when it rests there.
pub fn tip(text: SharedString, cx: &mut App) -> AnyView {
    cx.new(|_| Tip(text)).into()
}

struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .small()
            .max_w(space(320.0))
            .px(space(9.0))
            .py(space(6.0))
            .rounded(space(theme::RADIUS))
            .border_1()
            .border_color(color(Ink::Edge))
            .bg(color(Ink::Card))
            .text_color(color(Ink::Text))
            .shadow(theme::floating())
            .child(self.0.clone())
    }
}
