//! The screen layout page (spec §1.10): the room's PCs in a row, drawn
//! as cards with their monitors to scale, and below them one line per
//! pair of neighbours saying where the cursor crosses.
//!
//! The host drags the cards into order and picks sides and monitors in
//! small modal pickers built from [`Modal`] plus rows of buttons (there
//! is no dropdown widget). Everything it does stays in the
//! [`LinearEditor`](yoink_ui_model::LinearEditor)'s draft until Save.
//! Members see the same page read-only and reload it with Refresh.
//!
//! The whole page takes a drop. GPUI tells every element with a drag
//! listener about every pointer move, not only the hovered one, so each
//! card reports where it is and the gap follows from all of them.

use gpui::{
    AnyElement, ClickEvent, Context, Div, DragMoveEvent, IntoElement, SharedString, Stateful,
    Window, div, prelude::*, px,
};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{
    EditorOutput, EndView, LinearView, MonitorView, PairEnd, PairView, SLOT_COUNT, SaveState, Side,
    SlotChoice, SlotView, active_modal_from_snapshot, notice_banners,
};

use super::{badge, error_text, muted};
use crate::app::YoinkView;
use crate::state::TopologyPopup;
use crate::ui::keys::{Activate, Confirm, PRESSABLE_CONTEXT};
use crate::ui::theme::{self, color, color_alpha, space};
use crate::ui::{Button, ButtonVariant, Modal};

/// Height of a PC's card.
const CARD_HEIGHT: f32 = 212.0;
/// Room for a card's monitors with up to three PCs in the row …
const MONITORS_LARGE: (f32, f32) = (190.0, 112.0);
/// … and with more.
const MONITORS_SMALL: (f32, f32) = (116.0, 84.0);
/// Thickness of the bar marking an edge the cursor crosses.
const EDGE_BAR: f32 = 5.0;

/// The drag payload a card carries: its slot and its PC's name.
#[derive(Clone)]
struct SlotDrag {
    index: usize,
    name: SharedString,
}

/// What follows the cursor during a drag.
struct SlotGhost {
    name: SharedString,
}

impl Render for SlotGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(space(theme::SPACE_6))
            .py(space(theme::SPACE_4))
            .rounded(space(theme::RADIUS * 2.0))
            .border_2()
            .border_color(color(theme::ACCENT))
            .bg(color(theme::SURFACE_RAISED))
            .text_color(color(theme::TEXT))
            .opacity(0.9)
            .child(self.name.clone())
    }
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

    /// The page: a toolbar over the cards and the crossings, with
    /// messages floating over the bottom so that nothing moves under a
    /// drag.
    pub(crate) fn render_topology(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = self.linear.view();
        // A drag that ended outside the page leaves no drop.
        if !cx.has_active_drag() {
            self.linear_insert_at = None;
        }
        // A real dialog (join request, reset, …) pre-empts the picker:
        // it renders over the page and takes focus, so the picker would
        // sit open but unreachable underneath.
        if self.topology_popup_stale(&view)
            || active_modal_from_snapshot(snapshot, self.code_prompt.visible_target()).is_some()
        {
            self.topology_popup = None;
        }

        let mut scene = div()
            .id("layout-scene")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_focus(&self.topology_focus)
            .flex()
            .flex_col()
            .gap(space(theme::SPACE_6))
            .p(space(theme::SPACE_6));
        if view.editable {
            scene = scene
                .can_drop(|value, _, _| value.is::<SlotDrag>())
                .on_drop(cx.listener(|this, drag: &SlotDrag, _window, cx| {
                    if let Some(gap) = this.linear_insert_at.take() {
                        let out = this.linear.move_slot(drag.index, gap);
                        this.apply_editor_outputs(out, cx);
                    }
                    cx.notify();
                }));
        }
        let scene = scene
            .when_some(view.empty_hint.clone(), |col, hint| col.child(muted(hint)))
            .child(self.layout_row(&view, cx))
            .when(!view.pairs.is_empty(), |col| {
                col.child(self.layout_crossings(&view, cx))
            });

        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.layout_toolbar(&view, cx))
            .child(scene)
            .children(self.layout_messages(snapshot, cx))
            .children(self.render_topology_picker(&view, cx))
            .into_any_element()
    }

    /// Title, hint and the role's buttons. Save stays pressable while
    /// something is in the way: pressing it says what.
    fn layout_toolbar(&self, view: &LinearView, cx: &mut Context<Self>) -> Div {
        let bar = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(space(theme::SPACE_3))
            .px(space(theme::SPACE_6))
            .py(space(theme::SPACE_3))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(div().text_lg().child("Screen layout"));
        if !view.editable {
            return bar
                .child(muted("Only the host can change this"))
                .child(div().flex_1())
                .when(
                    self.editor_state.revision > self.linear.shown_revision(),
                    |bar| bar.child(muted("A newer layout is available")),
                )
                .child(
                    Button::new("layout-refresh", "Refresh")
                        .variant(ButtonVariant::Secondary)
                        .on_press(cx.listener(|this, _: &(), _, cx| {
                            this.linear.sync(&this.editor_state);
                            cx.notify();
                        })),
                );
        }
        bar.child(muted("Drag the PCs into the order they stand on your desk"))
            .child(div().flex_1())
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
                Button::new("layout-save", "Save")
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

    /// The cards, filling the page's width, with a joint before, between
    /// and after them.
    fn layout_row(&self, view: &LinearView, cx: &mut Context<Self>) -> Div {
        let occupied = view.slots.iter().rposition(|slot| slot.device.is_some());
        let shown = view
            .devices
            .len()
            .max(occupied.map_or(0, |last| last + 1))
            .clamp(1, SLOT_COUNT);
        let mut row = div()
            .flex()
            .flex_shrink_0()
            .w_full()
            .justify_center()
            .pt(space(theme::SPACE_4));
        for slot in view.slots.iter().take(shown) {
            row = row
                .child(self.layout_joint(view, slot.index, shown))
                .child(self.layout_card(slot, shown, view.editable, cx));
        }
        row.child(self.layout_joint(view, shown, shown))
    }

    /// The space at gap `gap` of the row: the line joining two linked
    /// PCs, or the marker where a dragged card would land.
    fn layout_joint(&self, view: &LinearView, gap: usize, shown: usize) -> Div {
        let pair = view.pairs.iter().find(|pair| pair.pair + 1 == gap);
        let inner = gap > 0 && gap < shown;
        let joint = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .w(px(if inner { 40.0 } else { 16.0 }))
            .h(px(CARD_HEIGHT));
        if self.linear_insert_at == Some(gap) {
            let marker = div().w(px(6.0)).h_full().rounded(px(3.0));
            return joint.child(marker.bg(color(theme::ACCENT)));
        }
        joint.when_some(pair, |joint, pair| {
            let broken = pair.left.warning.is_some() || pair.right.warning.is_some();
            let line = if broken {
                theme::DANGER
            } else if pair.active {
                theme::ACCENT
            } else {
                theme::BORDER
            };
            joint.child(div().h(px(3.0)).w_full().bg(color(line)))
        })
    }

    /// One PC's card: its monitors, name and badges. The host drags it,
    /// or clicks it (Enter, Space) to put another PC there.
    fn layout_card(
        &self,
        slot: &SlotView,
        shown: usize,
        editable: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let index = slot.index;
        let taken = slot.device.is_some();
        let room = if shown > 3 {
            MONITORS_SMALL
        } else {
            MONITORS_LARGE
        };
        let dragged = cx.has_active_drag() && self.linear_dragging == Some(index);
        let mut badges = div()
            .flex()
            .flex_wrap()
            .justify_center()
            // Also without any, so that all names stand on one line.
            .min_h(px(24.0))
            .gap(space(theme::SPACE_1));
        if slot.is_self {
            badges = badges.child(badge("This PC", true));
        }
        if slot.is_host {
            badges = badges.child(badge("Host", true));
        }
        if taken && !slot.online {
            badges = badges.child(badge("Offline", false));
        }
        let card = div()
            .id(("layout-card", index))
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(space(theme::SPACE_2))
            .min_w(px(130.0))
            .max_w(px(300.0))
            .h(px(CARD_HEIGHT))
            .p(space(theme::SPACE_2))
            .rounded(space(theme::RADIUS * 2.0))
            .border_2()
            .border_color(color(if slot.is_self {
                theme::ACCENT
            } else {
                theme::BORDER
            }))
            .bg(color(theme::SURFACE))
            .when(dragged, |card| card.opacity(0.4))
            .child(layout_monitors(&slot.monitors, room))
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_center()
                    .text_color(color(if taken && slot.online {
                        theme::TEXT
                    } else {
                        theme::TEXT_MUTED
                    }))
                    .child(slot.name.clone().unwrap_or_else(|| "Empty".to_owned())),
            )
            .child(badges)
            .when(!taken && editable, |card| {
                card.child(muted("Click to pick a PC"))
            });
        if !editable {
            return card;
        }
        let open = cx.listener(move |this, _: &(), window, cx| {
            this.open_topology_popup(TopologyPopup::Slot(index), window, cx);
        });
        let open = std::rc::Rc::new(open);
        let (on_confirm, on_activate) = (open.clone(), open.clone());
        let card = card
            .cursor_pointer()
            .hover(|style| style.bg(color(theme::SURFACE_RAISED)))
            .tab_index(0)
            .key_context(PRESSABLE_CONTEXT)
            .focus(theme::focus_ring)
            .on_click(move |_: &ClickEvent, window, cx| open(&(), window, cx))
            .on_action(move |_: &Confirm, window, cx| on_confirm(&(), window, cx))
            .on_action(move |_: &Activate, window, cx| on_activate(&(), window, cx))
            .on_drag_move(cx.listener(
                move |this, event: &DragMoveEvent<SlotDrag>, _window, cx| {
                    let center = event.bounds.center().x;
                    let pointer = event.event.position.x;
                    let from = event.drag(cx).index;
                    this.on_card_drag(
                        index,
                        shown,
                        f32::from(center),
                        f32::from(pointer),
                        from,
                        cx,
                    );
                },
            ));
        if !taken {
            return card;
        }
        let name: SharedString = slot.name.clone().unwrap_or_default().into();
        card.on_drag(SlotDrag { index, name }, |drag, _offset, _window, cx| {
            let name = drag.name.clone();
            cx.new(|_| SlotGhost { name })
        })
    }

    /// Card `index` of `shown` stands around `center` while the card from
    /// slot `from` is dragged to `pointer`: the marker goes to the gap
    /// between the cards left and right of the pointer. Next to where it
    /// came from there is nothing to mark.
    fn on_card_drag(
        &mut self,
        index: usize,
        shown: usize,
        center: f32,
        pointer: f32,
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

    /// One line per pair of neighbours: which edges the cursor uses.
    fn layout_crossings(&self, view: &LinearView, cx: &mut Context<Self>) -> Div {
        let mut list = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(space(theme::SPACE_2))
            .child(div().child("Where the cursor crosses"));
        for pair in &view.pairs {
            list = list.child(self.layout_crossing(pair, view.editable, cx));
        }
        list
    }

    /// The line for one pair.
    fn layout_crossing(&self, pair: &PairView, editable: bool, cx: &mut Context<Self>) -> Div {
        let broken = pair.left.warning.is_some() || pair.right.warning.is_some();
        let state = if broken {
            error_text("Can't work like this")
        } else if pair.active {
            muted("Connected")
        } else {
            muted(if editable {
                "Not saved yet"
            } else {
                "Not connected yet"
            })
        };
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_start()
            .gap(space(theme::SPACE_4))
            .px(space(theme::SPACE_4))
            .py(space(theme::SPACE_3))
            .rounded(space(theme::RADIUS))
            .border_1()
            .border_color(color(if broken { theme::DANGER } else { theme::BORDER }))
            .bg(color(theme::SURFACE));
        for (end, view) in [(PairEnd::Left, &pair.left), (PairEnd::Right, &pair.right)] {
            if end == PairEnd::Right {
                let arrow = div().h(space(theme::CONTROL_HEIGHT)).flex().items_center();
                row = row.child(arrow.text_color(color(theme::TEXT_MUTED)).child("↔"));
            }
            row = row.child(self.layout_end(pair.pair, end, view, editable, cx));
        }
        row.child(div().flex_1())
            .child(state.h(space(theme::CONTROL_HEIGHT)).flex().items_center())
    }

    /// One end of a pair: "NAME exits [Right] [Monitor 1]", with the
    /// problem below when it cannot be used.
    fn layout_end(
        &self,
        pair: usize,
        end: PairEnd,
        view: &EndView,
        editable: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let (verb, end_index) = match end {
            PairEnd::Left => ("exits", 0),
            PairEnd::Right => ("enters", 1),
        };
        let monitor = view
            .monitors
            .iter()
            .find(|(id, _)| view.monitor.as_ref() == Some(id))
            .map(|(_, label)| label.clone());
        let id = pair * 2 + end_index;
        let picker = |id: (&'static str, usize), label: String, popup: TopologyPopup| {
            if !editable {
                return muted(label).into_any_element();
            }
            Button::new(id, format!("{label} ▾"))
                .variant(ButtonVariant::Secondary)
                .on_press(cx.listener(move |this, _: &(), window, cx| {
                    this.open_topology_popup(popup, window, cx);
                }))
                .into_any_element()
        };
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(space(theme::CONTROL_HEIGHT))
            .gap(space(theme::SPACE_2))
            .child(div().text_sm().child(format!("{} {verb}", view.name)))
            .child(picker(
                ("end-side", id),
                side_label(view.side).to_owned(),
                TopologyPopup::Side { pair, end },
            ))
            .when(!view.monitors.is_empty(), |row| {
                row.child(picker(
                    ("end-monitor", id),
                    monitor.unwrap_or_else(|| "Monitor".to_owned()),
                    TopologyPopup::Monitor { pair, end },
                ))
            });
        div()
            .flex()
            .flex_col()
            .gap(space(theme::SPACE_1))
            .child(controls)
            .when_some(view.warning.clone(), |col, warning| {
                col.child(error_text(warning))
            })
    }

    /// Notices and the snackbar, floating over the bottom of the page.
    fn layout_messages(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Option<Div> {
        let banners = notice_banners(snapshot);
        if banners.is_empty() && self.snackbar.is_none() {
            return None;
        }
        let snackbar = self.snackbar.as_ref().map(|snackbar| {
            div()
                .px(space(theme::SPACE_4))
                .py(space(theme::SPACE_3))
                .rounded(space(theme::RADIUS))
                .border_l_4()
                .border_color(color(theme::DANGER))
                .bg(color(theme::SURFACE_RAISED))
                .text_sm()
                .child(snackbar.text.clone())
        });
        Some(
            div()
                .absolute()
                .bottom(space(theme::SPACE_6))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px(space(theme::SPACE_6))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(space(theme::SPACE_2))
                        .w_full()
                        .max_w(px(680.0))
                        .shadow_lg()
                        .when(!banners.is_empty(), |col| {
                            col.child(self.render_banners(&banners, cx))
                        })
                        .children(snackbar),
                ),
        )
    }

    /// Whether the open picker no longer matches the draft (the pair
    /// broke, or the device dropped to one monitor).
    fn topology_popup_stale(&self, view: &LinearView) -> bool {
        match self.topology_popup {
            None => false,
            Some(_) if !view.editable => true,
            Some(TopologyPopup::Slot(index)) => index >= view.slots.len(),
            Some(TopologyPopup::Side { pair, end }) => picked_end(view, pair, end).is_none(),
            Some(TopologyPopup::Monitor { pair, end }) => {
                picked_end(view, pair, end).is_none_or(|end| end.monitors.is_empty())
            }
        }
    }

    /// Opens a picker pop-up and moves focus into it.
    fn open_topology_popup(
        &mut self,
        popup: TopologyPopup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.topology_popup = Some(popup);
        let focus = self.modal_focus.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Closes the picker pop-up and hands focus back to the scene.
    fn close_topology_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.topology_popup = None;
        let focus = self.topology_focus.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    /// A picker's row: `apply` changes the draft and the picker closes.
    fn pick(
        id: (&'static str, usize),
        label: impl Into<SharedString>,
        current: bool,
        cx: &mut Context<Self>,
        apply: impl Fn(&mut Self) -> Vec<EditorOutput> + 'static,
    ) -> Button {
        Button::new(id, label)
            .variant(if current {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            })
            .on_press(cx.listener(move |this, _: &(), window, cx| {
                let out = apply(this);
                this.apply_editor_outputs(out, cx);
                this.close_topology_popup(window, cx);
            }))
    }

    /// The open picker's modal: rows of buttons for the devices, sides
    /// or monitors on offer. `None` when no picker is open.
    fn render_topology_picker(
        &mut self,
        view: &LinearView,
        cx: &mut Context<Self>,
    ) -> Option<Modal> {
        let mut list = div().flex().flex_col().gap(space(theme::SPACE_2));
        let title = match self.topology_popup? {
            TopologyPopup::Slot(index) => {
                let here = view.slots.get(index)?.device;
                for (i, row) in view.devices.iter().enumerate() {
                    let device = row.device;
                    let mut label = row.name.clone();
                    for (applies, note) in [
                        (row.is_self, "this PC"),
                        (row.is_host, "host"),
                        (!row.online, "offline"),
                    ] {
                        if applies {
                            label.push_str(" · ");
                            label.push_str(note);
                        }
                    }
                    let current = here == Some(device);
                    list = list.child(Self::pick(
                        ("pick-pc", i),
                        label,
                        current,
                        cx,
                        move |this| this.linear.set_slot(index, SlotChoice::Device(device)),
                    ));
                }
                let empty = Self::pick(
                    ("pick-empty", 0),
                    "Empty",
                    here.is_none(),
                    cx,
                    move |this| this.linear.set_slot(index, SlotChoice::Empty),
                );
                list = list.child(empty);
                format!("Place {}", index + 1)
            }
            TopologyPopup::Side { pair, end } => {
                let now = picked_end(view, pair, end)?;
                for (i, side) in [Side::Left, Side::Right, Side::Top, Side::Bottom]
                    .into_iter()
                    .enumerate()
                {
                    let current = now.side == side;
                    list = list.child(Self::pick(
                        ("pick-side", i),
                        side_label(side),
                        current,
                        cx,
                        move |this| this.linear.set_end_side(pair, end, side),
                    ));
                }
                match end {
                    PairEnd::Left => format!("The cursor exits {} on the", now.name),
                    PairEnd::Right => format!("The cursor enters {} on the", now.name),
                }
            }
            TopologyPopup::Monitor { pair, end } => {
                let now = picked_end(view, pair, end)?;
                for (i, (monitor, label)) in now.monitors.iter().enumerate() {
                    let current = now.monitor.as_ref() == Some(monitor);
                    let monitor = monitor.clone();
                    list = list.child(Self::pick(
                        ("pick-monitor", i),
                        label.clone(),
                        current,
                        cx,
                        move |this| this.linear.set_end_monitor(pair, end, monitor.clone()),
                    ));
                }
                format!("{}'s monitor", now.name)
            }
        };
        let cancel = cx.listener(|this, _: &(), window, cx| {
            this.close_topology_popup(window, cx);
        });
        Some(
            Modal::new("layout-picker", title, &self.modal_focus)
                .child(list)
                .button(
                    Button::new("layout-picker-cancel", "Cancel")
                        .variant(ButtonVariant::Secondary)
                        .on_press(cx.listener(|this, _: &(), window, cx| {
                            this.close_topology_popup(window, cx);
                        })),
                )
                .on_cancel(cancel),
        )
    }
}

/// The end a picker is open for.
fn picked_end(view: &LinearView, pair: usize, end: PairEnd) -> Option<&EndView> {
    let pair = view.pairs.iter().find(|p| p.pair == pair)?;
    Some(match end {
        PairEnd::Left => &pair.left,
        PairEnd::Right => &pair.right,
    })
}

/// A PC's monitors to scale inside `room`, numbered when there are
/// several. A bar marks each edge the cursor crosses, red where another
/// monitor is in the way.
fn layout_monitors(monitors: &[MonitorView], room: (f32, f32)) -> Div {
    let frame = div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(px(room.1));
    let Some(first) = monitors.first() else {
        return frame;
    };
    let (box_w, box_h) = (first.box_px.0 as f32, first.box_px.1 as f32);
    let scale = (room.0 / box_w).min(room.1 / box_h);
    let (w, h) = (box_w * scale, box_h * scale);
    let mut desk = div().relative().w(px(w)).h(px(h));
    for monitor in monitors {
        let mut tile = div()
            .absolute()
            .left(px(monitor.x * w))
            .top(px(monitor.y * h))
            .w(px(monitor.w * w))
            .h(px(monitor.h * h))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.0))
            .border_1()
            .border_color(color(theme::TEXT_MUTED))
            .bg(if monitor.primary {
                color(theme::SURFACE_RAISED)
            } else {
                color(theme::BG)
            })
            .text_sm()
            .text_color(color(theme::TEXT_MUTED));
        if monitors.len() > 1 {
            tile = tile.child(monitor.number.to_string());
        }
        for (side, works) in &monitor.used {
            let bar =
                div()
                    .absolute()
                    .bg(color(if *works { theme::ACCENT } else { theme::DANGER }));
            tile = tile.child(match side {
                Side::Left => bar.left_0().top_0().h_full().w(px(EDGE_BAR)),
                Side::Right => bar.right_0().top_0().h_full().w(px(EDGE_BAR)),
                Side::Top => bar.top_0().left_0().w_full().h(px(EDGE_BAR)),
                Side::Bottom => bar.bottom_0().left_0().w_full().h(px(EDGE_BAR)),
            });
        }
        desk = desk.child(tile);
    }
    frame.bg(color_alpha(0x0000_0000)).child(desk)
}

/// A side's picker label.
fn side_label(side: Side) -> &'static str {
    match side {
        Side::Left => "Left",
        Side::Right => "Right",
        Side::Top => "Top",
        Side::Bottom => "Bottom",
    }
}
