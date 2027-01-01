//! The page of the PCs once they are connected: the desk, below it the chosen PC with what
//! can be done with it and what it may do, and beside that what goes from one to another.

use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{
    Activity, ActivityKind, ActivityState, Connection, DeskView, PcViewModel, PcsViewModel,
    PermissionKind, Tone,
};

use super::{page, page_title};
use crate::app::YoinkView;
use crate::state::Dialog;
use crate::ui::parts::{
    card, column, heading, line, progress, quiet, row, section, setting, small, two_lines,
};
use crate::ui::theme::{self, Ink, color, space};
use crate::ui::{Button, ButtonVariant, Icon, IconButton, Modal, Toggle};

/// The page gets no wider than this.
const WIDE: f32 = 1000.0;
/// From this width on, what goes on has a column of its own, so wide.
const TWO_COLUMNS: f32 = 850.0;
const ACTIVITY_WIDE: f32 = 380.0;

/// The time now, in seconds since 1970.
fn unix_secs() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map(|now| now.as_secs()).unwrap_or(0)
}

impl YoinkView {
    /// Renders the page of the PCs in a window with room for `wide`.
    pub(crate) fn render_pcs(
        &mut self,
        snapshot: &Snapshot,
        wide: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vm = PcsViewModel::from_snapshot(snapshot, unix_secs());
        match &vm.connection {
            Some(all) if !all.joining && vm.pcs.len() > 1 => {
                self.connected_page(&vm, all, wide.min(WIDE), cx)
            }
            Some(all) if !all.joining => self.waiting_page(all, cx),
            _ => self.connect_page(snapshot, &vm, cx),
        }
    }

    fn connected_page(
        &mut self,
        vm: &PcsViewModel,
        all: &Connection,
        wide: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let desk = self.desk.view();
        // Whoever opens the page wants to do something with the other PC.
        let find = |device| vm.pcs.iter().find(|pc| Some(pc.device) == device);
        let other = vm.pcs.iter().find(|pc| !pc.is_self);
        let Some(chosen) = find(self.chosen).or(other) else {
            return div().into_any_element();
        };
        let about = match &desk.host {
            None => {
                "Drag the PCs into the order they stand in. The cursor crosses where they touch."
                    .to_owned()
            }
            Some(host) => format!(
                "The cursor crosses where the PCs touch. Their order can be changed on {host}."
            ),
        };
        let add = Button::new("add-pc", "Add a PC")
            .icon(Icon::Add)
            .on_press(cx.listener(|this, _: &(), window, cx| {
                this.open_dialog(Dialog::AddPc, window, cx);
            }));
        let head = line(theme::MD)
            .items_start()
            .child(page_title("Your desk", about))
            .child(add);
        let about = if chosen.is_self {
            self.this_pc(vm, all, chosen, cx)
        } else {
            self.other_pc(&desk, chosen, cx)
        };
        let activity = self.activity(vm, cx);
        let two = wide >= TWO_COLUMNS;
        let below = if two {
            line(theme::LG)
                .items_start()
                .child(about.flex_1().min_w_0())
                .child(activity.flex_none().w(space(ACTIVITY_WIDE)))
        } else {
            column(theme::LG).child(about).child(activity)
        };
        let desk = self.render_desk(&desk, vm, chosen.device, wide, cx);
        page(WIDE)
            .gap(space(20.0))
            .child(head)
            .child(desk)
            .child(below)
            .into_any_element()
    }

    /// The name of the chosen PC over its rows, and what can be done with it.
    fn chosen(&self, pc: &PcViewModel, actions: Vec<AnyElement>, rows: Vec<AnyElement>) -> Div {
        let mut title = line(theme::SM);
        if pc.paused {
            let what = if pc.is_self {
                "Sharing is paused — no mouse, clipboard, files or windows cross this PC's edges"
            } else {
                "Its sharing is paused — nothing crosses its edges until it resumes"
            };
            let badge = line(theme::XS)
                .id("paused-badge")
                .px(space(theme::SM))
                .py(space(2.0))
                .rounded(space(theme::RADIUS))
                .bg(color(Ink::WarningGround))
                .child(Icon::Pause.draw(11.0, Ink::Warning))
                .child(small("Paused"))
                .tooltip(move |_, cx| crate::ui::button::tip(what.into(), cx));
            title = title.child(badge);
        }
        let name = column(0.0)
            .flex_1()
            .min_w_0()
            .child(heading(pc.name.clone()))
            .child(small(pc.about.clone()).truncate());
        let head = line(theme::SM)
            .min_h(space(36.0))
            .child(name)
            .child(title)
            .children(actions);
        column(theme::SM).child(head).child(card(rows))
    }

    /// Another PC: files and windows for it, what it may do here, and where the cursor
    /// gets there.
    fn other_pc(&self, desk: &DeskView, pc: &PcViewModel, cx: &mut Context<Self>) -> Div {
        let device = pc.device;
        let files = Button::new("send-files", "Send files…")
            .icon(Icon::Send)
            .disabled(!pc.takes_files)
            .on_press(cx.listener(move |this, _: &(), _, cx| this.choose_files(device, cx)));
        let window = Button::new("send-window", "Send a window…")
            .icon(Icon::Window)
            .disabled(!pc.can_show_window)
            .on_press(cx.listener(move |this, _: &(), _, cx| this.pick_window(device, cx)));
        let toggles = pc.toggles.iter().enumerate().map(|(slot, toggle)| {
            let (kind, before) = (toggle.kind, pc.permissions.clone());
            let flip = cx.listener(move |this: &mut Self, on: &bool, _, cx| {
                this.core.send(Command::UpdateDevicePermissions {
                    device,
                    perms: kind.with(&before, *on),
                });
                cx.notify();
            });
            let toggle = Toggle::new(("may", slot), toggle.label, toggle.enabled);
            toggle.on_toggle(flip).into_any_element()
        });
        let mut rows: Vec<AnyElement> = toggles.collect();
        debug_assert_eq!(rows.len(), PermissionKind::ALL.len());
        rows.extend(self.crossing_rows(desk, pc, cx));
        if pc.can_remove {
            let remove = Button::new("disconnect-pc", "Disconnect")
                .variant(ButtonVariant::Danger)
                .on_press(cx.listener(move |this, _: &(), _, cx| {
                    this.core.send(Command::RemoveMember { device });
                    cx.notify();
                }));
            let about = setting("Connection", "It can connect again without a code.");
            rows.push(row().child(about).child(remove).into_any_element());
        }
        let mut actions = self.move_buttons(desk, pc, cx);
        actions.push(files.into_any_element());
        actions.push(window.into_any_element());
        self.chosen(pc, actions, rows)
    }

    /// This PC: whether its cursor stays, and how to leave the others.
    fn this_pc(
        &self,
        vm: &PcsViewModel,
        all: &Connection,
        pc: &PcViewModel,
        cx: &mut Context<Self>,
    ) -> Div {
        let about = format!(
            "It doesn't cross to the other PCs. {} does the same.",
            vm.lock_hotkey
        );
        let stay = Toggle::new("stay", "Keep the cursor on this PC", vm.cursor_locked)
            .explained(about)
            .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                this.core.send(Command::SetCursorLocked(*on));
                cx.notify();
            }));
        let leave = Button::new("disconnect", "Disconnect")
            .on_press(cx.listener(|this, _: &(), _, cx| this.leave_room(cx)));
        let leave = row()
            .child(setting("Connection", all.about.clone()))
            .child(leave);
        let mut rows = vec![stay.into_any_element(), leave.into_any_element()];
        if all.can_end {
            let end = Button::new("disconnect-all", "Disconnect all")
                .variant(ButtonVariant::Danger)
                .on_press(cx.listener(|this, _: &(), _, cx| this.close_room(cx)));
            let about = "The other PCs lose their connection to each other as well.";
            let end = row().child(setting("All PCs", about)).child(end);
            rows.push(end.into_any_element());
        }
        let actions = self.move_buttons(&self.desk.view(), pc, cx);
        self.chosen(pc, actions, rows)
    }

    /// The same as dragging it, for the keyboard.
    fn move_buttons(
        &self,
        desk: &DeskView,
        pc: &PcViewModel,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let place = desk.pcs.iter().position(|one| one.device.0 == pc.device.0);
        let Some(place) = place.filter(|_| desk.editable) else {
            return Vec::new();
        };
        let to_left = place.checked_sub(1);
        let to_right = Some(place + 1).filter(|to| *to < desk.pcs.len());
        let ways = [
            (Icon::Left, "Move it to the left", to_left),
            (Icon::Right, "Move it to the right", to_right),
        ];
        let ways = ways.into_iter().enumerate();
        let buttons = ways.filter_map(|(i, (icon, label, to))| {
            let to = to?;
            let button = IconButton::new(("move", i), icon, label);
            let button = button.on_press(cx.listener(move |this, _: &(), _, cx| {
                this.desk.move_to(place, to);
                this.send_desk();
                cx.notify();
            }));
            Some(button.into_any_element())
        });
        buttons.collect()
    }

    /// Where the cursor gets to this PC from its neighbours.
    fn crossing_rows(
        &self,
        desk: &DeskView,
        pc: &PcViewModel,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let place = desk.pcs.iter().position(|one| one.device.0 == pc.device.0);
        let Some(place) = place.filter(|_| desk.editable) else {
            return Vec::new();
        };
        let ways = desk.crossings.iter();
        let ways = ways.filter(|way| [way.pair, way.pair + 1].contains(&place));
        let rows = ways.map(|way| {
            let pair = way.pair;
            let change = Button::new(("crossing", pair), "Change…").on_press(cx.listener(
                move |this, _: &(), window, cx| {
                    this.open_dialog(Dialog::Crossing(pair), window, cx);
                },
            ));
            let about = setting("Where the cursor crosses", way.about.clone());
            row().child(about).child(change).into_any_element()
        });
        rows.collect()
    }

    /// What is on its way from one PC to another, and what was last.
    fn activity(&self, vm: &PcsViewModel, cx: &mut Context<Self>) -> Div {
        let rows = vm.activity.iter().enumerate();
        let mut rows: Vec<AnyElement> = rows.map(|(n, it)| self.activity_row(n, it, cx)).collect();
        if rows.is_empty() {
            let none = "What you copy, drag or send to another PC shows up here.";
            rows.push(
                row()
                    .child(quiet(none).flex_1().min_w_0())
                    .into_any_element(),
            );
        }
        // As high as the name of the chosen PC beside it.
        section("Activity", card(rows)).pt(space(8.0))
    }

    fn activity_row(&self, n: usize, it: &Activity, cx: &mut Context<Self>) -> AnyElement {
        let icon = match it.kind {
            ActivityKind::Files => Icon::File,
            ActivityKind::Clipboard => Icon::Clipboard,
            ActivityKind::Window => Icon::Window,
        };
        let words = two_lines(it.title.clone(), it.detail.clone());
        let row = row().child(icon.draw(16.0, Ink::Text));
        let row = match &it.state {
            ActivityState::Over(text, tone) => {
                let ink = match tone {
                    Tone::Warning => Ink::Warning,
                    _ => Ink::Quiet,
                };
                let over = small(text.clone()).flex_none().text_color(color(ink));
                row.child(words).child(over)
            }
            ActivityState::Running(id, part) => {
                let (core, id) = (self.core.clone(), *id);
                let stop = IconButton::new(("stop-copy", n), Icon::Close, "Stop this copy")
                    .on_press(move |_, _, _| core.send(Command::CancelTransfer(id)));
                let words = words.child(progress(*part).mt(space(6.0)));
                row.pr(space(theme::SM)).child(words).child(stop)
            }
            ActivityState::Away(id, does) => {
                let id = *id;
                let end = cx.listener(move |this, _: &(), _, _| {
                    this.core.send(Command::EndWindow(id));
                });
                let end = Button::new(("end-window", n), *does).on_press(end);
                row.pr(space(theme::SM)).child(words).child(end)
            }
        };
        row.into_any_element()
    }

    /// The dialog that is open on this page. It closes when what it is about is gone.
    pub(crate) fn render_dialog(&mut self, cx: &mut Context<Self>) -> Option<Modal> {
        let modal = match self.dialog? {
            Dialog::AddPc => {
                let vm = PcsViewModel::from_snapshot(&self.core.snapshot(), 0);
                let all = vm.connection.filter(|all| !all.joining);
                all.map(|all| self.add_dialog(&all, cx))
            }
            Dialog::Crossing(pair) => {
                let desk = self.desk.view();
                self.crossing_dialog(&desk, pair, cx)
                    .filter(|_| desk.editable)
            }
        };
        if modal.is_none() {
            self.dialog = None;
        }
        modal
    }
}
