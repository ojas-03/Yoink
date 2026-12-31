//! The workspace page: the PCs on the desk, with a place to drop files for another one,
//! and beside that the room, what each PC may do, and what went from one to another.

use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{AnyElement, ClipboardItem, Context, Div, IntoElement, Role, canvas, div, prelude::*};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{
    Handoff, HandoffKind, HandoffState, HomeViewModel, PcViewModel, PermissionKind, RoomCard, Tone,
    WorkspaceViewModel,
};

use super::desk::desk_hint;
use super::{TWO_COLUMNS, WIDEST, columns, nothing, who};
use crate::app::YoinkView;
use crate::state::{Done, DropSpot, Page};
use crate::ui::button::{Handler, pressable};
use crate::ui::parts::{
    apart, card, chip, code, column, dot, hint, inset, keys, line, note, progress, said, tone_chip,
    tone_color, two_lines,
};
use crate::ui::theme::{self, Typeset, color, faded, space};
use crate::ui::{Button, ButtonVariant, Icon, IconButton, Toggle};

/// So many of the rooms on the network are named here. The others are on their own page.
const ROOMS_HERE: usize = 3;

/// How much room the PCs have on the desk in a window of this width.
fn desk_width(window: f32) -> f32 {
    let page = window.min(WIDEST) - 2.0 * theme::LG;
    let card = if window < TWO_COLUMNS {
        page
    } else {
        (page - theme::LG) * 8.0 / 12.0
    };
    // What is inside of the card and of the desk.
    card - 4.0 * theme::LG
}

/// The time now, in seconds since 1970.
fn unix_secs() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map(|now| now.as_secs()).unwrap_or(0)
}

impl YoinkView {
    /// Renders the workspace page.
    pub(crate) fn render_workspace(
        &mut self,
        snapshot: &Snapshot,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vm = WorkspaceViewModel::from_snapshot(snapshot, unix_secs());
        let view = self.linear.view();

        let about = "Arrange device nodes to match your desk. Move your cursor past a shared edge or drop files to transfer.";
        let words = column(theme::XS)
            .min_w_0()
            .max_w_full()
            .child(div().headline_lg().child(said("Desk topology")))
            .child(hint(about));
        let head = apart(theme::MD)
            .flex_wrap()
            .child(words)
            .child(self.desk_buttons(&view, cx));
        let zone = self.drop_zone(&vm, cx);
        let desk = self.render_desk(&view, &vm, zone, desk_width(width), cx);
        let hints = [desk_hint(&view, &vm), vm.control_hint.clone().map(hint)];
        let left = column(theme::LG)
            .p(space(theme::LG))
            .rounded(space(theme::RADIUS_2XL))
            .border_1()
            .border_color(theme::hairline())
            .bg(color(theme::SURFACE_LOW))
            .shadow(theme::card_shadow())
            .child(head)
            .child(desk)
            .child(self.desk_bar(&vm, cx))
            .children(hints.into_iter().flatten());

        let others = vm.pcs.iter().filter(|pc| !pc.is_self).enumerate();
        let others: Vec<Div> = others.map(|(n, pc)| self.pc_card(n, pc, cx)).collect();
        let right = column(theme::LG)
            .child(match &vm.room {
                Some(room) => self.room_card(room, cx),
                None => self.no_room_card(snapshot, vm.looking_for.clone(), cx),
            })
            .children(others)
            .child(self.handoffs_card(&vm, cx));
        columns(width, 8, left, right).into_any_element()
    }

    /// Reports where something is that files can be dropped on.
    pub(super) fn drop_spot(&self, spot: DropSpot) -> impl IntoElement + use<> {
        let spots = Rc::clone(&self.drop_spots);
        let note = move |bounds, _: &mut _, _: &mut _| spots.borrow_mut().push((spot, bounds));
        canvas(note, |_, (), _, _| {})
            .absolute()
            .inset_0()
            .size_full()
    }

    /// The place for files that go to another PC, and those that are on their way.
    fn drop_zone(&self, vm: &WorkspaceViewModel, cx: &mut Context<Self>) -> AnyElement {
        let over = self.drop_over == Some(DropSpot::Zone);
        let mark = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(space(44.0))
            .rounded(space(theme::RADIUS_LG))
            .bg(color(theme::PRIMARY_CONTAINER))
            .child(Icon::Upload.draw(20.0, theme::ON_PRIMARY_CONTAINER));
        let name = "Cross-screen drag & drop zone";
        let title = div().title_md().child(said(name));
        let words = column(2.0)
            .flex_1()
            .min_w_0()
            .child(title)
            .child(hint(if over {
                "Let go to send.".to_owned()
            } else {
                vm.zone.clone()
            }));
        let running = vm
            .handoffs
            .iter()
            .filter_map(|handoff| match handoff.state {
                HandoffState::Running(id, part) => Some(self.file_chip(id, handoff, part)),
                _ => None,
            });
        let running: Vec<Div> = running.collect();
        let zone = column(theme::MD)
            .id("drop-zone")
            .relative()
            .p(space(theme::MD))
            .rounded(space(theme::RADIUS_XL))
            .border_1()
            .border_dashed()
            .border_color(faded(theme::PRIMARY, if over { 1.0 } else { 0.5 }))
            .bg(color(if over {
                theme::SURFACE_HIGHEST
            } else {
                theme::SURFACE_CONTAINER
            }))
            .child(self.drop_spot(DropSpot::Zone))
            .child(line(theme::MD).child(mark).child(words))
            .when(!running.is_empty(), |zone| {
                zone.child(line(theme::SM).flex_wrap().children(running))
            });
        let Some(to) = vm.zone_target else {
            return zone.into_any_element();
        };
        let choose = cx.listener(move |this, _: &(), _, cx| this.choose_files(to, cx));
        let zone = zone.role(Role::Button).aria_label(name);
        pressable(zone, None, Some(Rc::new(choose)))
            .hover(|style| style.border_color(color(theme::PRIMARY)))
            .into_any_element()
    }

    /// Files under way: what, how far, and a button to stop it.
    fn file_chip(&self, id: u64, handoff: &Handoff, part: f32) -> Div {
        let core = self.core.clone();
        let percent = (part * 100.0).round();
        let stop = IconButton::new(("stop-file", id as usize), Icon::Close, "Stop this copy")
            .side(20.0)
            .on_press(move |_, _, _| core.send(Command::CancelTransfer(id)));
        chip(theme::SURFACE_HIGHEST, theme::ON_SURFACE)
            .gap(space(theme::SM))
            .child(dot(8.0, Tone::Busy))
            .child(said(format!("{} · {percent} %", handoff.title)))
            .child(stop)
    }

    /// What this PC's user does most, below the desk.
    fn desk_bar(&self, vm: &WorkspaceViewModel, cx: &mut Context<Self>) -> Div {
        let lock = Toggle::new("lock-cursor", "Keep cursor on this PC", vm.cursor_locked)
            .leading(keys(vm.lock_hotkey.clone()))
            .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                this.core.send(Command::SetCursorLocked(*on));
                cx.notify();
            }));
        let send = Button::new("send-window", "Send active window")
            .variant(ButtonVariant::Tonal)
            .icon(Icon::SendWindow)
            .disabled(!vm.can_send_window)
            .on_press(cx.listener(|this, _: &(), _, _| this.core.send(Command::SendActiveWindow)));
        let back = Button::new("take-back", "Take back control")
            .variant(ButtonVariant::Secondary)
            .disabled(!vm.can_take_back)
            .on_press(cx.listener(|this, _: &(), _, _| this.core.send(Command::TakeBackControl)));
        apart(theme::MD)
            .flex_wrap()
            .px(space(theme::MD))
            .py(space(12.0))
            .rounded(space(theme::RADIUS_XL))
            .bg(color(theme::SURFACE_CONTAINER))
            .child(lock)
            .child(line(theme::SM).flex_wrap().child(send).child(back))
    }

    /// The room: its code for whoever wants to join, and the ways out.
    pub(super) fn room_card(&self, room: &RoomCard, cx: &mut Context<Self>) -> Div {
        let title = column(2.0)
            .min_w_0()
            .child(div().title_lg().truncate().child(said(room.title.clone())))
            .children(room.place.clone().map(code));
        let state = if room.can_close {
            chip(theme::PRIMARY_CONTAINER, theme::ON_PRIMARY_CONTAINER)
        } else {
            tone_chip(room.tone)
        };
        let head = apart(theme::MD)
            .child(title)
            .child(state.child(said(room.state)));
        let joining = room.tone == Tone::Busy;
        let leave = Button::new("leave-room", if joining { "Cancel" } else { "Leave room" })
            .variant(ButtonVariant::Secondary)
            .small()
            .fills()
            .on_press(cx.listener(|this, _: &(), _, cx| this.leave_room(cx)));
        let ways_out = line(theme::SM)
            .child(leave)
            .when(room.can_close, |ways_out| {
                ways_out.child(
                    Button::new("close-room", "Close room")
                        .variant(ButtonVariant::Danger)
                        .small()
                        .fills()
                        .on_press(cx.listener(|this, _: &(), _, cx| this.close_room(cx))),
                )
            });
        card()
            .child(head)
            .children(room.code.clone().map(|code| self.pairing_code(code, cx)))
            .when(joining, |card| {
                card.child(hint(
                    "The host sees a request with this PC's name, and lets it in.",
                ))
            })
            .child(ways_out)
            .children(room.leave_hint.clone().map(note))
    }

    /// The code that joiners type in, and a button that copies it.
    fn pairing_code(&self, code: String, cx: &mut Context<Self>) -> Div {
        // The design wants room between the digits, which GPUI's text has not.
        let digits = code.chars().map(|digit| match digit {
            ' ' => div().w(space(10.0)),
            digit => div().child(digit.to_string()),
        });
        let digits = line(2.0)
            .id("pairing-digits")
            .role(Role::Label)
            .aria_value(code.clone())
            .mono_lg()
            .text_color(color(theme::PRIMARY))
            .children(digits);
        let words = column(theme::XS).child(note("Pairing code")).child(digits);
        let icon = if self.is_done(Done::CodeCopied) {
            Icon::Check
        } else {
            Icon::Copy
        };
        let copy = IconButton::new("copy-code", icon, "Copy the code").on_press(cx.listener(
            move |this, _: &(), _, cx| {
                let digits = code.chars().filter(char::is_ascii_digit).collect();
                cx.write_to_clipboard(ClipboardItem::new_string(digits));
                this.mark_done(Done::CodeCopied, cx);
            },
        ));
        inset().child(apart(theme::MD).child(words).child(copy))
    }

    /// The ways into a room while this PC is in none.
    fn no_room_card(
        &self,
        snapshot: &Snapshot,
        looking_for: Option<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let rooms = HomeViewModel::from_snapshot(snapshot).discovered_rows;
        let near = rooms.iter().filter(|room| !room.incompatible);
        let near = near.take(ROOMS_HERE).enumerate();
        let near: Vec<Div> = near.map(|(n, room)| self.room_row(n, room, cx)).collect();
        let create = Button::new("create-room-here", "Create a room")
            .icon(Icon::Add)
            .on_press(cx.listener(|this, _: &(), _, cx| this.create_room(cx)));
        let all = Button::new("all-rooms", "Other ways to join")
            .variant(ButtonVariant::Secondary)
            .on_press(cx.listener(|this, _: &(), _, cx| this.open_page(Page::Rooms, cx)));
        if let Some(which) = looking_for {
            let stop = Button::new("stop-looking", "Stop looking")
                .variant(ButtonVariant::Secondary)
                .on_press(cx.listener(|this, _: &(), _, cx| this.leave_room(cx)));
            return card()
                .child(div().title_lg().child(said("Looking for your room")))
                .child(hint(which))
                .children(near)
                .child(line(theme::SM).flex_wrap().child(stop).child(all));
        }
        card()
            .child(div().title_lg().child(said("Not in a room yet")))
            .child(hint(
                "Your PCs meet in a room. Create one here, and join it from the other PC.",
            ))
            .children(near)
            .child(line(theme::SM).flex_wrap().child(create).child(all))
    }

    /// What another PC may do here, and what can be done with it.
    fn pc_card(&self, n: usize, pc: &PcViewModel, cx: &mut Context<Self>) -> Div {
        let device = pc.device;
        let head = who(pc.tone, pc.name.clone(), pc.id.clone());
        let toggles = pc.toggles.iter().enumerate().map(|(slot, toggle)| {
            let (kind, before) = (toggle.kind, pc.permissions.clone());
            let flip = cx.listener(move |this: &mut Self, on: &bool, _, cx| {
                this.core.send(Command::UpdateDevicePermissions {
                    device,
                    perms: kind.with(&before, *on),
                });
                cx.notify();
            });
            let id = ("pc-may", n * PermissionKind::ALL.len() + slot);
            Toggle::new(id, toggle.label, toggle.enabled).on_toggle(flip)
        });
        let toggles: Vec<Toggle> = toggles.collect();
        let show = pc.can_show_window.then(|| {
            Button::new(("show-window", n), "Show a window")
                .variant(ButtonVariant::Secondary)
                .icon(Icon::Window)
                .small()
                .fills()
                .on_press(cx.listener(move |this, _: &(), _, cx| this.pick_window(device, cx)))
        });
        let remove = pc.can_remove.then(|| {
            Button::new(("remove-member", n), "Remove")
                .variant(ButtonVariant::Danger)
                .small()
                .on_press(cx.listener(move |this, _: &(), _, cx| {
                    this.core.send(Command::RemoveMember { device });
                    cx.notify();
                }))
        });
        let actions = line(theme::SM).children(show).children(remove);
        card().child(head).children(toggles).child(actions)
    }

    /// What is on its way from one PC to another, and what was last.
    fn handoffs_card(&self, vm: &WorkspaceViewModel, cx: &mut Context<Self>) -> Div {
        let head = apart(theme::MD)
            .child(div().title_lg().child(said("Recent handoffs")))
            .child(note("Live"));
        let rows = vm.handoffs.iter().enumerate();
        let rows: Vec<Div> = rows.map(|(n, it)| self.handoff_row(n, it, cx)).collect();
        card()
            .child(head)
            .when(rows.is_empty(), |card| {
                card.child(nothing(
                    "What you copy, drag or send to another PC shows up here.",
                ))
            })
            .child(column(theme::SM).children(rows))
    }

    fn handoff_row(&self, n: usize, handoff: &Handoff, cx: &mut Context<Self>) -> Div {
        let (icon, hex) = match handoff.kind {
            HandoffKind::Files => (Icon::File, theme::PRIMARY),
            HandoffKind::Clipboard => (Icon::Clipboard, theme::SECONDARY),
            HandoffKind::Window => (Icon::Window, theme::TERTIARY),
        };
        let words = two_lines(handoff.title.clone(), handoff.detail.clone());
        let row = line(theme::SM).child(icon.draw(16.0, hex));
        let row = match &handoff.state {
            HandoffState::Over(text, tone) => {
                let ink = match tone {
                    Tone::Quiet => theme::ON_SURFACE_VARIANT,
                    tone => tone_color(*tone),
                };
                let said = note(text.clone()).flex_none().text_color(color(ink));
                row.child(words).child(said)
            }
            HandoffState::Running(id, part) => {
                let (core, id) = (self.core.clone(), *id);
                let stop: Handler<()> =
                    Rc::new(move |_, _, _| core.send(Command::CancelTransfer(id)));
                row.child(words.child(progress(*part).mt(space(theme::XS))))
                    .child(
                        IconButton::new(("stop-copy", n), Icon::Close, "Stop this copy")
                            .side(28.0)
                            .on_press(move |press, window, cx| stop(press, window, cx)),
                    )
            }
            HandoffState::Away(id, does) => {
                let id = *id;
                row.child(words).child(
                    Button::new(("end-window", n), *does)
                        .variant(ButtonVariant::Secondary)
                        .tiny()
                        .on_press(cx.listener(move |this, _: &(), _, _| {
                            this.core.send(Command::EndWindow(id));
                        })),
                )
            }
        };
        row.px(space(12.0))
            .py(space(10.0))
            .rounded(space(theme::RADIUS_LG))
            .bg(color(theme::SURFACE_HIGH))
    }
}
