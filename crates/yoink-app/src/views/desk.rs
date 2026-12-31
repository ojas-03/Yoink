//! The desk (spec §1.10): the room's PCs in a row, as cards with their displays, and
//! between two of them the bridge that the cursor crosses.
//!
//! The host drags the cards into the order they have on the real desk, and says at a
//! bridge which sides and displays it joins. That stays in the
//! [`LinearEditor`](yoink_ui_model::LinearEditor)'s draft until it is saved. Everybody
//! else sees what the room has.
//!
//! The whole desk takes a drop. GPUI tells every element with a drag listener about every
//! pointer move, not only the one below it, so each card reports where it is and the gap
//! follows from all of them.

use gpui::{
    AnyElement, Context, Div, DragMoveEvent, IntoElement, Pixels, Role, SharedString, Stateful,
    Window, canvas, div, fill, point, prelude::*, px, size,
};
use yoink_core::Command;
use yoink_ui_model::{
    CursorHere, EditorOutput, EndView, LinearView, MonitorView, PairEnd, PairView, PcViewModel,
    PermissionKind, PermissionToggle, SLOT_COUNT, SaveState, Side, SlotChoice, SlotView, Tone,
    WorkspaceViewModel,
};

use crate::app::YoinkView;
use crate::state::{DeskPopup, DropSpot};
use crate::ui::button::pressable;
use crate::ui::parts::{
    apart, chip, code, column, dot, hint, line, note, said, tone_chip, trouble,
};
use crate::ui::theme::{self, Typeset, color, faded, space};
use crate::ui::{Button, ButtonVariant, Icon, Modal};

/// A card is not narrower than this. With more of them the desk scrolls.
const NARROWEST_CARD: f32 = 196.0;
/// One PC alone does not fill the desk.
const WIDEST_CARD: f32 = 380.0;
/// How high several displays are drawn at most.
const DISPLAYS_HIGH: f32 = 76.0;
/// The light along an edge that the cursor crosses.
const EDGE: f32 = 3.0;

/// The space before the first card and after the last one.
const OUTER_JOINT: f32 = 8.0;

/// The space for a bridge, with so many PCs on the desk.
fn joint_width(shown: usize) -> f32 {
    if shown < 3 { 116.0 } else { 92.0 }
}

/// The drag payload a card carries: its place and its PC's name.
#[derive(Clone)]
struct CardDrag {
    index: usize,
    name: SharedString,
}

/// What follows the cursor during a drag.
struct CardGhost {
    name: SharedString,
}

impl Render for CardGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        line(theme::SM)
            .title_lg()
            .px(space(theme::LG))
            .py(space(theme::MD))
            .rounded(space(theme::RADIUS_XL))
            .border_1()
            .border_color(color(theme::PRIMARY))
            .bg(color(theme::SURFACE_HIGHEST))
            .text_color(color(theme::ON_SURFACE))
            .shadow(theme::active_shadow())
            .opacity(0.92)
            .child(Icon::Computer.draw(18.0, theme::PRIMARY))
            .child(self.name.clone())
    }
}

/// A small point every 24 pixels, over everything there is room for.
fn dot_grid() -> impl IntoElement {
    const EVERY: f32 = 24.0;
    let paint = |bounds: gpui::Bounds<Pixels>, (), window: &mut Window, _: &mut gpui::App| {
        let (across, down) = (
            bounds.size.width / px(EVERY),
            bounds.size.height / px(EVERY),
        );
        for row in 0..down.ceil() as usize {
            for col in 0..across.ceil() as usize {
                let half = EVERY / 2.0;
                let at = point(px(col as f32 * EVERY + half), px(row as f32 * EVERY + half));
                let area = gpui::Bounds::new(bounds.origin + at, size(px(1.5), px(1.5)));
                window.paint_quad(fill(area, faded(theme::PRIMARY, 0.14)));
            }
        }
    };
    canvas(|_, _, _| (), paint).absolute().size_full()
}

impl YoinkView {
    /// `NeedsRepaint` redraws; `ApplyLayout` becomes the host-only
    /// `ReplaceLayout` command (a stale base comes back as a notice).
    fn apply_editor_outputs(&mut self, outputs: Vec<EditorOutput>, cx: &mut Context<Self>) {
        for output in outputs {
            // Whatever the message was about may be fixed now.
            self.snackbar = None;
            match output {
                EditorOutput::NeedsRepaint => cx.notify(),
                EditorOutput::ApplyLayout {
                    base_revision,
                    layout,
                } => {
                    self.core.send(Command::ReplaceLayout {
                        base_revision,
                        layout,
                    });
                }
            }
        }
    }

    /// What there is to do about the arrangement. "Save layout" stays pressable while
    /// something is in the way: pressing it says what.
    pub(super) fn desk_buttons(&self, view: &LinearView, cx: &mut Context<Self>) -> Div {
        let buttons = line(theme::SM).flex_none();
        if !view.editable {
            let is_shared = view.devices.len() > 1;
            return buttons.when(is_shared, |line| {
                line.child(note("Only the host can change this"))
            });
        }
        buttons
            .child(
                Button::new("layout-discard", "Discard")
                    .variant(ButtonVariant::Secondary)
                    .disabled(!view.edited)
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        let outputs = this.linear.discard();
                        this.apply_editor_outputs(outputs, cx);
                    })),
            )
            .child(
                Button::new("layout-save", "Save layout")
                    .disabled(view.save == SaveState::UpToDate)
                    .dimmed(matches!(view.save, SaveState::Blocked(_)))
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        if let SaveState::Blocked(why) = this.linear.view().save {
                            this.show_snackbar(why, cx);
                            return;
                        }
                        let outputs = this.linear.publish();
                        this.apply_editor_outputs(outputs, cx);
                    })),
            )
    }

    /// The desk with `below` at its lower end.
    pub(super) fn render_desk(
        &mut self,
        view: &LinearView,
        vm: &WorkspaceViewModel,
        below: AnyElement,
        room: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // A drag that ended outside the desk leaves no drop.
        if !cx.has_active_drag() {
            self.linear_insert_at = None;
        }
        let desk = div()
            .id("desk")
            .relative()
            .overflow_hidden()
            .rounded(space(theme::RADIUS_XL))
            .border_1()
            .border_color(theme::hairline())
            .bg(color(theme::SURFACE))
            .child(dot_grid());
        let desk = if view.editable {
            desk.can_drop(|value, _, _| value.is::<CardDrag>())
                .on_drop(cx.listener(|this, drag: &CardDrag, _window, cx| {
                    if let Some(gap) = this.linear_insert_at.take() {
                        let out = this.linear.move_slot(drag.index, gap);
                        this.apply_editor_outputs(out, cx);
                    }
                    cx.notify();
                }))
        } else {
            desk
        };
        let row = self.desk_row(view, vm, room, cx);
        desk.child(
            column(theme::LG)
                .relative()
                .p(space(theme::LG))
                .child(row)
                .child(below),
        )
        .into_any_element()
    }

    /// The PCs, with what joins them before, between and after them.
    fn desk_row(
        &self,
        view: &LinearView,
        vm: &WorkspaceViewModel,
        room: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let occupied = view.slots.iter().rposition(|slot| slot.device.is_some());
        let shown = view
            .devices
            .len()
            .max(occupied.map_or(0, |last| last + 1))
            .min(SLOT_COUNT);
        let row = div().flex().w_full().justify_center().items_stretch();
        // Without a room there is only this PC.
        if shown == 0 {
            let card = vm.pcs.first().map(|pc| self.alone(pc));
            return row.children(card).into_any_element();
        }
        // Whatever scrolls cuts off the light around the cards, so it only does when it must.
        let joints = (shown - 1) as f32 * joint_width(shown) + 2.0 * OUTER_JOINT;
        let needed = shown as f32 * NARROWEST_CARD + joints;
        let mut row = row
            .id("desk-row")
            .when(needed > room, |row| row.overflow_x_scroll().justify_start());
        for slot in view.slots.iter().take(shown) {
            let pc = slot.device.and_then(|device| vm.pc(device));
            row = row
                .child(self.desk_joint(view, vm, slot.index, shown, cx))
                .child(self.desk_card(slot, pc, shown, view.editable, cx));
        }
        row.child(self.desk_joint(view, vm, shown, shown, cx))
            .into_any_element()
    }

    /// The space at gap `gap` of the row: the bridge between two PCs, or the marker
    /// where a dragged card would land.
    fn desk_joint(
        &self,
        view: &LinearView,
        vm: &WorkspaceViewModel,
        gap: usize,
        shown: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let inner = gap > 0 && gap < shown;
        let wide = if inner {
            joint_width(shown)
        } else {
            OUTER_JOINT
        };
        let joint = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(space(wide));
        if self.linear_insert_at == Some(gap) {
            let marker = div()
                .w(space(4.0))
                .h_full()
                .rounded_full()
                .bg(color(theme::PRIMARY))
                .shadow(theme::glow(theme::SYNCING));
            return joint.child(marker);
        }
        let pair = view.pairs.iter().find(|pair| pair.pair + 1 == gap);
        joint.children(pair.map(|pair| self.bridge(view, vm, pair, cx)))
    }

    /// Where the cursor crosses between two PCs, how that stands and how long it takes.
    fn bridge(
        &self,
        view: &LinearView,
        vm: &WorkspaceViewModel,
        pair: &PairView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let blocked = pair.left.warning.is_some() || pair.right.warning.is_some();
        let (label, hex) = match (blocked, pair.active) {
            (true, _) => ("Blocked", theme::ERROR),
            (false, true) => ("Bridge", theme::ONLINE),
            (false, false) if view.editable => ("Not saved", theme::WARNING),
            (false, false) => ("Not joined", theme::IDLE),
        };
        let works = pair.active && !blocked;
        // The time is known to each of the others, but not between two of them.
        let ends = [pair.pair, pair.pair + 1].map(|index| view.slots.get(index)?.device);
        let pcs = ends.map(|device| device.and_then(|device| vm.pc(device)));
        let with_this = pcs.iter().flatten().any(|pc| pc.is_self);
        let trip = pcs
            .into_iter()
            .flatten()
            .find_map(|pc| pc.round_trip.clone());
        let bar = div()
            .w_full()
            .h(space(4.0))
            .rounded_full()
            .bg(color(if works { theme::PRIMARY } else { hex }))
            .when(works, |bar| bar.shadow(theme::glow(theme::SYNCING)));
        let pill = chip(theme::SURFACE_HIGH, theme::ON_SURFACE)
            .px(space(10.0))
            .child(Icon::Bridge.draw(14.0, hex))
            .child(label);
        let bridge = column(theme::SM)
            .id(("bridge", pair.pair))
            .items_center()
            .w_full()
            .p(space(theme::XS))
            .rounded(space(theme::RADIUS_MD))
            .border_1()
            .border_color(gpui::transparent_black())
            .role(if view.editable {
                Role::Button
            } else {
                Role::Label
            })
            .aria_label(format!(
                "{label} between {} and {}",
                pair.left.name, pair.right.name
            ))
            .child(pill)
            .child(bar)
            .children(trip.filter(|_| with_this).map(code));
        if !view.editable {
            return bridge.into_any_element();
        }
        let popup = DeskPopup::Bridge(pair.pair);
        let open = cx.listener(move |this, _: &(), window, cx| {
            this.open_desk_popup(popup, window, cx);
        });
        let bridge = bridge.hover(|style| style.bg(faded(theme::PRIMARY, 0.08)));
        pressable(bridge, None, Some(std::rc::Rc::new(open))).into_any_element()
    }

    /// This PC while it is in no room.
    fn alone(&self, pc: &PcViewModel) -> Div {
        let bar = display_bar(Icon::Display, "Waiting for a room", false);
        card_frame(pc)
            .w_full()
            .max_w(space(WIDEST_CARD))
            .child(card_head(pc))
            .child(display_box(pc).child(bar))
            .child(code(pc.id.clone()))
    }

    /// One PC: its name, its display with whoever's cursor is there, and what may go
    /// there. The host drags it, or presses it (Enter, Space) to put another PC here.
    fn desk_card(
        &self,
        slot: &SlotView,
        pc: Option<&PcViewModel>,
        shown: usize,
        editable: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let index = slot.index;
        let Some(pc) = pc else {
            return self.empty_place(index, editable, cx);
        };
        let dragged = cx.has_active_drag() && self.linear_dragging == Some(index);
        let over = self.drop_over == Some(DropSpot::Pc(pc.device));
        let bar = match (pc.takes_files, slot.monitors.len()) {
            (_, 2..) => displays_drawn(&slot.monitors).into_any_element(),
            (true, _) if over => display_bar(Icon::Drop, "Let go to send", true)
                .bg(faded(theme::PRIMARY, 0.18))
                .into_any_element(),
            (true, _) => display_bar(Icon::Drop, "Ready for drop", true).into_any_element(),
            (false, _) => display_bar(Icon::Display, "Primary display", false).into_any_element(),
        };
        let shown_there = display_box(pc)
            .children(edge_lights(&slot.monitors))
            .child(bar);
        let foot = apart(theme::SM)
            .child(code(pc.id.clone()))
            .child(if pc.is_self {
                note(slot.edges.clone()).truncate()
            } else {
                allowed(&pc.toggles)
            });
        let card = card_frame(pc)
            .id(("desk-card", index))
            .flex_1()
            .min_w(space(NARROWEST_CARD))
            .max_w(space(WIDEST_CARD))
            .when(over, |card| card.border_color(color(theme::PRIMARY)))
            .when(dragged, |card| card.opacity(0.4))
            .child(self.drop_spot(DropSpot::Pc(pc.device)))
            .child(card_head(pc))
            .child(shown_there)
            .child(foot);
        if !editable || shown < 2 {
            return card.into_any_element();
        }
        self.movable(card, index, shown, pc.name.clone(), cx)
            .into_any_element()
    }

    /// Lets the host drag a card, or press it.
    fn movable(
        &self,
        card: Stateful<Div>,
        index: usize,
        shown: usize,
        name: String,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let open = cx.listener(move |this, _: &(), window, cx| {
            this.open_desk_popup(DeskPopup::Place(index), window, cx);
        });
        let moved = cx.listener(move |this, event: &DragMoveEvent<CardDrag>, _window, cx| {
            let center = f32::from(event.bounds.center().x);
            let pointer = f32::from(event.event.position.x);
            let from = event.drag(cx).index;
            this.on_card_drag(index, shown, (center, pointer), from, cx);
        });
        let card = card
            .role(Role::Button)
            .aria_label(format!("{name}, place {}", index + 1));
        pressable(card, None, Some(std::rc::Rc::new(open)))
            .hover(|style| style.border_color(faded(theme::PRIMARY, 0.55)))
            .on_drag_move(moved)
            .on_drag(
                CardDrag {
                    index,
                    name: name.into(),
                },
                |drag, _offset, _window, cx| {
                    let name = drag.name.clone();
                    cx.new(|_| CardGhost { name })
                },
            )
    }

    /// A place where no PC stands.
    fn empty_place(&self, index: usize, editable: bool, cx: &mut Context<Self>) -> AnyElement {
        let place = column(theme::SM)
            .id(("desk-card", index))
            .flex_1()
            .min_w(space(NARROWEST_CARD))
            .max_w(space(WIDEST_CARD))
            .items_center()
            .justify_center()
            .p(space(theme::LG))
            .rounded(space(theme::RADIUS_XL))
            .border_1()
            .border_dashed()
            .border_color(color(theme::OUTLINE_VARIANT))
            .child(note("Nobody stands here"));
        if !editable {
            return place.into_any_element();
        }
        let open = cx.listener(move |this, _: &(), window, cx| {
            this.open_desk_popup(DeskPopup::Place(index), window, cx);
        });
        let place = place.child(note("Choose a PC").text_color(color(theme::PRIMARY)));
        pressable(place, None, Some(std::rc::Rc::new(open))).into_any_element()
    }

    /// Card `index` of `shown` stands around `center` while the card from
    /// place `from` is dragged to `pointer`: the marker goes to the gap
    /// between the cards left and right of the pointer. Next to where it
    /// came from there is nothing to mark.
    fn on_card_drag(
        &mut self,
        index: usize,
        shown: usize,
        (center, pointer): (f32, f32),
        from: usize,
        cx: &mut Context<Self>,
    ) {
        self.card_centers[index] = center;
        let gap = self.card_centers[..shown]
            .iter()
            .filter(|center| **center < pointer)
            .count();
        let gap = (gap != from && gap != from + 1).then_some(gap);
        // Every card is asked in turn; only the last one has them all.
        if index + 1 == shown && (self.linear_insert_at, self.linear_dragging) != (gap, Some(from))
        {
            self.linear_insert_at = gap;
            self.linear_dragging = Some(from);
            cx.notify();
        }
    }

    /// Opens something over the desk and moves the focus into it.
    fn open_desk_popup(&mut self, popup: DeskPopup, window: &mut Window, cx: &mut Context<Self>) {
        self.desk_popup = Some(popup);
        let focus = self.modal_focus.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Closes it and hands the focus back to the page.
    fn close_desk_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.desk_popup = None;
        let focus = self.focus_handle.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    /// What is open over the desk. It closes when what it is about is gone.
    pub(crate) fn render_desk_popup(&mut self, cx: &mut Context<Self>) -> Option<Modal> {
        let popup = self.desk_popup?;
        let view = self.linear.view();
        let modal = match popup {
            _ if !view.editable => None,
            DeskPopup::Place(index) => self.place_popup(&view, index, cx),
            DeskPopup::Bridge(pair) => self.bridge_popup(&view, pair, cx),
        };
        if modal.is_none() {
            self.desk_popup = None;
        }
        modal
    }

    /// Which PC stands at a place.
    fn place_popup(
        &self,
        view: &LinearView,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<Modal> {
        let here = view.slots.get(index)?.device;
        let pick = |id: (&'static str, usize), label: String, choice: SlotChoice, now: bool| {
            choice_button(id, label, now).on_press(cx.listener(move |this, _: &(), window, cx| {
                let out = this.linear.set_slot(index, choice);
                this.apply_editor_outputs(out, cx);
                this.close_desk_popup(window, cx);
            }))
        };
        let mut list = column(theme::SM);
        for (i, row) in view.devices.iter().enumerate() {
            let notes = [
                (row.is_self, " · this PC"),
                (row.is_host, " · host"),
                (!row.online, " · offline"),
            ];
            let notes = notes.into_iter().filter(|(applies, _)| *applies);
            let label = notes.fold(row.name.clone(), |label, (_, note)| label + note);
            let choice = SlotChoice::Device(row.device);
            list = list.child(pick(("place", i), label, choice, here == Some(row.device)));
        }
        let nobody = "Leave this place empty".to_owned();
        list = list.child(pick(
            ("place-empty", 0),
            nobody,
            SlotChoice::Empty,
            here.is_none(),
        ));
        let title = format!("Place {} on the desk", index + 1);
        Some(self.desk_modal(title, "Cancel", cx).child(list))
    }

    /// Where the cursor crosses between two PCs.
    fn bridge_popup(
        &self,
        view: &LinearView,
        pair: usize,
        cx: &mut Context<Self>,
    ) -> Option<Modal> {
        let bridge = view.pairs.iter().find(|p| p.pair == pair)?;
        let modal = self
            .desk_modal("Where the cursor crosses".to_owned(), "Done", cx)
            .width(560.0)
            .child(self.bridge_end(pair, PairEnd::Left, &bridge.left, cx))
            .child(self.bridge_end(pair, PairEnd::Right, &bridge.right, cx));
        Some(modal.child(note(
            "It counts once you press \"Save layout\" on the page.",
        )))
    }

    /// One end of a bridge: the side and the display, and what is wrong with them.
    fn bridge_end(&self, pair: usize, end: PairEnd, view: &EndView, cx: &mut Context<Self>) -> Div {
        let at = pair * 2 + end as usize;
        let mut sides = line(theme::SM).flex_wrap();
        for (i, side) in [Side::Left, Side::Right, Side::Top, Side::Bottom]
            .into_iter()
            .enumerate()
        {
            let button = choice_button(("side", at * 4 + i), side_name(side), view.side == side);
            sides = sides.child(button.on_press(cx.listener(move |this, _: &(), _, cx| {
                let out = this.linear.set_end_side(pair, end, side);
                this.apply_editor_outputs(out, cx);
            })));
        }
        let mut displays = line(theme::SM).flex_wrap();
        for (i, (monitor, label)) in view.monitors.iter().enumerate() {
            let chosen = view.monitor.as_ref() == Some(monitor);
            let monitor = monitor.clone();
            let button = choice_button(("display", at * 16 + i), label.clone(), chosen);
            displays = displays.child(button.on_press(cx.listener(move |this, _: &(), _, cx| {
                let out = this.linear.set_end_monitor(pair, end, monitor.clone());
                this.apply_editor_outputs(out, cx);
            })));
        }
        let what = match end {
            PairEnd::Left => format!("The cursor leaves {} on this side", view.name),
            PairEnd::Right => format!("and comes in to {} from this side", view.name),
        };
        column(theme::SM)
            .p(space(theme::MD))
            .rounded(space(theme::RADIUS_LG))
            .bg(color(theme::SURFACE_HIGH))
            .child(div().label_lg().child(said(what)))
            .child(sides)
            .when(!view.monitors.is_empty(), |end| {
                end.child(note("On which of its displays")).child(displays)
            })
            .children(view.warning.clone().map(trouble))
    }

    /// A dialog over the desk with one button that closes it.
    fn desk_modal(&self, title: String, close: &'static str, cx: &mut Context<Self>) -> Modal {
        Modal::new("desk-popup", title, &self.modal_focus)
            .button(
                Button::new("desk-popup-close", close)
                    .variant(ButtonVariant::Secondary)
                    .on_press(cx.listener(|this, _: &(), window, cx| {
                        this.close_desk_popup(window, cx);
                    })),
            )
            .on_cancel(cx.listener(|this, _: &(), window, cx| {
                this.close_desk_popup(window, cx);
            }))
    }
}

/// One of several things to choose; the one that is chosen stands out.
fn choice_button(
    id: (&'static str, usize),
    label: impl Into<SharedString>,
    chosen: bool,
) -> Button {
    Button::new(id, label).small().variant(if chosen {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Secondary
    })
}

/// The card of a PC. This one is lit.
fn card_frame(pc: &PcViewModel) -> Div {
    column(theme::MD)
        .relative()
        .p(space(20.0))
        .rounded(space(theme::RADIUS_XL))
        .border_1()
        .border_color(theme::hairline())
        .bg(color(theme::SURFACE_HIGH))
        .shadow(if pc.is_self {
            theme::active_shadow()
        } else {
            theme::card_shadow()
        })
}

/// A PC's name and what it is.
fn card_head(pc: &PcViewModel) -> Div {
    let name = line(theme::SM)
        .max_w_full()
        .min_w_0()
        .child(dot(12.0, pc.tone))
        .child(div().title_lg().truncate().child(said(pc.name.clone())));
    let state = if pc.is_self {
        chip(theme::PRIMARY_CONTAINER, theme::ON_PRIMARY_CONTAINER)
    } else {
        tone_chip(pc.tone).when(pc.tone == Tone::Good, |state| {
            state.child(Icon::Connected.draw(14.0, theme::ON_SECONDARY_CONTAINER))
        })
    };
    apart(theme::SM)
        .flex_wrap()
        .child(name)
        .child(state.child(said(pc.state)))
}

/// The display of a PC: how large it is, and whose cursor is there or where the PC is.
fn display_box(pc: &PcViewModel) -> Div {
    let mut there = line(theme::SM).flex_wrap().justify_end();
    for cursor in &pc.cursors {
        let (text, hex) = match cursor {
            CursorHere::Mine => ("Cursor here".to_owned(), theme::ONLINE),
            CursorHere::From(name) => (format!("{name}'s cursor"), theme::PRIMARY),
        };
        let cursor = line(theme::XS)
            .label_md()
            .text_color(color(hex))
            .child(Icon::Cursor.draw(14.0, hex))
            .child(said(text));
        there = there.child(cursor);
    }
    if pc.cursors.is_empty() {
        there = there.children(pc.address.clone().map(code));
    }
    let head = apart(theme::SM)
        .flex_wrap()
        .child(code(pc.displays.clone()))
        .child(there);
    column(theme::MD)
        .relative()
        .justify_between()
        .flex_1()
        .min_h(space(116.0))
        .p(space(theme::MD))
        .rounded(space(theme::RADIUS_LG))
        .border_1()
        .border_color(theme::hairline())
        .bg(color(theme::SURFACE_CONTAINER))
        .child(head)
}

/// What fills the only display of a PC.
fn display_bar(icon: Icon, text: &'static str, for_drops: bool) -> Div {
    let ink = if for_drops {
        theme::ON_SURFACE
    } else {
        theme::ON_SURFACE_VARIANT
    };
    let hex = if for_drops { theme::PRIMARY } else { ink };
    let bar = line(theme::SM)
        .label_md()
        .h(space(48.0))
        .px(space(12.0))
        .rounded(space(theme::RADIUS_MD))
        .border_1()
        .bg(color(theme::SURFACE_HIGHEST))
        .text_color(color(ink))
        .child(icon.draw(16.0, hex))
        .child(div().truncate().child(said(text)));
    if for_drops {
        bar.justify_center()
            .border_dashed()
            .border_color(faded(theme::PRIMARY, 0.45))
    } else {
        bar.border_color(theme::hairline())
    }
}

/// Light along the edges of the only display that the cursor crosses, red where
/// something is in the way.
fn edge_lights(monitors: &[MonitorView]) -> Vec<Div> {
    let [only] = monitors else {
        return Vec::new();
    };
    let lights = only.used.iter().map(|(side, works)| {
        let hex = if *works { theme::SYNCING } else { theme::ERROR };
        edge_light(*side, theme::RADIUS_LG, hex)
    });
    lights.collect()
}

/// One of them, on the edge of what it is put into, short of its round corners.
fn edge_light(side: Side, corner: f32, hex: u32) -> Div {
    let light = div()
        .absolute()
        .rounded_full()
        .bg(color(hex))
        .shadow(theme::glow(hex));
    let (out, corner) = (space(-1.0), space(corner));
    match side {
        Side::Left | Side::Right => {
            let light = light.top(corner).bottom(corner).w(space(EDGE));
            if side == Side::Left {
                light.left(out)
            } else {
                light.right(out)
            }
        }
        Side::Top | Side::Bottom => {
            let light = light.left(corner).right(corner).h(space(EDGE));
            if side == Side::Top {
                light.top(out)
            } else {
                light.bottom(out)
            }
        }
    }
}

/// Several displays as they stand beside each other, numbered, each with its lights.
fn displays_drawn(monitors: &[MonitorView]) -> Div {
    let frame = div().flex().justify_center().w_full();
    let Some(first) = monitors.first() else {
        return frame;
    };
    let shape = first.box_px.0 as f32 / (first.box_px.1 as f32).max(1.0);
    let mut all = div()
        .relative()
        .h(space(DISPLAYS_HIGH))
        .w(space(DISPLAYS_HIGH * shape))
        .max_w_full();
    for monitor in monitors {
        let display = div()
            .absolute()
            .left(gpui::relative(monitor.x))
            .top(gpui::relative(monitor.y))
            .w(gpui::relative(monitor.w))
            .h(gpui::relative(monitor.h))
            .p(space(1.0));
        let face = div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size_full()
            .label_md()
            .rounded(space(theme::RADIUS_SM))
            .border_1()
            .border_color(color(theme::OUTLINE_VARIANT))
            .bg(color(if monitor.primary {
                theme::SURFACE_HIGHEST
            } else {
                theme::SURFACE_HIGH
            }))
            .text_color(color(theme::ON_SURFACE_VARIANT))
            .child(monitor.number.to_string());
        let lights = monitor.used.iter().map(|(side, works)| {
            let hex = if *works { theme::SYNCING } else { theme::ERROR };
            edge_light(*side, theme::RADIUS_SM, hex)
        });
        all = all.child(display.child(face.children(lights)));
    }
    frame.child(all)
}

/// What may go between this PC and another one.
pub(super) fn allowed(toggles: &[PermissionToggle]) -> Div {
    let icons = toggles.iter().map(|toggle| {
        let icon = match toggle.kind {
            PermissionKind::Control => Icon::Mouse,
            PermissionKind::Clipboard => Icon::Clipboard,
            PermissionKind::Files => Icon::Files,
            PermissionKind::Windows => Icon::Window,
        };
        icon.draw(
            16.0,
            if toggle.enabled {
                theme::PRIMARY
            } else {
                theme::OUTLINE_VARIANT
            },
        )
    });
    line(6.0).flex_none().children(icons)
}

/// A side's name.
fn side_name(side: Side) -> &'static str {
    match side {
        Side::Left => "Left",
        Side::Right => "Right",
        Side::Top => "Top",
        Side::Bottom => "Bottom",
    }
}

/// What to do when there is nobody else on the desk yet.
pub(super) fn desk_hint(view: &LinearView, vm: &WorkspaceViewModel) -> Option<Div> {
    // Without a room, the card for that says what to do.
    let text = view.empty_hint.clone().filter(|_| vm.room.is_some());
    text.map(hint)
}
