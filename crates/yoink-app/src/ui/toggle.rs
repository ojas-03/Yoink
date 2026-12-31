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
    Animation, AnimationExt, AnyElement, App, ElementId, IntoElement, RenderOnce, Role,
    SharedString, Toggled, Window, div, prelude::*,
};

use super::button::{Handler, NOT_NOW, pressable};
use super::theme::{self, Typeset, color, space};

/// The track and the thumb, and how far that is from the left when it is off.
const TRACK: (f32, f32) = (48.0, 28.0);
const THUMB: f32 = 20.0;
const SMALL_TRACK: (f32, f32) = (44.0, 24.0);
const SMALL_THUMB: f32 = 16.0;
const AWAY: f32 = 4.0;
const FLIP: Duration = Duration::from_millis(120);

/// How the label looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Label {
    /// One of several in a card.
    #[default]
    Plain,
    /// The title of a setting.
    Title,
    /// In a bar.
    Strong,
    /// In the header.
    Quiet,
}

/// An on/off switch. Build it in `render`, e.g.
/// `Toggle::new("pause", "Pause sharing", self.paused).on_toggle(cx.listener(|this, on: &bool, _, cx| ..))`.
#[derive(IntoElement)]
pub struct Toggle {
    id: ElementId,
    label: SharedString,
    text: Option<SharedString>,
    look: Label,
    /// The switch comes before the label, with this between them and what follows.
    first: bool,
    after: Option<AnyElement>,
    small: bool,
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
            look: Label::Plain,
            first: false,
            after: None,
            small: false,
            on,
            disabled: false,
            on_toggle: None,
        }
    }

    /// The label is the title of a setting, and `text` explains that.
    pub fn explained(mut self, text: impl Into<SharedString>) -> Self {
        (self.look, self.text) = (Label::Title, Some(text.into()));
        self
    }

    /// In a bar: the switch, the label, and then `after`.
    pub fn leading(mut self, after: impl IntoElement) -> Self {
        (self.look, self.first) = (Label::Strong, true);
        self.after = Some(after.into_any_element());
        self
    }

    /// With a quiet label close to it, for the header.
    pub fn quiet(mut self) -> Self {
        self.look = Label::Quiet;
        self
    }

    /// A smaller switch.
    pub fn small(mut self) -> Self {
        self.small = true;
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
        let on = self.on;
        let ((wide, high), thumb) = if self.small {
            (SMALL_TRACK, SMALL_THUMB)
        } else {
            (TRACK, THUMB)
        };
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
        let ink = if on {
            theme::ON_PRIMARY
        } else {
            theme::ON_SURFACE_VARIANT
        };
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
            .border_color(color(if on { theme::PRIMARY } else { theme::OUTLINE }))
            .bg(color(if on {
                theme::PRIMARY
            } else {
                theme::SURFACE_HIGHEST
            }))
            .child(knob)
    }
}

impl RenderOnce for Toggle {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (on, look, first) = (self.on, self.look, self.first);
        let switch = self.switch(window, cx);
        let label = div().text_color(color(match look {
            Label::Quiet => theme::ON_SURFACE_VARIANT,
            _ => theme::ON_SURFACE,
        }));
        let label = match look {
            Label::Plain => label.body_md(),
            Label::Title => label.title_md(),
            Label::Strong => label.label_lg(),
            Label::Quiet => label.label_md(),
        };
        let about = self.text.clone();
        let base = div()
            .id(self.id.clone())
            .role(Role::Switch)
            .aria_label(self.label.clone())
            .aria_toggled(Toggled::from(on))
            .when_some(about, |base, about| base.aria_description(about));
        let label = label.child(self.label);
        let explained = self.text.is_some();
        let words = div()
            .flex()
            .flex_col()
            .gap(space(theme::XS))
            .min_w_0()
            .child(label)
            .children(self.text.map(|text| {
                div()
                    .body_md()
                    .text_color(color(theme::ON_SURFACE_VARIANT))
                    .child(text)
            }));
        let words = if first || look == Label::Quiet {
            words.flex_none()
        } else {
            words.flex_1()
        };
        let base = base
            .flex()
            .gap(space(match look {
                Label::Quiet => theme::SM,
                _ => theme::MD,
            }))
            .rounded(space(theme::RADIUS_MD))
            .border_1()
            .border_color(gpui::transparent_black());
        let base = if explained {
            base.items_start()
        } else {
            base.items_center()
        };
        let base = if first {
            let after = self.after.take();
            base.child(switch).child(words).children(after)
        } else {
            base.child(words).child(switch)
        };
        if self.disabled {
            let base = base.aria_description(NOT_NOW);
            return base.opacity(0.45).cursor_not_allowed();
        }
        let flip = self.on_toggle.map(|handler| {
            let press: Handler<()> = Rc::new(move |_, window, cx| handler(&!on, window, cx));
            press
        });
        pressable(base, None, flip)
    }
}
