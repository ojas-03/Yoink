//! A developer gallery showing every kit component, shown instead of the
//! normal content when the app starts with `YOINK_UI_GALLERY=1`. It is a
//! manual test bed for focus, keyboard handling and styling; it never
//! shows user data.

use gpui::{
    Context, Entity, FocusHandle, IntoElement, SharedString, Subscription, Window, div, prelude::*,
};

use super::theme::{self, color, space};
use super::{Button, ButtonVariant, CharFilter, Modal, TextInput, TextInputEvent, Toggle};

/// Environment variable that turns the gallery on.
pub const GALLERY_ENV: &str = "YOINK_UI_GALLERY";

/// Whether the gallery was requested for this run.
pub fn requested() -> bool {
    std::env::var_os(GALLERY_ENV).is_some_and(|value| value == "1")
}

/// The gallery view.
pub struct Gallery {
    name: Entity<TextInput>,
    code: Entity<TextInput>,
    address: Entity<TextInput>,
    sharing: bool,
    modal_open: bool,
    modal_focus: FocusHandle,
    open_button_focus: FocusHandle,
    sharing_focus: FocusHandle,
    status: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl Gallery {
    /// Builds the gallery with its three demo inputs.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| TextInput::new(cx, "Device name", 32, CharFilter::Any));
        let code = cx.new(|cx| TextInput::new(cx, "6-digit code", 6, CharFilter::Digits));
        let address = cx.new(|cx| TextInput::new(cx, "192.168.1.20", 15, CharFilter::AsciiGraphic));
        let subscriptions = vec![
            cx.subscribe(&name, |this, input, event: &TextInputEvent, cx| {
                // Character counts only: the gallery never echoes input.
                let count = input.read(cx).text().chars().count();
                this.status = format!("Name: {event:?} ({count} chars)").into();
                cx.notify();
            }),
            cx.subscribe(&code, |this, input, event: &TextInputEvent, cx| {
                let count = input.read(cx).text().chars().count();
                this.status = format!("Code: {event:?} ({count} digits)").into();
                cx.notify();
            }),
            cx.subscribe_in(
                &address,
                window,
                |this, _, event: &TextInputEvent, window, cx| {
                    if *event == TextInputEvent::Submitted {
                        this.close_modal("Modal: submitted with Enter", window, cx);
                    }
                },
            ),
        ];
        Self {
            name,
            code,
            address,
            sharing: true,
            modal_open: false,
            modal_focus: cx.focus_handle(),
            open_button_focus: cx.focus_handle(),
            sharing_focus: cx.focus_handle(),
            status: "Tab through the controls; Enter or Space presses.".into(),
            _subscriptions: subscriptions,
        }
    }

    fn open_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal_open = true;
        self.address.update(cx, |input, cx| input.set_text("", cx));
        window.focus(&self.address.read(cx).focus_handle(), cx);
        self.status = "Modal: open".into();
        cx.notify();
    }

    fn close_modal(&mut self, status: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.modal_open = false;
        window.focus(&self.open_button_focus, cx);
        self.status = status.into();
        cx.notify();
    }
}

/// A caption above a control.
fn field(label: &'static str, control: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(space(theme::SPACE_1))
        .w(space(320.0))
        .child(
            div()
                .text_sm()
                .text_color(color(theme::TEXT_MUTED))
                .child(label),
        )
        .child(control)
}

impl Render for Gallery {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .gap(space(theme::SPACE_6))
            .p(space(theme::SPACE_6))
            .bg(color(theme::BG))
            .text_color(color(theme::TEXT))
            .child(div().text_lg().child("UI kit gallery"))
            .child(
                div()
                    .flex()
                    .gap(space(theme::SPACE_2))
                    .child(Button::new("primary", "Primary").on_press(cx.listener(
                        |this, _: &(), _, cx| {
                            this.status = "Pressed: Primary".into();
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new("secondary", "Secondary")
                            .variant(ButtonVariant::Secondary)
                            .on_press(cx.listener(|this, _: &(), _, cx| {
                                this.status = "Pressed: Secondary".into();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("danger", "Danger")
                            .variant(ButtonVariant::Danger)
                            .on_press(cx.listener(|this, _: &(), _, cx| {
                                this.status = "Pressed: Danger".into();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("disabled", "Disabled")
                            .variant(ButtonVariant::Secondary)
                            .disabled(true),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(space(theme::SPACE_2))
                    .child(
                        Toggle::new("sharing", "Share clipboard", self.sharing)
                            .track_focus(&self.sharing_focus)
                            .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                                this.sharing = *on;
                                this.status =
                                    format!("Toggle: {}", if *on { "on" } else { "off" }).into();
                                cx.notify();
                            })),
                    )
                    .child(Toggle::new("locked", "Locked setting", false).disabled(true)),
            )
            .child(field("Name (any text, max 32)", self.name.clone()))
            .child(field("Pairing code (digits, max 6)", self.code.clone()))
            .child(
                div().flex().child(
                    Button::new("open-modal", "Open modal")
                        .variant(ButtonVariant::Secondary)
                        .track_focus(&self.open_button_focus)
                        .on_press(
                            cx.listener(|this, _: &(), window, cx| this.open_modal(window, cx)),
                        ),
                ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(color(theme::TEXT_MUTED))
                    .child(self.status.clone()),
            )
            .when(self.modal_open, |root| {
                root.child(
                    Modal::new("demo-modal", "Connect by address", &self.modal_focus)
                        .child(
                            div()
                                .text_color(color(theme::TEXT_MUTED))
                                .child("Type an IP address. Escape cancels, Tab stays inside."),
                        )
                        .child(self.address.clone())
                        .button(
                            Button::new("modal-cancel", "Cancel")
                                .variant(ButtonVariant::Secondary)
                                .on_press(cx.listener(|this, _: &(), window, cx| {
                                    this.close_modal("Modal: cancelled", window, cx)
                                })),
                        )
                        .button(Button::new("modal-ok", "Connect").on_press(cx.listener(
                            |this, _: &(), window, cx| {
                                this.close_modal("Modal: confirmed", window, cx)
                            },
                        )))
                        .on_cancel(cx.listener(|this, _: &(), window, cx| {
                            this.close_modal("Modal: cancelled with Escape", window, cx)
                        }))
                        .on_confirm(cx.listener(|this, _: &(), window, cx| {
                            this.close_modal("Modal: confirmed with Enter", window, cx)
                        })),
                )
            })
    }
}
