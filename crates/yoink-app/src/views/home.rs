//! The home screen (not in a room): create a room on the left; join one on
//! the right, from the network, from the saved list or by address, with
//! the spec 4.6 consent warning above every join action.

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::Snapshot;
use yoink_ui_model::{DiscoveredRoomRow, HomeViewModel, SavedRoomRow};

use super::{badge, card, error_text, field, muted, page_column, row, row_text};
use crate::app::YoinkView;
use crate::ui::theme::{self, color, space};
use crate::ui::{Button, ButtonVariant};

/// Why an incompatible room cannot be joined.
const INCOMPATIBLE_REASON: &str =
    "This room runs a different version of Yoink. Update both PCs to the same version to join.";

impl YoinkView {
    /// Renders the home screen.
    pub(crate) fn render_home(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vm = HomeViewModel::from_snapshot(snapshot);

        let create = card("Create a room")
            .child(field("Room name", self.room_name_input.clone()))
            .child(
                div().flex().child(
                    Button::new("create-room", "Create room")
                        .on_press(cx.listener(|this, _: &(), _, cx| this.create_room(cx))),
                ),
            )
            .child(muted(
                "You will get a 6-digit code to give to the people joining.",
            ))
            .when_some(vm.listen_hint.clone(), |card, hint| card.child(muted(hint)));

        let mut network = card("Rooms on this network");
        if vm.discovered_rows.is_empty() {
            network = network.child(muted(
                "No rooms found yet. Rooms created on PCs on the same network show up here.",
            ));
        }
        for (index, room) in vm.discovered_rows.iter().enumerate() {
            network = network.child(self.discovered_row(index, room, cx));
        }

        let mut saved = card("Saved rooms");
        if vm.saved_rows.is_empty() {
            saved = saved.child(muted(
                "Rooms you join are saved here so you can rejoin them.",
            ));
        }
        for (index, room) in vm.saved_rows.iter().enumerate() {
            saved = saved.child(self.saved_row(index, room, cx));
        }

        let by_address = card("Join by address")
            .child(field("Host's IP address", self.address_input.clone()))
            .child(
                div().flex().child(
                    Button::new("join-address", "Join")
                        .on_press(cx.listener(|this, _: &(), _, cx| this.join_by_address(cx))),
                ),
            )
            .when_some(self.address_error.clone(), |card, error| {
                card.child(error_text(error))
            });

        let join = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(space(0.0))
            .gap(space(theme::SPACE_4))
            .child(
                div()
                    .px(space(theme::SPACE_4))
                    .py(space(theme::SPACE_3))
                    .rounded(space(theme::RADIUS))
                    .border_1()
                    .border_color(color(theme::FOCUS_RING))
                    .text_sm()
                    .child(vm.consent_warning),
            )
            .child(network)
            .child(saved)
            .child(by_address);

        page_column()
            .when(!vm.notice_banners.is_empty(), |page| {
                page.child(self.render_banners(&vm.notice_banners, cx))
            })
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(space(theme::SPACE_6))
                    .child(div().w(space(340.0)).flex_shrink_0().child(create))
                    .child(join),
            )
            .into_any_element()
    }

    /// One room seen on the network.
    fn discovered_row(
        &self,
        index: usize,
        room: &DiscoveredRoomRow,
        cx: &mut Context<Self>,
    ) -> Div {
        let subtitle = if room.incompatible {
            format!("{} · {INCOMPATIBLE_REASON}", room.subtitle)
        } else {
            format!("{} · Host ID #{}", room.subtitle, room.host_fp_prefix)
        };
        let target = room.target.clone();
        let label = room.title.clone();
        row()
            .child(row_text(room.title.clone(), subtitle))
            .when(room.already_trusted, |row| {
                row.child(badge("Trusted", true))
            })
            .child(
                Button::new(("join-discovered", index), "Join")
                    .disabled(room.incompatible)
                    .on_press(cx.listener(move |this, _: &(), _, cx| {
                        this.start_join(target.clone(), label.clone(), cx)
                    })),
            )
    }

    /// One room joined before.
    fn saved_row(&self, index: usize, room: &SavedRoomRow, cx: &mut Context<Self>) -> Div {
        let target = room.target.clone();
        let label = room.title.clone();
        row()
            .child(row_text(room.title.clone(), room.subtitle.clone()))
            .child(
                Button::new(("join-saved", index), "Rejoin")
                    .variant(ButtonVariant::Secondary)
                    .on_press(cx.listener(move |this, _: &(), _, cx| {
                        this.start_join(target.clone(), label.clone(), cx)
                    })),
            )
    }
}
