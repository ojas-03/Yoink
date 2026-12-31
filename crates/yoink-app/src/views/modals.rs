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

use gpui::{AnyElement, Context, IntoElement, div, prelude::*};
use yoink_core::Command;
use yoink_ui_model::{ActiveModal, JOIN_CONSENT_WARNING};

use crate::app::YoinkView;
use crate::state::lockout_text;
use crate::ui::parts::{card, column, quiet, row, said, small, trouble};
use crate::ui::theme::space;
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
                let rows = choices.into_iter().enumerate().map(|(index, choice)| {
                    let window = choice.window;
                    let send = cx.listener(move |this: &mut Self, _: &(), _, cx| {
                        this.picked_window(Some(window), cx);
                    });
                    let title = div().flex_1().min_w_0().truncate();
                    let row = row().child(title.child(said(choice.title)));
                    let row = match choice.why_not {
                        Some(why) => row.child(small(why).flex_none()),
                        None => {
                            row.child(Button::new(("choose-window", index), "Send").on_press(send))
                        }
                    };
                    row.into_any_element()
                });
                let mut rows: Vec<AnyElement> = rows.collect();
                if rows.is_empty() {
                    let none = "There is no window open on this PC.";
                    rows.push(row().child(quiet(none).flex_1()).into_any_element());
                }
                let list = column(0.0)
                    .id("window-choices")
                    .max_h(space(CHOICES_HIGH))
                    .overflow_y_scroll()
                    .child(card(rows).flex_none());
                let title = format!("Send a window to {name}");
                Modal::new("pick-window", title, &self.modal_focus)
                    .width(520.0)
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
