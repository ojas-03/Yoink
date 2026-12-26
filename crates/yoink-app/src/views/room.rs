//! The room screen, one layout per room state: hosting (the pairing code
//! and members), joining (waiting for the host), joined (members) and
//! reconnecting (members, connection lost). Chips beside the status say
//! who has the mouse and keyboard (phase-3 §1.15).

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::{Command, RoomState, Snapshot};
use yoink_ui_model::{HomeViewModel, MemberRow, RoomScreenViewModel, shared_window_rows};

use super::{badge, card, muted, page_column, row, row_text};
use crate::app::YoinkView;
use crate::ui::theme::{self, color, space};
use crate::ui::{Button, ButtonVariant, Toggle};

impl YoinkView {
    /// Renders the room screen for the current state.
    pub(crate) fn render_room(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vm = RoomScreenViewModel::from_snapshot(snapshot);

        let title = div()
            .flex()
            .items_center()
            .gap(space(theme::SPACE_3))
            .child(div().text_2xl().child(vm.room_title.clone()))
            .child(badge(vm.status_badge.clone(), true))
            .children(
                vm.control_chips
                    .iter()
                    .map(|chip| badge(chip.text.clone(), chip.accent)),
            );

        let body = match vm.state {
            RoomState::Joining => card("Joining")
                .child(
                    div()
                        .text_lg()
                        .child("Joining… waiting for the host to approve."),
                )
                .child(muted(
                    "The host sees a request with this PC's name. It is let in once they allow it.",
                ))
                .child(
                    div().flex().child(
                        Button::new("cancel-join", "Cancel")
                            .variant(ButtonVariant::Secondary)
                            .on_press(cx.listener(|this, _: &(), _, cx| this.leave_room(cx))),
                    ),
                ),
            _ => {
                let mut members = card(format!("Members ({})", vm.members.len()));
                for (index, member) in vm.members.iter().enumerate() {
                    members = members.child(self.member_row(index, member, cx));
                }
                members
            }
        };

        // The host leaves without ending the room: a migration
        // successor takes over, so "Leave room" is labelled with who
        // hosts next. "Close room for everyone" ends it instead
        // (ADR 0009 §1.11); members see neither.
        let leave = div()
            .flex()
            .items_center()
            .gap(space(theme::SPACE_4))
            .child(
                Button::new("leave-room", "Leave room")
                    .variant(ButtonVariant::Danger)
                    .on_press(cx.listener(|this, _: &(), _, cx| this.leave_room(cx))),
            )
            .when_some(vm.leave_hint.clone(), |row, hint| row.child(muted(hint)))
            .when(vm.can_close_room, |row| {
                row.child(div().flex_1()).child(
                    Button::new("close-room", "Close room for everyone")
                        .variant(ButtonVariant::Danger)
                        .on_press(cx.listener(|this, _: &(), _, cx| this.close_room(cx))),
                )
            });

        page_column()
            .when(!vm.notice_banners.is_empty(), |page| {
                page.child(self.render_banners(&vm.notice_banners, cx))
            })
            .child(title)
            .when_some(vm.control_hint.clone(), |page, hint| {
                page.child(muted(hint))
            })
            .when(vm.state == RoomState::Reconnecting, |page| {
                page.child(
                    div()
                        .px(space(theme::SPACE_4))
                        .py(space(theme::SPACE_3))
                        .rounded(space(theme::RADIUS))
                        .border_1()
                        .border_color(color(theme::FOCUS_RING))
                        .child("Connection lost — reconnecting…"),
                )
            })
            .when_some(vm.pairing_code_display.clone(), |page, code| {
                let listen_hint = HomeViewModel::from_snapshot(snapshot).listen_hint;
                page.child(
                    card("Pairing code")
                        .child(
                            div()
                                .text_3xl()
                                .font_family("Consolas")
                                .text_color(color(theme::TEXT_ON_ACCENT))
                                .child(code),
                        )
                        .child(muted("Give this code to the person joining."))
                        .when_some(listen_hint, |card, hint| card.child(muted(hint))),
                )
            })
            .child(body)
            .children(self.render_windows(snapshot))
            .children(self.render_copies())
            .when(!vm.activity.is_empty(), |page| {
                let mut shares = card("Recent shares");
                for share in &vm.activity {
                    shares = shares.child(share_row(share));
                }
                page.child(shares)
            })
            .when(vm.state != RoomState::Joining, |page| {
                page.child(
                    div().flex().child(
                        Toggle::new(
                            "lock-cursor",
                            "Keep the cursor on this PC",
                            vm.cursor_locked,
                        )
                        .on_toggle(cx.listener(
                            |this, on: &bool, _, cx| {
                                this.core.send(Command::SetCursorLocked(*on));
                                cx.notify();
                            },
                        )),
                    ),
                )
            })
            .when(vm.can_leave && vm.state != RoomState::Joining, |page| {
                page.child(leave)
            })
            .into_any_element()
    }

    /// One member: name, status and (for the host) a Remove button.
    fn member_row(&self, index: usize, member: &MemberRow, cx: &mut Context<Self>) -> Div {
        let name = if member.is_self {
            format!("{} (this PC)", member.display_name)
        } else {
            member.display_name.clone()
        };
        let device = member.device_id;
        row()
            .child(row_text(
                name,
                if member.is_host {
                    "Hosts the room"
                } else {
                    "Member"
                },
            ))
            .child(badge(
                member.status_text.clone(),
                member.is_host || member.online,
            ))
            // The room's creator takes the room back automatically when
            // it returns (host migration, ADR 0009).
            .when(member.is_original_host, |row| {
                row.child(badge("Original host", false))
            })
            .when(member.can_show_window, |row| {
                let member = member.clone();
                row.child(
                    Button::new(("show-window", index), "Show a window")
                        .variant(ButtonVariant::Secondary)
                        .on_press(
                            cx.listener(move |this, _: &(), _, cx| this.pick_window(&member, cx)),
                        ),
                )
            })
            .when(member.can_remove, |row| {
                row.child(
                    Button::new(("remove-member", index), "Remove")
                        .variant(ButtonVariant::Danger)
                        .on_press(cx.listener(move |this, _: &(), _, cx| {
                            this.core.send(Command::RemoveMember { device });
                            cx.notify();
                        })),
                )
            })
    }
}

impl YoinkView {
    /// The card with windows that are shown on another PC, either way; `None`
    /// when there are none.
    fn render_windows(&self, snapshot: &Snapshot) -> Option<Div> {
        let rows = shared_window_rows(snapshot);
        let rows = rows.into_iter().map(|window| {
            let (core, id) = (self.core.clone(), window.id);
            row().child(row_text(window.title, window.detail)).child(
                Button::new(("end-window", id as usize), window.button)
                    .variant(ButtonVariant::Secondary)
                    .on_press(move |_, _, _| core.send(Command::EndWindow(id))),
            )
        });
        let rows: Vec<Div> = rows.collect();
        (!rows.is_empty()).then(|| card("Windows").children(rows))
    }
}

/// One "Recent shares" row: `→ DELTAX — text, image · 4.0 KB · 2 min
/// ago` (phase-4 P4-T5; kinds and size only, never content).
fn share_row(share: &yoink_ui_model::ShareRow) -> Div {
    row()
        .child(div().w(space(theme::SPACE_4)).child(share.arrow))
        .child(row_text(share.peer_name.clone(), share.kinds.join(", ")))
        .child(muted(format!("{} · {}", share.size_text, share.ago_text)))
}
