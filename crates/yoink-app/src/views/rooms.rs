//! The rooms page. While this PC is in no room: create one, or join one from the
//! network, from the list of those joined before, or by address, with the spec 4.6
//! warning beside it. In a room: that one, and who is in it.

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{
    DiscoveredRoomRow, HomeViewModel, PcViewModel, SavedRoomRow, WorkspaceViewModel,
};

use super::{columns, nothing, page_title, who};
use crate::app::YoinkView;
use crate::state::Page;
use crate::ui::parts::{
    apart, card, chip, column, heading, hint, inset, line, note, said, tone_chip, trouble,
    two_lines,
};
use crate::ui::theme::{self, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Icon, TextInput};

/// Why an incompatible room cannot be joined.
const INCOMPATIBLE_REASON: &str =
    "Runs a different version of Yoink. Update both PCs to the same version to join.";

/// A field with its name above it.
pub(super) fn field(label: &'static str, input: gpui::Entity<TextInput>) -> Div {
    let label = div()
        .label_md()
        .text_color(color(theme::ON_SURFACE_VARIANT))
        .child(said(label));
    column(6.0).flex_1().min_w_0().child(label).child(input)
}

impl YoinkView {
    /// Renders the rooms page.
    pub(crate) fn render_rooms(
        &mut self,
        snapshot: &Snapshot,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let room = WorkspaceViewModel::from_snapshot(snapshot, 0);
        let back = Button::new("rooms-back", "Back to workspace")
            .variant(ButtonVariant::Secondary)
            .icon(Icon::Back)
            .on_press(cx.listener(|this, _: &(), _, cx| this.open_page(Page::Workspace, cx)));
        let title = page_title(
            "Rooms",
            "A room joins your PCs. One of them makes it, and the others join with its code.",
            line(theme::SM).child(back),
        );
        let page = column(theme::LG).child(title);
        let Some(card_of) = &room.room else {
            let (create, join) = self.ways_in(snapshot, cx);
            return page
                .child(columns(width, 5, create, join))
                .into_any_element();
        };
        let ours = column(theme::LG)
            .child(self.room_card(card_of, cx))
            .children(
                HomeViewModel::from_snapshot(snapshot)
                    .listen_hint
                    .filter(|_| card_of.can_close)
                    .map(note),
            );
        let people: Vec<Div> = room
            .pcs
            .iter()
            .enumerate()
            .map(|(n, pc)| self.member(n, pc, cx))
            .collect();
        let people = card()
            .child(heading(Icon::Paired, theme::PRIMARY, "PCs in this room"))
            .children(people)
            .child(note("To join another room, leave this one first."));
        page.child(columns(width, 5, ours, people))
            .into_any_element()
    }

    /// Creating a room, and joining one.
    fn ways_in(&mut self, snapshot: &Snapshot, cx: &mut Context<Self>) -> (Div, Div) {
        let vm = HomeViewModel::from_snapshot(snapshot);
        let create = Button::new("create-room", "Create room")
            .on_press(cx.listener(|this, _: &(), _, cx| this.create_room(cx)));
        let create = card()
            .child(heading(Icon::Add, theme::PRIMARY, "Create a room"))
            .child(
                line(theme::SM)
                    .items_end()
                    .child(field("Room name", self.room_name_input.clone()))
                    .child(create),
            )
            .child(hint("You get a 6-digit code to type in on the other PC."))
            .children(vm.listen_hint.clone().map(note));

        let join = Button::new("join-address", "Join")
            .on_press(cx.listener(|this, _: &(), _, cx| this.join_by_address(cx)));
        let by_address = card()
            .child(heading(Icon::Join, theme::PRIMARY, "Join by address"))
            .child(
                line(theme::SM)
                    .items_end()
                    .child(field("Host's IP address", self.address_input.clone()))
                    .child(join),
            )
            .children(self.address_error.clone().map(trouble));

        let near = vm.discovered_rows.iter().enumerate();
        let near: Vec<Div> = near.map(|(n, room)| self.room_row(n, room, cx)).collect();
        let network = card()
            .child(heading(
                Icon::Network,
                theme::SECONDARY,
                "Rooms on this network",
            ))
            .when(near.is_empty(), |card| {
                card.child(nothing(
                    "None yet. A room that a PC on this network creates shows up here by itself.",
                ))
            })
            .children(near);

        let before = vm.saved_rows.iter().enumerate();
        let before: Vec<Div> = before
            .map(|(n, room)| self.saved_row(n, room, cx))
            .collect();
        let saved = (!before.is_empty()).then(|| {
            card()
                .child(heading(Icon::History, theme::SECONDARY, "Joined before"))
                .children(before)
        });
        let warning = inset()
            .flex()
            .items_center()
            .gap(space(12.0))
            .child(Icon::Warning.draw(18.0, theme::WARNING))
            .child(hint(vm.consent_warning).flex_1().min_w_0());
        let left = column(theme::LG).child(create).child(by_address);
        let right = column(theme::LG)
            .child(network)
            .children(saved)
            .child(warning);
        (left, right)
    }

    /// One room seen on the network.
    pub(super) fn room_row(
        &self,
        n: usize,
        room: &DiscoveredRoomRow,
        cx: &mut Context<Self>,
    ) -> Div {
        let below = if room.incompatible {
            INCOMPATIBLE_REASON.to_owned()
        } else {
            format!("{} · #{}", room.subtitle, room.host_fp_prefix)
        };
        let (target, label) = (room.target.clone(), room.title.clone());
        let join = Button::new(("join-discovered", n), "Join")
            .small()
            .disabled(room.incompatible)
            .on_press(cx.listener(move |this, _: &(), _, cx| {
                this.start_join(target.clone(), label.clone(), cx)
            }));
        let known =
            chip(theme::SECONDARY_CONTAINER, theme::ON_SECONDARY_CONTAINER).child(said("Trusted"));
        let row = line(12.0)
            .child(Icon::Rooms.draw(18.0, theme::SECONDARY))
            .child(two_lines(room.title.clone(), below))
            .when(room.already_trusted, |row| row.child(known))
            .child(join);
        inset().p(space(12.0)).child(row)
    }

    /// One room joined before.
    fn saved_row(&self, n: usize, room: &SavedRoomRow, cx: &mut Context<Self>) -> Div {
        let (target, label) = (room.target.clone(), room.title.clone());
        let rejoin = Button::new(("join-saved", n), "Rejoin")
            .variant(ButtonVariant::Secondary)
            .small()
            .on_press(cx.listener(move |this, _: &(), _, cx| {
                this.start_join(target.clone(), label.clone(), cx)
            }));
        let row = line(12.0)
            .child(Icon::History.draw(18.0, theme::ON_SURFACE_VARIANT))
            .child(two_lines(room.title.clone(), room.subtitle.clone()))
            .child(rejoin);
        inset().p(space(12.0)).child(row)
    }

    /// One PC in the room.
    fn member(&self, n: usize, pc: &PcViewModel, cx: &mut Context<Self>) -> Div {
        let device = pc.device;
        let state = tone_chip(pc.tone).child(said(pc.state));
        // The PC that made the room takes it back when it returns (ADR 0009).
        let made = pc.made_room.then(|| {
            chip(theme::SURFACE_HIGHEST, theme::ON_SURFACE_VARIANT).child(said("Made this room"))
        });
        let chips = line(theme::SM).flex_wrap().child(state).children(made);
        let remove = pc.can_remove.then(|| {
            Button::new(("remove-here", n), "Remove")
                .variant(ButtonVariant::Danger)
                .tiny()
                .on_press(cx.listener(move |this, _: &(), _, cx| {
                    this.core.send(Command::RemoveMember { device });
                    cx.notify();
                }))
        });
        let below = apart(theme::SM).child(chips).children(remove);
        inset().child(
            column(theme::SM)
                .child(who(pc.tone, pc.name.clone(), pc.id.clone()))
                .child(below),
        )
    }
}
