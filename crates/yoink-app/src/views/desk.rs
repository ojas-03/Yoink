//! The desk: the screens of all PCs side by side, as large to each other as they are to the
//! eye, like in Windows' own display settings. One of them is chosen; the page says more
//! about that one below.
//!
//! Whoever may change the order drags a PC to where it stands, and the others make room at
//! once. A dialog says at which edge the cursor crosses, for desks that are not in a row.
//! All of that is up to the [`Desk`](yoink_ui_model::Desk).

use gpui::{
    AnyElement, Context, Div, DragMoveEvent, IntoElement, Pixels, Role, SharedString, Window,
    canvas, div, prelude::*, px,
};
use yoink_ui_model::{
    CursorHere, DeskPc, DeskView, EndView, MonitorView, PairEnd, PcViewModel, PcsViewModel, PeerId,
    Side,
};

use crate::app::YoinkView;
use crate::state::{Dialog, Held};
use crate::ui::button::{pressable, tip};
use crate::ui::parts::{column, line, quiet, said, small};
use crate::ui::theme::{self, Ink, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Icon, Modal};

/// How high the desk is, and what the highest screen takes of that.
const DESK_HIGH: f32 = 216.0;
const SCREENS_HIGH: f32 = 140.0;
/// Between two PCs, and beside the first and the last one.
const GAP: f32 = 4.0;
const ASIDE: f32 = 24.0;
/// There has to be room for a name.
const SMALLEST: (f32, f32) = (112.0, 64.0);

/// Which place of the row is dragged, and to which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Moving {
    from: usize,
    to: usize,
}

/// What follows the mouse meanwhile.
#[derive(Clone)]
struct Dragged {
    from: usize,
    name: SharedString,
    size: (f32, f32),
}

impl Render for Dragged {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .justify_center()
            .w(space(self.size.0))
            .h(space(self.size.1))
            .rounded(space(theme::RADIUS_CARD))
            .bg(color(Ink::ScreenHover))
            .text_color(color(Ink::Text))
            .heading()
            .shadow(theme::floating())
            .opacity(0.9)
            .child(self.name.clone())
    }
}

/// How large each PC is drawn on a desk that is `wide`.
fn sizes(pcs: &[DeskPc], wide: f32) -> Vec<(f32, f32)> {
    let gaps = GAP * pcs.len().saturating_sub(1) as f32 + 2.0 * ASIDE;
    let all: f32 = pcs.iter().map(|pc| pc.size.0).sum();
    let highest = pcs.iter().map(|pc| pc.size.1).fold(1.0, f32::max);
    let scale = (SCREENS_HIGH / highest).min((wide - gaps) / all.max(1.0));
    let size = |pc: &DeskPc| {
        let (w, h) = (pc.size.0 * scale, pc.size.1 * scale);
        (w.max(SMALLEST.0), h.max(SMALLEST.1))
    };
    pcs.iter().map(size).collect()
}

/// To which place the PC at `from` goes with the mouse at `x`, from the left end of the
/// desk. It counts where the others stood before: they would not come to rest otherwise.
fn place_at(sizes: &[(f32, f32)], wide: f32, from: usize, x: f32) -> usize {
    let row: f32 = sizes.iter().map(|size| size.0 + GAP).sum::<f32>() - GAP;
    let mut left = (wide - row) / 2.0;
    let mut place = 0;
    for (i, size) in sizes.iter().enumerate() {
        if i != from && left + size.0 / 2.0 < x {
            place += 1;
        }
        left += size.0 + GAP;
    }
    place
}

impl YoinkView {
    /// The desk, so wide.
    pub(super) fn render_desk(
        &mut self,
        view: &DeskView,
        vm: &PcsViewModel,
        chosen: PeerId,
        wide: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // A drag that ended outside the desk moves nothing.
        if !cx.has_active_drag() {
            self.moving = None;
        }
        let sizes = sizes(&view.pcs, wide);
        let mut order: Vec<usize> = (0..view.pcs.len()).collect();
        if let Some(Moving { from, to }) = self.moving.filter(|moving| moving.from < order.len()) {
            let moved = order.remove(from);
            order.insert(to.min(order.len()), moved);
        }
        let row = order.into_iter().filter_map(|place| {
            let pc = view.pcs.get(place)?;
            let about = vm.pc(pc.device)?;
            let is_chosen = about.device == chosen;
            Some(self.desk_pc(place, pc, about, sizes[place], is_chosen, view.editable, cx))
        });
        let row: Vec<AnyElement> = row.collect();
        let desk = div()
            .id("desk")
            .flex()
            .items_center()
            .justify_center()
            .gap(space(GAP))
            .h(space(DESK_HIGH))
            .overflow_hidden()
            .rounded(space(theme::RADIUS_LARGE))
            .border_1()
            .border_color(color(Ink::Line))
            .bg(color(Ink::Inset))
            .children(row);
        if !view.editable {
            return desk.into_any_element();
        }
        desk.on_drag_move(
            cx.listener(move |this, event: &DragMoveEvent<Dragged>, _, cx| {
                let from = event.drag(cx).from;
                let x = f32::from(event.event.position.x - event.bounds.left());
                let to = place_at(&sizes, event.bounds.size.width.into(), from, x);
                let moving = Some(Moving { from, to });
                if this.moving != moving {
                    this.moving = moving;
                    cx.notify();
                }
            }),
        )
        .on_drop(cx.listener(|this, _: &Dragged, _, cx| {
            if let Some(Moving { from, to }) = this.moving.take() {
                this.desk.move_to(from, to);
                this.send_desk();
            }
            cx.notify();
        }))
        .into_any_element()
    }

    /// One PC on it: its screens, its name, and the mouse if that is there.
    #[allow(clippy::too_many_arguments)]
    fn desk_pc(
        &self,
        place: usize,
        pc: &DeskPc,
        about: &PcViewModel,
        size: (f32, f32),
        chosen: bool,
        editable: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let device = about.device;
        let moves = self.moving.is_some_and(|moving| moving.from == place);
        let gets_files = self.held == Some(Held::For(device));
        let below = match (about.is_self, &about.round_trip) {
            (false, Some(time)) => time.clone(),
            _ => about.state.to_owned(),
        };
        let label = |on: Div| {
            let name = div()
                .heading()
                .max_w_full()
                .truncate()
                .child(pc.name.clone());
            let mut lines = vec![div()
                .small()
                .max_w_full()
                .truncate()
                .text_color(color(Ink::Quiet))
                .child(below.clone())
                .into_any_element()];
            if !pc.resolutions.is_empty() {
                lines.push(
                    div()
                        .small()
                        .max_w_full()
                        .truncate()
                        .text_color(color(Ink::Quiet))
                        .child(pc.resolutions.clone())
                        .into_any_element(),
                );
            }
            on.flex_col()
                .px(space(theme::SM))
                .child(name)
                .children(lines)
        };
        let edge = if chosen || gets_files {
            color(Ink::Accent)
        } else {
            gpui::transparent_black()
        };
        // Until it has said what screens it has, there is one.
        let screens: Vec<Div> = if pc.monitors.is_empty() {
            vec![label(screen(chosen, edge).size_full())]
        } else {
            let several = pc.monitors.len() > 1;
            let screens = pc.monitors.iter().map(|monitor| {
                let face = screen(chosen, edge).size_full();
                let face = if monitor.is_main {
                    label(face)
                } else {
                    face.small().child(monitor.number.to_string())
                };
                at_its_place(monitor, several).child(face)
            });
            screens.collect()
        };
        let cursor = about.cursors.first().map(|whose| {
            let (ink, text) = match whose {
                CursorHere::Mine => (Ink::Text, "Your mouse is here".to_owned()),
                CursorHere::From(name) => (Ink::Accent, format!("{name}'s mouse is here")),
            };
            div()
                .id(("cursor", place))
                .absolute()
                .right(space(10.0))
                .bottom(space(9.0))
                .child(Icon::Cursor.draw(14.0, ink))
                .tooltip(move |_, cx| tip(text.clone().into(), cx))
        });
        let choose = cx.listener(move |this, _: &(), _, cx| {
            this.chosen = Some(device);
            cx.notify();
        });
        let tile = div()
            .id(("pc", place))
            .role(Role::Tab)
            .aria_label(format!("{}, {}", about.name, about.state))
            .aria_selected(chosen)
            .relative()
            .flex_none()
            .w(space(size.0))
            .h(space(size.1))
            .border_1()
            .border_color(gpui::transparent_black())
            .rounded(space(theme::RADIUS_CARD))
            .when(!pc.online && !pc.is_self, |tile| tile.opacity(0.5))
            .when(moves, |tile| tile.opacity(0.35))
            .children(screens)
            .children(cursor)
            .when(about.takes_files, |tile| tile.child(self.drop_spot(device)));
        let tile = pressable(tile, None, Some(std::rc::Rc::new(choose)));
        if !editable {
            return tile.into_any_element();
        }
        let name = SharedString::from(pc.name.clone());
        let dragged = Dragged {
            from: place,
            name,
            size,
        };
        tile.on_drag(dragged, |dragged, _, _, cx| {
            let dragged = dragged.clone();
            cx.new(|_| dragged)
        })
        .into_any_element()
    }

    /// Reports where something is that files can be dropped on.
    fn drop_spot(&self, on: PeerId) -> impl IntoElement + use<> {
        let spots = std::rc::Rc::clone(&self.drop_spots);
        let note = move |bounds: gpui::Bounds<Pixels>, _: &mut _, _: &mut _| {
            spots.borrow_mut().push((on, bounds));
        };
        canvas(note, |_, (), _, _| {})
            .absolute()
            .inset_0()
            .size_full()
    }

    /// Where the cursor crosses between this place of the row and the next one.
    pub(super) fn crossing_dialog(
        &self,
        view: &DeskView,
        pair: usize,
        cx: &mut Context<Self>,
    ) -> Option<Modal> {
        let way = view.crossings.iter().find(|way| way.pair == pair)?;
        let about = "For PCs that don't stand in a row, or have several screens. Files and windows cross at the same place.";
        let body = column(theme::LG)
            .child(quiet(about))
            .child(self.crossing_end(pair, PairEnd::Left, &way.left, cx))
            .child(self.crossing_end(pair, PairEnd::Right, &way.right, cx));
        Some(self.page_dialog("Where the cursor crosses", cx).child(body))
    }

    /// One edge of that: the side, and the screen if there are several.
    fn crossing_end(
        &self,
        pair: usize,
        end: PairEnd,
        view: &EndView,
        cx: &mut Context<Self>,
    ) -> Div {
        let at = pair * 2 + end as usize;
        let sides = [
            (Side::Left, "Left"),
            (Side::Right, "Right"),
            (Side::Top, "Top"),
            (Side::Bottom, "Bottom"),
        ];
        let why_not = view.why_not.clone();
        let sides = sides.into_iter().enumerate().map(|(i, (side, name))| {
            let button = choice(("side", at * 4 + i), name, view.side == side);
            let wrap = div().id(("side-wrap", at * 4 + i));
            match why_not.clone() {
                None => wrap.child(button.on_press(cx.listener(
                    move |this, _: &(), _, cx| {
                        this.desk.set_side(pair, end, side);
                        this.send_desk();
                        cx.notify();
                    },
                ))),
                Some(why) => wrap
                    .child(button.disabled(true))
                    .tooltip(move |_, cx| tip(why.clone().into(), cx)),
            }
        });
        let sides = line(theme::SM)
            .flex_wrap()
            .children(sides.collect::<Vec<_>>());
        let screens = view
            .monitors
            .iter()
            .enumerate()
            .map(|(i, (monitor, name))| {
                let (monitor, is) = (monitor.clone(), view.monitor == *monitor);
                let button = choice(("screen", at * 16 + i), name.clone(), is);
                let wrap = div().id(("screen-wrap", at * 16 + i));
                match view.why_not.clone() {
                    None => wrap.child(button.on_press(cx.listener(
                        move |this, _: &(), _, cx| {
                            this.desk.set_monitor(pair, end, monitor.clone());
                            this.send_desk();
                            cx.notify();
                        },
                    ))),
                    Some(why) => wrap
                        .child(button.disabled(true))
                        .tooltip(move |_, cx| tip(why.clone().into(), cx)),
                }
            });
        let screens: Vec<gpui::Stateful<Div>> = screens.collect();
        let title = div()
            .heading()
            .child(said(format!("Edge of {}", view.name)));
        let end = column(theme::SM).child(title).child(sides);
        if screens.is_empty() {
            return end;
        }
        end.child(small("On which of its screens"))
            .child(line(theme::SM).flex_wrap().children(screens))
    }

    /// A dialog that the user has opened on this page, with a button that closes it.
    pub(super) fn page_dialog(&self, title: &'static str, cx: &mut Context<Self>) -> Modal {
        Modal::new("page-dialog", title, &self.modal_focus)
            .button(
                Button::new("dialog-done", "Done").on_press(
                    cx.listener(|this, _: &(), window, cx| this.close_dialog(window, cx)),
                ),
            )
            .on_cancel(cx.listener(|this, _: &(), window, cx| this.close_dialog(window, cx)))
    }

    /// Opens one of them and moves the focus into it.
    pub(super) fn open_dialog(
        &mut self,
        dialog: Dialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dialog = Some(dialog);
        let focus = self.modal_focus.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = None;
        let focus = self.focus_handle.clone();
        window.focus(&focus, cx);
        cx.notify();
    }
}

/// The face of a screen.
fn screen(chosen: bool, edge: gpui::Hsla) -> Div {
    let ground = if chosen {
        Ink::ScreenHover
    } else {
        Ink::Screen
    };
    div()
        .flex()
        .items_center()
        .justify_center()
        .rounded(space(theme::RADIUS_CARD))
        .border_2()
        .border_color(edge)
        .bg(color(ground))
        .hover(|style| style.bg(color(Ink::ScreenHover)))
}

/// Several of them stand as they do on the desk, a little apart.
fn at_its_place(monitor: &MonitorView, several: bool) -> Div {
    div()
        .absolute()
        .left(gpui::relative(monitor.x))
        .top(gpui::relative(monitor.y))
        .w(gpui::relative(monitor.w))
        .h(gpui::relative(monitor.h))
        .when(several, |screen| screen.p(px(1.0)))
}

/// One of several things to choose; the one that is chosen stands out.
fn choice(id: (&'static str, usize), label: impl Into<SharedString>, chosen: bool) -> Button {
    Button::new(id, label).variant(if chosen {
        ButtonVariant::Accent
    } else {
        ButtonVariant::Standard
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn pc(n: u8, size: (f32, f32)) -> DeskPc {
        DeskPc {
            device: yoink_ui_model::DeviceId([n; 32]),
            name: String::new(),
            online: true,
            is_self: n == 1,
            monitors: Vec::new(),
            size,
            resolutions: String::new(),
        }
    }

    /// The owner's two PCs, at 150 % and at 114 %; many; and one with very large screens.
    #[test]
    fn screens_are_as_large_as_they_are_to_each_other() {
        let two = [pc(1, (1_706.0, 1_066.0)), pc(2, (1_684.0, 947.0))];
        let [a, b] = sizes(&two, 1_000.0)[..] else {
            panic!("two sizes");
        };
        assert_eq!(a.1, SCREENS_HIGH);
        assert!((a.0 / b.0 - 1_706.0 / 1_684.0).abs() < 0.001);
        assert!((b.1 / a.1 - 947.0 / 1_066.0).abs() < 0.001);
        // All of them fit, and each has room for its name.
        let many: Vec<_> = (1..=5).map(|n| pc(n, (3_840.0, 1_080.0))).collect();
        for wide in [1_000.0, 632.0] {
            let all = sizes(&many, wide);
            let row: f32 = all.iter().map(|size| size.0 + GAP).sum();
            assert!(row <= wide, "{row} of {wide}");
            assert!(all.iter().all(|s| s.0 >= SMALLEST.0 && s.1 >= SMALLEST.1));
        }
    }

    /// A PC goes to where the mouse is, and stays there while the others make room.
    #[test]
    fn a_pc_goes_to_where_the_mouse_is() {
        // On a desk of 1000 their middles are at 396, 500 and 604.
        let all = [(100.0, 80.0); 3];
        for (from, x, to) in [
            (0, 395.0, 0),
            (0, 499.0, 0),
            (0, 501.0, 1),
            (0, 605.0, 2),
            (0, 5_000.0, 2),
            (2, 603.0, 2),
            (2, 498.0, 1),
            (2, 394.0, 0),
            (2, -50.0, 0),
            (1, 499.0, 1),
        ] {
            assert_eq!(place_at(&all, 1_000.0, from, x), to, "{from} at {x}");
        }
    }
}
