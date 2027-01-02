//! The page of the PCs while there is no other one: those on the network, this one to start
//! with, and an address for the rest. Once it was started here, the code for the next PC,
//! which is also what "Add a PC" shows later.

use gpui::{AnyElement, ClipboardItem, Context, Div, Entity, IntoElement, Role, div, prelude::*};
use yoink_core::Snapshot;
use yoink_ui_model::{ConnectViewModel, Connection, NearPc, PcsViewModel};

use super::{NARROW, page, page_title};
use crate::app::YoinkView;
use crate::state::Done;
use crate::ui::parts::{
    Weight, bar, card, column, line, quiet, row, section, small, trouble, two_lines,
};
use crate::ui::theme::{self, Ink, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Icon, Modal, TextInput};

/// A field in a row, so wide.
pub(super) fn field(input: &Entity<TextInput>, wide: f32) -> Div {
    div().flex_none().w(space(wide)).child(input.clone())
}

/// A PC before its name in a list.
fn pc_icon() -> Div {
    Icon::Pc.draw(20.0, Ink::Text)
}

impl YoinkView {
    /// This PC is on its own.
    pub(super) fn connect_page(
        &mut self,
        snapshot: &Snapshot,
        vm: &PcsViewModel,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ways = ConnectViewModel::from_snapshot(snapshot);
        let joining = vm.connection.as_ref().filter(|all| all.joining);
        let going_on = match (joining, &vm.looking_for) {
            (Some(all), _) => Some((all.about.clone(), "Cancel")),
            (None, Some(which)) => Some((which.clone(), "Stop looking")),
            (None, None) => None,
        };
        let going_on = going_on.map(|(text, stop)| {
            let stop = Button::new("stop", stop)
                .on_press(cx.listener(|this, _: &(), _, cx| this.leave_room(cx)));
            bar(Weight::Plain, text).child(stop)
        });
        let busy = joining.is_some();

        let near = ways.near.iter().enumerate();
        let mut near: Vec<_> = near.map(|(n, pc)| self.near_row(n, pc, busy, cx)).collect();
        if near.is_empty() {
            let none = "No other PC yet. One shows up here as soon as it was started there.";
            near.push(
                row()
                    .child(quiet(none).flex_1().min_w_0())
                    .into_any_element(),
            );
        }
        let nobody = ways.near.is_empty();
        let start = Button::new("start-here", "Start here")
            .variant(if nobody {
                ButtonVariant::Accent
            } else {
                ButtonVariant::Standard
            })
            .disabled(busy)
            .on_press(cx.listener(|this, _: &(), _, cx| this.create_room(cx)));
        let name = vm.pcs.first().map(|pc| pc.name.clone()).unwrap_or_default();
        let here = "Start here, and the other PCs find it in their list.";
        let this = row()
            .child(pc_icon())
            .child(two_lines(name, here))
            .child(start);

        page(NARROW)
            .pt(space(theme::MD))
            .child(page_title(
                "Connect your PCs",
                "Open Yoink on each of them. Start on one, then choose that one on the others.",
            ))
            .children(going_on)
            .child(
                column(theme::SM)
                    .child(section("On your network", card(near)))
                    .child(self.by_address(busy, cx)),
            )
            .child(section("This PC", card([this.into_any_element()])))
            .child(small(ways.consent_warning))
            .into_any_element()
    }

    /// One PC on the network.
    fn near_row(&self, n: usize, pc: &NearPc, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        let (target, label) = (pc.target.clone(), pc.name.clone());
        let connect = Button::new(("connect", n), "Connect")
            .variant(if pc.known && n == 0 {
                ButtonVariant::Accent
            } else {
                ButtonVariant::Standard
            })
            .disabled(busy || !pc.can_connect)
            .on_press(cx.listener(move |this, _: &(), _, cx| {
                this.start_join(target.clone(), label.clone(), cx);
            }));
        row()
            .child(pc_icon())
            .child(two_lines(pc.name.clone(), pc.note.clone()))
            .child(connect)
            .into_any_element()
    }

    /// For a PC that is not in the list: hardly anybody needs it, so it opens when asked.
    fn by_address(&self, busy: bool, cx: &mut Context<Self>) -> Div {
        let open = self.by_address;
        let flip = Button::new("by-address", "Connect by address")
            .variant(ButtonVariant::Subtle)
            .icon(if open {
                Icon::ChevronUp
            } else {
                Icon::ChevronDown
            })
            .on_press(cx.listener(|this, _: &(), window, cx| {
                this.by_address = !this.by_address;
                if this.by_address {
                    let field = this.address_input.read(cx).focus_handle();
                    window.focus(&field, cx);
                }
                cx.notify();
            }));
        let why = "Your PC is not in the list? Both have to be in the same network.";
        let line = line(theme::MD)
            .justify_between()
            .child(small(why).min_w_0())
            .child(flip);
        let form = open.then(|| {
            let connect = Button::new("connect-address", "Connect")
                .disabled(busy)
                .on_press(cx.listener(|this, _: &(), _, cx| this.join_by_address(cx)));
            let about = match &self.address_error {
                Some(error) => trouble(error.clone()),
                None => small("The other PC shows it under “Add a PC”."),
            };
            let words = column(0.0)
                .flex_1()
                .min_w_0()
                .child("Address of the other PC")
                .child(about);
            let field = field(&self.address_input, 220.0);
            card([row()
                .child(words)
                .child(field)
                .child(connect)
                .into_any_element()])
        });
        column(theme::SM).child(line).children(form)
    }

    /// It was started here, and nobody has come yet.
    pub(super) fn waiting_page(&mut self, all: &Connection, cx: &mut Context<Self>) -> AnyElement {
        let stop = Button::new("stop", "Stop")
            .on_press(cx.listener(|this, _: &(), _, cx| this.leave_room(cx)));
        let how = self.how_to_add(all, cx);
        let again = "PCs that were connected before come back by themselves, without a code.";
        page(NARROW)
            .pt(space(theme::MD))
            .child(page_title(
                "Add a PC",
                "Yoink has started here. Now the other PC:",
            ))
            .child(how)
            .child(
                line(theme::MD)
                    .justify_between()
                    .child(small(again).min_w_0())
                    .child(stop),
            )
            .into_any_element()
    }

    /// The same later, when others are here already.
    pub(super) fn add_dialog(&mut self, all: &Connection, cx: &mut Context<Self>) -> Modal {
        let how = self.how_to_add(all, cx);
        self.page_dialog("Add a PC", cx).child(how)
    }

    /// What to do on the other PC, and the code it asks for.
    fn how_to_add(&self, all: &Connection, cx: &mut Context<Self>) -> Div {
        let Some(code) = all.code.clone() else {
            return quiet(format!("{} Choose “Add a PC” there.", all.about));
        };
        let own = &self.core.snapshot().this_device.name;
        let name = all.there.as_ref().unwrap_or(own);
        let steps = column(2.0)
            .child(quiet("1. Open Yoink on it."))
            .child(quiet(format!("2. Choose {name} in the list there.")))
            .child(quiet("3. Type this code:"));
        let digits = div()
            .id("code")
            .role(Role::Label)
            .aria_label("Code")
            .aria_value(code.clone())
            .flex_1()
            .digits()
            // GPUI has no letter spacing, and the digits are read aloud across a room.
            .flex()
            .gap(space(2.0))
            .children(code.chars().map(|digit| match digit {
                ' ' => div().w(space(10.0)),
                digit => div().child(digit.to_string()),
            }));
        let (label, icon) = if self.is_done(Done::CodeCopied) {
            ("Copied", Icon::Check)
        } else {
            ("Copy", Icon::Copy)
        };
        let copy = Button::new("copy-code", label)
            .variant(ButtonVariant::Subtle)
            .icon(icon)
            .on_press(cx.listener(move |this, _: &(), _, cx| {
                let digits = code.chars().filter(char::is_ascii_digit).collect();
                cx.write_to_clipboard(ClipboardItem::new_string(digits));
                this.mark_done(Done::CodeCopied, cx);
            }));
        let code = line(theme::MD)
            .pl(space(20.0))
            .pr(space(12.0))
            .py(space(14.0))
            .rounded(space(theme::RADIUS_CARD))
            .border_1()
            .border_color(color(Ink::Line))
            .bg(color(Ink::Inset))
            .child(digits)
            .child(copy);
        let address = all.address.as_ref().map(|address| {
            let text = "Not in its list? Choose “Connect by address” there:";
            let (label, icon) = if self.is_done(Done::AddressCopied) {
                ("Copied", Icon::Check)
            } else {
                ("Copy", Icon::Copy)
            };
            let for_clipboard = address.clone();
            let copy = Button::new("copy-address", label)
                .variant(ButtonVariant::Subtle)
                .icon(icon)
                .on_press(cx.listener(move |this, _: &(), _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(for_clipboard.clone()));
                    this.mark_done(Done::AddressCopied, cx);
                }));
            column(theme::SM)
                .child(small(text))
                .child(
                    line(theme::MD)
                        .pl(space(20.0))
                        .pr(space(12.0))
                        .py(space(10.0))
                        .rounded(space(theme::RADIUS_CARD))
                        .border_1()
                        .border_color(color(Ink::Line))
                        .bg(color(Ink::Inset))
                        .child(
                            div()
                                .id("address")
                                .role(Role::Label)
                                .aria_label("Address")
                                .aria_value(address.clone())
                                .flex_1()
                                .digits()
                                .child(address.clone()),
                        )
                        .child(copy),
                )
                .into_any_element()
        });
        let there = all.there.as_ref();
        let let_in = there.map(|name| quiet(format!("4. Choose “Allow” on {name}.")));
        let all = column(theme::MD).child(steps).child(code);
        all.children(let_in).children(address)
    }
}
