//! The dialogs, chosen by `yoink_ui_model::active_modal_from_snapshot`:
//! the pairing-code prompt, the host's join approval and the identity
//! reset prompt; and the question whether to quit in the middle of a copy.
//! Each is rendered as the last child of the full-size root so it covers
//! the page.
//!
//! Keyboard: Tab stays inside the dialog. Escape cancels the code prompt
//! and denies a join request. Enter presses the focused button, submits
//! the code field, or (code prompt only) submits the code from anywhere
//! else in the dialog. The approval dialog opens with "Deny" focused so a
//! stray Enter never lets anyone in, and the quit dialog with "Don't quit".

use gpui::{AnyElement, Context, IntoElement, div, prelude::*};
use yoink_core::Command;
use yoink_ui_model::{ActiveModal, JOIN_CONSENT_WARNING};

use crate::app::YoinkView;
use crate::state::lockout_text;
use crate::ui::parts::{column, hint, inset, line, note, said, trouble};
use crate::ui::theme::{self, Typeset, space};
use crate::ui::{Button, ButtonVariant, Modal};

/// The list of windows is not higher than this. More of them scroll.
const CHOICES_HEIGHT: f32 = 320.0;

impl YoinkView {
    /// Renders `modal`; `locked` is whether a pairing lockout is counting
    /// down.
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
                Modal::new("pairing-code", "Enter the pairing code", &self.modal_focus)
                    .child(said(format!(
                        "{target_label} needs the 6-digit code shown on the host's screen."
                    )))
                    .child(hint(JOIN_CONSENT_WARNING))
                    .when(!locked, |modal| modal.child(self.code_input.clone()))
                    .when_some(message, |modal, message| modal.child(trouble(message)))
                    .button(
                        Button::new("code-cancel", "Cancel")
                            .variant(ButtonVariant::Secondary)
                            .on_press(cx.listener(|this, _: &(), _, cx| this.cancel_code(cx))),
                    )
                    .button(
                        Button::new("code-join", "Join")
                            .disabled(locked)
                            .on_press(cx.listener(|this, _: &(), _, cx| this.submit_code(cx))),
                    )
                    .on_cancel(cx.listener(|this, _: &(), _, cx| this.cancel_code(cx)))
                    .on_confirm(cx.listener(|this, _: &(), _, cx| this.submit_code(cx)))
                    .into_any_element()
            }
            ActiveModal::ApproveJoinRequest {
                device_id,
                device_name,
                fp_prefix,
                consent_text,
            } => {
                // `DeviceId` cannot be named here (no `yoink-proto`
                // dependency), so each answer is built by this macro.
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
                Modal::new("join-request", "Join request", &self.modal_focus)
                    .child(div().title_lg().child(said(device_name)))
                    .child(said(consent_text))
                    .child(hint(format!(
                        "Its device ID is #{fp_prefix}. Check that it matches the ID shown on that PC."
                    )))
                    .button(
                        Button::new("join-deny", "Deny")
                            .variant(ButtonVariant::Secondary)
                            .track_focus(&self.deny_focus)
                            .on_press(answer!(false, false)),
                    )
                    .button(
                        Button::new("join-allow-remember", "Allow and remember")
                            .variant(ButtonVariant::Secondary)
                            .on_press(answer!(true, true)),
                    )
                    .button(Button::new("join-allow", "Allow").on_press(answer!(true, false)))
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
                Modal::new("quit", title, &self.modal_focus)
                    .child(said(
                        "If Yoink quits now, the copy stops and files will be missing.",
                    ))
                    .child(hint(
                        "Leave this open and Yoink quits by itself when the copy is done.",
                    ))
                    .button(
                        Button::new("quit-stay", "Don't quit")
                            .variant(ButtonVariant::Secondary)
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
                let mut list = column(theme::SM)
                    .id("window-choices")
                    .max_h(space(CHOICES_HEIGHT))
                    .overflow_y_scroll();
                if choices.is_empty() {
                    list = list.child(hint("There is no window open on this PC."));
                }
                for (index, choice) in choices.into_iter().enumerate() {
                    let window = choice.window;
                    let title = div().label_lg().flex_1().min_w_0().truncate();
                    let choose = cx.listener(move |this: &mut Self, _: &(), _, cx| {
                        this.picked_window(Some(window), cx)
                    });
                    let row = line(theme::MD).child(title.child(said(choice.title)));
                    let row = match choice.why_not {
                        Some(why) => row.child(note(why)),
                        None => row.child(
                            Button::new(("choose-window", index), "Show")
                                .small()
                                .on_press(choose),
                        ),
                    };
                    list = list.child(inset().flex_none().p(space(12.0)).child(row));
                }
                Modal::new(
                    "pick-window",
                    format!("Show a window on {name}"),
                    &self.modal_focus,
                )
                .width(540.0)
                .child(hint(about))
                .child(list)
                .button(
                    Button::new("pick-window-cancel", "Cancel")
                        .variant(ButtonVariant::Secondary)
                        .on_press(cx.listener(|this, _: &(), _, cx| this.picked_window(None, cx))),
                )
                .on_cancel(cx.listener(|this, _: &(), _, cx| this.picked_window(None, cx)))
                .into_any_element()
            }
            ActiveModal::ConfirmCorruptIdentityReset { explanation } => Modal::new(
                "identity-reset",
                "This PC's identity needs a reset",
                &self.modal_focus,
            )
            .child(said(explanation))
            .button(
                Button::new("identity-reset-confirm", "Create new identity")
                    .track_focus(&self.reset_focus)
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        this.core.send(Command::ConfirmResetIdentity);
                        cx.notify();
                    })),
            )
            .into_any_element(),
        }
    }
}
