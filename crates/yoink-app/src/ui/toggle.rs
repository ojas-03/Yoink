//! An on/off switch with its label, and room for a text that explains it.
//!
//! The whole row is one tab stop and one click target, so the label is the
//! accessible name. Space ([`Activate`]), Enter ([`Confirm`]) and clicks flip
//! it. It holds no state: the owner passes the current value and stores the
//! new one from `on_toggle`.
//!
//! [`Activate`]: super::keys::Activate
//! [`Confirm`]: super::keys::Confirm

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt, App, ElementId, IntoElement, RenderOnce, Role, SharedString, Toggled,
    Window, div, prelude::*,
};

use super::button::{Handler, NOT_NOW, pressable};
use super::parts::row;
use super::theme::{self, Ink, Typeset, color, space};

/// The track and the thumb, and how far that is from the left when it is off.
const TRACK: (f32, f32) = (40.0, 20.0);
const THUMB: f32 = 12.0;
const AWAY: f32 = 4.0;
const FLIP: Duration = Duration::from_millis(120);

/// An on/off switch, as a row of a card: its label on the left, and on the right in words
/// and as a switch how it is. Build it in `render`, e.g.
/// `Toggle::new("pause", "Pause sharing", self.paused).on_toggle(cx.listener(|this, on: &bool, _, cx| ..))`.
#[derive(IntoElement)]
pub struct Toggle {
    id: ElementId,
    label: SharedString,
    text: Option<SharedString>,
    on: bool,
    disabled: bool,
    on_toggle: Option<Handler<bool>>,
}

impl Toggle {
    /// A switch showing `on`. `id` must be unique among siblings and stable.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, on: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            text: None,
            on,
            disabled: false,
            on_toggle: None,
        }
    }

    /// Below the label, `text` explains it.
    pub fn explained(mut self, text: impl Into<SharedString>) -> Self {
        self.text = Some(text.into());
        self
    }

    /// A disabled switch is dimmed, not a tab stop and ignores input.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Runs `handler` with the new value when the user flips it.
    pub fn on_toggle(mut self, handler: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Rc::new(handler));
        self
    }

    /// The switch itself. Its thumb only moves when it has just been flipped.
    fn switch(&self, window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
        let (on, (wide, high), thumb) = (self.on, TRACK, THUMB);
        let key = ElementId::from((self.id.clone(), "flips"));
        let seen = window.use_keyed_state(key, cx, |_, _| (on, 0usize));
        let flips = seen.update(cx, |(was, flips), _| {
            if std::mem::replace(was, on) != on {
                *flips += 1;
            }
            *flips
        });
        let far = wide - thumb - AWAY;
        let (from, to) = if on { (AWAY, far) } else { (far, AWAY) };
        let ink = if on { Ink::OnAccent } else { Ink::Quiet };
        // The border takes one pixel of the room inside.
        let place = |at: f32| space(at - 1.0);
        let knob = div()
            .absolute()
            .top(space((high - thumb) / 2.0 - 1.0))
            .left(place(to))
            .size(space(thumb))
            .rounded_full()
            .bg(color(ink));
        let knob = if flips == 0 {
            knob.into_any_element()
        } else {
            let slide = Animation::new(FLIP).with_easing(theme::state_change);
            let id = ElementId::from((self.id.clone(), if on { "to-on" } else { "to-off" }));
            knob.with_animation(id, slide, move |knob, t| {
                knob.left(place(from + (to - from) * t))
            })
            .into_any_element()
        };
        div()
            .relative()
            .flex_none()
            .w(space(wide))
            .h(space(high))
            .rounded_full()
            .border_1()
            .border_color(color(if on { Ink::Accent } else { Ink::Faint }))
            .when(on, |track| track.bg(color(Ink::Accent)))
            .child(knob)
    }
}

impl RenderOnce for Toggle {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let on = self.on;
        let switch = self.switch(window, cx);
        let words = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .child(self.label.clone())
            .children(
                self.text
                    .clone()
                    .map(|text| div().small().text_color(color(Ink::Quiet)).child(text)),
            );
        let state = div()
            .flex_none()
            .text_color(color(Ink::Quiet))
            .child(if on { "On" } else { "Off" });
        let base = row()
            .id(self.id.clone())
            .role(Role::Switch)
            .aria_label(self.label)
            .aria_toggled(Toggled::from(on))
            .when_some(self.text, |base, text| base.aria_description(text))
            .rounded(space(theme::RADIUS_CARD))
            .border_1()
            .border_color(gpui::transparent_black())
            .child(words)
            .child(state)
            .child(switch);
        if self.disabled {
            let base = base.aria_description(NOT_NOW);
            return base.opacity(0.4).cursor_default();
        }
        let flip = self.on_toggle.map(|handler| {
            let press: Handler<()> = Rc::new(move |_, window, cx| handler(&!on, window, cx));
            press
        });
        let base = base.hover(|style| style.bg(color(Ink::CardHover)));
        pressable(base, None, flip)
    }
}
