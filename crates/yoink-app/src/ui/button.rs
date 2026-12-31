//! Buttons: a labelled one in several weights, and a round one with only an icon.
//!
//! Keyboard: a button is a tab stop; Enter ([`Confirm`]) and Space
//! ([`Activate`]) press it, exactly like a click. A disabled button is not
//! a tab stop and ignores the mouse and the keyboard.
//!
//! A button holds no state: the owner passes the handler and re-renders.

use std::rc::Rc;

use gpui::{
    AccessibleAction, App, Context, Div, ElementId, FocusHandle, IntoElement, Render, RenderOnce,
    Role, SharedString, Stateful, Window, div, prelude::*,
};

use super::assets::Icon;
use super::keys::{Activate, Confirm, PRESSABLE_CONTEXT};
use super::theme::{self, Typeset, color, faded, space};

/// A shared handler: buttons register it for the mouse, Enter and Space.
pub type Handler<T> = Rc<dyn Fn(&T, &mut Window, &mut App)>;

/// What a screen reader says of a button or a switch that cannot be used now.
pub const NOT_NOW: &str = "Not available right now";

/// How much a [`Button`] stands out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    /// The main action of a page, a card or a dialog.
    #[default]
    Primary,
    /// Any other action.
    Secondary,
    /// Something that is worth a second colour.
    Tonal,
    /// What cannot simply be undone, such as "Close room".
    Danger,
}

/// How large it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Size {
    #[default]
    Normal,
    Small,
    Tiny,
}

/// A push button. Build it in `render`, e.g.
/// `Button::new("join", "Join").on_press(cx.listener(|this, _, window, cx| ..))`.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<Icon>,
    variant: ButtonVariant,
    size: Size,
    fills: bool,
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
            icon: None,
            variant: ButtonVariant::Primary,
            size: Size::Normal,
            fills: false,
            disabled: false,
            dimmed: false,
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

    /// With smaller text, for a card at the side.
    pub fn small(mut self) -> Self {
        self.size = Size::Small;
        self
    }

    /// As low as the line it stands in.
    pub fn tiny(mut self) -> Self {
        self.size = Size::Tiny;
        self
    }

    /// As wide as there is room, shared with others like it.
    pub fn fills(mut self) -> Self {
        self.fills = true;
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
        .cursor_pointer()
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
            ButtonVariant::Primary => (theme::PRIMARY, theme::ON_PRIMARY),
            ButtonVariant::Secondary => (theme::SURFACE_HIGH, theme::ON_SURFACE),
            ButtonVariant::Tonal => (theme::SECONDARY_CONTAINER, theme::ON_SECONDARY_CONTAINER),
            ButtonVariant::Danger => (theme::ERROR_CONTAINER, theme::ON_ERROR_CONTAINER),
        };
        let secondary = self.variant == ButtonVariant::Secondary;
        let (high, wide, icon) = match self.size {
            Size::Normal if self.variant == ButtonVariant::Primary => (38.0, theme::LG, 16.0),
            Size::Normal => (38.0, theme::MD, 16.0),
            Size::Small => (34.0, theme::MD, 14.0),
            Size::Tiny => (26.0, 12.0, 14.0),
        };
        let base = div()
            .id(self.id)
            .role(Role::Button)
            .aria_label(self.label.clone())
            .flex()
            .items_center()
            .justify_center()
            .gap(space(theme::SM))
            .h(space(high))
            .px(space(wide))
            .rounded(space(theme::RADIUS_MD))
            .border_1()
            .border_color(color(if secondary {
                theme::OUTLINE_VARIANT
            } else {
                ground
            }))
            .bg(color(ground))
            .text_color(color(ink))
            .whitespace_nowrap();
        let base = match self.size {
            Size::Normal => base.label_lg(),
            Size::Small | Size::Tiny => base.label_md(),
        };
        let base = if self.fills {
            base.flex_1().min_w_0()
        } else {
            base.flex_none()
        };
        let base = base
            .children(self.icon.map(|drawn| drawn.draw(icon, ink)))
            .child(self.label);
        if self.disabled {
            // GPUI cannot say that in any other way.
            let base = base.aria_description(NOT_NOW);
            return base.opacity(0.45).cursor_not_allowed();
        }
        let base = base.when(self.dimmed, |base| base.opacity(0.45));
        let base = base.hover(move |style| {
            if secondary {
                style.bg(color(theme::SURFACE_HIGHEST))
            } else {
                style.bg(faded(ground, 0.9))
            }
        });
        pressable(base, self.focus.as_ref(), self.on_press)
    }
}

/// A round button with an icon. What it does is said when the mouse rests on it.
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: Icon,
    label: &'static str,
    side: f32,
    on_press: Option<Handler<()>>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: Icon, label: &'static str) -> Self {
        Self {
            id: id.into(),
            icon,
            label,
            side: 40.0,
            on_press: None,
        }
    }

    /// So wide and high.
    pub fn side(mut self, side: f32) -> Self {
        self.side = side;
        self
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
            .size(space(self.side))
            .rounded_full()
            .border_1()
            .border_color(gpui::transparent_black())
            .bg(color(theme::SURFACE_HIGHEST))
            .hover(|style| style.bg(color(theme::SURFACE_BRIGHT)))
            .tooltip(move |_, cx| cx.new(|_| Tip(label)).into())
            .child(self.icon.draw(self.side * 0.45, theme::ON_SURFACE));
        pressable(base, None, self.on_press)
    }
}

/// What the mouse finds out about something when it rests there.
struct Tip(&'static str);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .label_sm()
            .max_w(space(280.0))
            .px(space(10.0))
            .py(space(6.0))
            .rounded(space(theme::RADIUS_SM))
            .border_1()
            .border_color(theme::hairline())
            .bg(color(theme::SURFACE_BRIGHT))
            .text_color(color(theme::ON_SURFACE))
            .shadow(theme::floating_shadow())
            .child(self.0)
    }
}
