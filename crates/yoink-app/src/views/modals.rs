//! The dialogs, chosen by `yoink_ui_model::active_modal_from_snapshot`: the pairing-code
//! prompt, letting another PC in and the identity reset prompt; the question whether to quit
//! in the middle of a copy; and the list of windows for another PC. Each is rendered as the
//! last child of the full-size root so it covers the page.
//!
//! Keyboard: Tab stays inside the dialog. Escape cancels the code prompt and refuses the
//! other PC. Enter presses the focused button, submits the code field, or (code prompt only)
//! submits the code from anywhere else in the dialog. The question whether to let a PC in
//! opens with "Don't allow" focused so a stray Enter never lets anyone in, and the quit
//! dialog with "Don't quit".

use gpui::{AnyElement, Context, IntoElement, ObjectFit, div, img, prelude::*};
use yoink_core::Command;
use yoink_ui_model::{ActiveModal, JOIN_CONSENT_WARNING};

use crate::app::YoinkView;
use crate::state::lockout_text;
use crate::ui::parts::{column, line, quiet, row, said, small, trouble};
use crate::ui::theme::{self, Ink, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Modal};

/// The list of windows is not higher than this. More of them scroll.
const CHOICES_HIGH: f32 = 340.0;

impl YoinkView {
    /// Renders `modal`; `locked` is whether a pairing lockout is counting down.
    pub(crate) fn render_modal(
        &mut self,
        modal: ActiveModal,
        locked: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match modal {
            ActiveModal::EnterPairingCode {
                target_label,
                error,
                ..
            } => {
                let message = if locked {
                    Some(lockout_text(self.lockout_seconds_left()))
                } else {
                    // A typing mistake first, then the engine's verdict.
                    self.code_error.clone().or(error)
                };
                let where_it_is = format!(
                    "{target_label} shows 6 digits under “Add a PC”. They are needed only this once."
                );
                Modal::new("pairing-code", "Type its code", &self.modal_focus)
                    .child(quiet(where_it_is))
                    .when(!locked, |modal| modal.child(self.code_input.clone()))
                    .when_some(message, |modal, message| modal.child(trouble(message)))
                    .child(small(JOIN_CONSENT_WARNING))
                    .button(
                        Button::new("code-cancel", "Cancel")
                            .on_press(cx.listener(|this, _: &(), _, cx| this.cancel_code(cx))),
                    )
                    .button(
                        Button::new("code-connect", "Connect")
                            .variant(ButtonVariant::Accent)
                            .disabled(locked)
                            .on_press(cx.listener(|this, _: &(), _, cx| this.submit_code(cx))),
                    )
                    .on_cancel(cx.listener(|this, _: &(), _, cx| this.cancel_code(cx)))
                    .on_confirm(cx.listener(|this, _: &(), _, cx| this.submit_code(cx)))
                    .into_any_element()
            }
            ActiveModal::ApproveJoinRequest {
                device_id,
                fp_prefix,
                consent_text,
                ..
            } => {
                // `DeviceId` cannot be named here (no `yoink-proto` dependency), so each
                // answer is built by this macro.
                macro_rules! answer {
                    ($allow:expr, $remember:expr) => {
                        cx.listener(move |this: &mut Self, _: &(), _, cx| {
                            this.core.send(Command::AnswerJoinRequest {
                                device: device_id,
                                allow: $allow,
                                remember: $remember,
                            });
                            cx.notify();
                        })
                    };
                }
                let check = format!(
                    "Its number is #{fp_prefix}. Yoink shows the same one there if it really is that PC."
                );
                Modal::new("join-request", "Let this PC in?", &self.modal_focus)
                    .child(said(consent_text))
                    .child(small(check))
                    .button(
                        Button::new("join-deny", "Don't allow")
                            .track_focus(&self.deny_focus)
                            .on_press(answer!(false, false)),
                    )
                    .button(Button::new("join-once", "Only now").on_press(answer!(true, false)))
                    .button(
                        Button::new("join-allow", "Allow")
                            .variant(ButtonVariant::Accent)
                            .on_press(answer!(true, true)),
                    )
                    .on_cancel(answer!(false, false))
                    .into_any_element()
            }
            ActiveModal::ConfirmQuit => {
                macro_rules! stay {
                    () => {
                        cx.listener(|this: &mut Self, _: &(), _, cx| {
                            this.quit.stay();
                            cx.notify();
                        })
                    };
                }
                let title = "Files are still being copied";
                let what = "If Yoink quits now, the copy stops and files will be missing.";
                let or = "Leave this open and Yoink quits by itself when the copy is done.";
                Modal::new("quit", title, &self.modal_focus)
                    .child(said(what))
                    .child(quiet(or))
                    .button(
                        Button::new("quit-stay", "Don't quit")
                            .track_focus(&self.stay_focus)
                            .on_press(stay!()),
                    )
                    .button(
                        Button::new("quit-now", "Quit now")
                            .variant(ButtonVariant::Danger)
                            .on_press(cx.listener(|this, _: &(), _, cx| this.quit(false, cx))),
                    )
                    .on_cancel(stay!())
                    .into_any_element()
            }
            ActiveModal::PickWindow {
                name,
                note: about,
                choices,
            } => {
                let previews = self.window_previews.clone();
                let read = move |window| {
                    previews
                        .as_ref()?
                        .lock()
                        .ok()?
                        .windows
                        .get(&window)
                        .cloned()
                };
                let cards = choices.into_iter().enumerate().map(|(index, choice)| {
                    let window = choice.window;
                    let send = cx.listener(move |this: &mut Self, _: &(), _, cx| {
                        this.picked_window(Some(window), cx);
                    });
                    window_card(index, choice.title, choice.why_not, read(window), send)
                });
                let mut cards: Vec<AnyElement> = cards.collect();
                if cards.is_empty() {
                    let none = "There is no window open on this PC.";
                    cards.push(row().child(quiet(none).flex_1()).into_any_element());
                }
                let grid = line(theme::MD).flex_wrap().children(cards).flex_none();
                let list = div()
                    .id("window-choices")
                    .max_h(space(CHOICES_HIGH))
                    .overflow_y_scroll()
                    .child(grid);
                let title = format!("Send a window to {name}");
                Modal::new("pick-window", title, &self.modal_focus)
                    .width(660.0)
                    .child(quiet(about))
                    .child(list)
                    .button(
                        Button::new("pick-window-cancel", "Cancel").on_press(
                            cx.listener(|this, _: &(), _, cx| this.picked_window(None, cx)),
                        ),
                    )
                    .on_cancel(cx.listener(|this, _: &(), _, cx| this.picked_window(None, cx)))
                    .into_any_element()
            }
            ActiveModal::ConfirmCorruptIdentityReset { explanation } => {
                let title = "This PC needs a new identity";
                Modal::new("identity-reset", title, &self.modal_focus)
                    .child(said(explanation))
                    .button(
                        Button::new("identity-reset-confirm", "Make a new one")
                            .variant(ButtonVariant::Accent)
                            .track_focus(&self.reset_focus)
                            .on_press(cx.listener(|this, _: &(), _, cx| {
                                this.core.send(Command::ConfirmResetIdentity);
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            }
        }
    }
}

/// How wide a window's card is, so that three stand beside one another, and how high
/// its picture.
const CARD_WIDE: f32 = 188.0;
const PICTURE_HIGH: f32 = 112.0;

/// One window in the grid: its picture as large as fits, or else its program's
/// picture in the middle, and its name below. Pressing it sends the window; one
/// that cannot go says why and stays quiet.
fn window_card(
    index: usize,
    title: String,
    why_not: Option<&'static str>,
    preview: Option<crate::app::WindowPreview>,
    send: impl Fn(&(), &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let frame = div()
        .w_full()
        .h(space(PICTURE_HIGH))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .bg(color(Ink::Inset));
    use crate::app::WindowPreview;
    let frame = match &preview {
        Some(WindowPreview {
            picture: Some(picture),
            ..
        }) => frame.child(
            img(picture.clone())
                .object_fit(ObjectFit::Contain)
                .w_full()
                .h_full(),
        ),
        Some(WindowPreview {
            icon: Some(icon), ..
        }) => frame.child(
            img(icon.clone())
                .object_fit(ObjectFit::Contain)
                .w(space(48.0))
                .h(space(48.0)),
        ),
        _ => frame,
    };
    let name = div()
        .px(space(theme::SM))
        .py(space(theme::XS))
        .max_w_full()
        .truncate()
        .small()
        .child(title.clone());
    let mut body = column(0.0).w(space(CARD_WIDE)).child(frame).child(name);
    if let Some(why) = why_not {
        body = body.child(
            div()
                .px(space(theme::SM))
                .pb(space(theme::XS))
                .child(small(why)),
        );
    }
    let card = div()
        .id(("window-card", index))
        .role(gpui::Role::Button)
        .aria_label(title)
        .flex_none()
        .overflow_hidden()
        .rounded(space(theme::RADIUS_CARD))
        .border_1()
        .border_color(color(Ink::Line))
        .bg(color(Ink::Card))
        .child(body);
    if why_not.is_some() {
        return card.opacity(0.55).into_any_element();
    }
    let send = std::rc::Rc::new(send);
    crate::ui::button::pressable(card, None, Some(send))
        .hover(|style| style.bg(color(Ink::CardHover)))
        .into_any_element()
}
