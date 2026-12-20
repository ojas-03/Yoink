//! The topology page (spec §1.10, P2-T6): the screen layout editor.
//!
//! The host sees the linear editor: five fixed slots in a row rendered
//! from [`LinearEditor`]'s [`LinearView`]; each slot's device and each
//! link end's side and monitor are chosen in small modal pickers built
//! from [`Modal`] plus rows of buttons (there is no dropdown widget).
//! Members see the read-only canvas: a `gpui::canvas` paints the
//! [`EditorModel`]'s view data — grid, each
//! device node as its real monitor arrangement to scale, links as
//! edge-to-edge lines (dashed when broken), edge handles on the selected
//! device and the in-flight link preview. Names, badges and the
//! scale-percent captions are overlay `div`s positioned from the same
//! geometry (spike S5's pattern); everything else is painted.
//!
//! Pointer events reach the editor as [`EditorInput`]s in scene-local
//! view units; the scene's window-space origin is captured in canvas
//! prepaint. Moves and button-ups are registered per paint with
//! `window.on_mouse_event` gated on the scene's hitbox, which
//! `window.capture_pointer` keeps "hovered" while a drag leaves the
//! window. `ApplyLayout` outputs become `Command::ReplaceLayout`.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, Bounds, ClickEvent, Context, DispatchPhase, Div, DragMoveEvent, Entity,
    HitboxBehavior, HitboxId, IntoElement, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point, ScrollDelta, ScrollEvent, Stateful,
    Window, canvas, div, fill, point, prelude::*, px, size, transparent_black,
};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{
    ConnectorView, DeviceId, DiagramPoint, DiagramRect, Direction, EditorInput, EditorKey,
    EditorOutput, EditorView, EndView, LinearView, MonitorId, PairEnd, PointerButton, SLOT_COUNT,
    Selection, Side, SlotChoice, SlotView, Vec2, active_modal_from_snapshot, layout_error_text,
    notice_banners,
};

use super::{badge, error_text, muted};
use crate::app::YoinkView;
use crate::state::TopologyPopup;
use crate::ui::keys::{Activate, Confirm, PRESSABLE_CONTEXT};
use crate::ui::theme::{self, color, space};
use crate::ui::{self, Button, ButtonVariant, Modal};

/// Wheel "line" -> px factor for `ScrollDelta::Lines` (spike S5's
/// convention).
const LINE_PX: f32 = 20.0;
/// Grid spacing in world units (~half a 1080p monitor's scaled height).
const GRID_STEP: f32 = 40.0;
/// Safety cap on painted grid lines (both axes together).
const GRID_MAX_LINES: usize = 800;
/// Width of the name-and-badges label centred under each node.
const NODE_LABEL_W: f32 = 200.0;

/// The drag payload a slot card carries: its index and display name.
#[derive(Clone)]
struct SlotDrag {
    index: usize,
    name: String,
}

/// The drag ghost: a mini slot card that follows the cursor.
struct SlotGhost {
    name: String,
}

impl Render for SlotGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(170.0))
            .h(px(84.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(space(theme::RADIUS * 2.0))
            .border_2()
            .border_color(color(theme::ACCENT))
            .bg(color(theme::SURFACE_RAISED))
            .opacity(0.9)
            .text_sm()
            .child(self.name.clone())
    }
}

/// The [`PointerButton`] a GPUI [`MouseButton`] maps to, if any (the
/// right button and navigation buttons are not editor input).
fn pointer_button(button: MouseButton) -> Option<PointerButton> {
    match button {
        MouseButton::Left => Some(PointerButton::Left),
        MouseButton::Middle => Some(PointerButton::Middle),
        _ => None,
    }
}

/// Whether the scene's mouse listeners should run: the scene hitbox is
/// hovered, or the pointer is captured by it (a drag outside the window;
/// the captured id is a previous frame's, so only its existence counts).
fn scene_active(hitbox: &Rc<Cell<Option<HitboxId>>>, window: &Window) -> bool {
    hitbox.get().is_some_and(|id| id.is_hovered(window)) || window.captured_hitbox().is_some()
}

/// World-space point -> window-space pixels under `pan`/`zoom` at scene
/// origin `(ox, oy)`.
fn to_px(p: DiagramPoint, pan: Vec2, zoom: f32, ox: Pixels, oy: Pixels) -> Point<Pixels> {
    point(ox + px(p.x * zoom + pan.x), oy + px(p.y * zoom + pan.y))
}

/// World-space rect -> window-space bounds.
fn to_bounds(r: DiagramRect, pan: Vec2, zoom: f32, ox: Pixels, oy: Pixels) -> Bounds<Pixels> {
    Bounds::new(
        to_px(r.origin, pan, zoom, ox, oy),
        size(px(r.size.w * zoom), px(r.size.h * zoom)),
    )
}

/// One stroked segment, dashed when `dashed`.
fn stroke_line(
    window: &mut Window,
    a: Point<Pixels>,
    b: Point<Pixels>,
    width: Pixels,
    color: impl Into<gpui::Background>,
    dashed: bool,
) {
    let mut path = PathBuilder::stroke(width);
    if dashed {
        path = path.dash_array(&[px(9.0), px(4.0)]);
    }
    path.move_to(a);
    path.line_to(b);
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

/// A small arrowhead at `tip` pointing along `from -> tip`, for one-way
/// links.
fn arrow_head(window: &mut Window, from: Point<Pixels>, tip: Point<Pixels>, c: u32) {
    let (dx, dy) = (f32::from(tip.x - from.x), f32::from(tip.y - from.y));
    let len = dx.hypot(dy);
    if len < 1.0 {
        return;
    }
    let (ux, uy) = (dx / len, dy / len);
    let (nx, ny) = (-uy, ux);
    let (back, wing) = (9.0_f32, 5.0_f32);
    for sign in [-1.0_f32, 1.0] {
        let w = point(
            tip.x - px(ux * back - nx * wing * sign),
            tip.y - px(uy * back - ny * wing * sign),
        );
        stroke_line(window, tip, w, px(1.5), color(c), false);
    }
}

/// The midpoint of a bounds rect.
fn mid(b: Bounds<Pixels>) -> Point<Pixels> {
    point(
        b.origin.x + b.size.width / 2.0,
        b.origin.y + b.size.height / 2.0,
    )
}

impl YoinkView {
    /// Window-space pointer position -> scene-local view units.
    fn topology_local(&self, position: Point<Pixels>) -> Vec2 {
        let origin = self.scene_origin.get();
        Vec2 {
            x: f32::from(position.x) - f32::from(origin.x),
            y: f32::from(position.y) - f32::from(origin.y),
        }
    }

    /// One input into the editor model; applies what it asks for.
    fn dispatch_editor(&mut self, input: EditorInput, cx: &mut Context<Self>) {
        let outputs = self.editor.handle(input);
        self.apply_editor_outputs(outputs, cx);
    }

    /// `NeedsRepaint` redraws; `ApplyLayout` becomes the host-only
    /// `ReplaceLayout` command (a stale base comes back as a notice).
    fn apply_editor_outputs(&mut self, outputs: Vec<EditorOutput>, cx: &mut Context<Self>) {
        for output in outputs {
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

    /// A mouse button went down inside the scene. Captures the scene
    /// hitbox so the drag keeps tracking outside the window (released
    /// automatically on mouse-up).
    fn on_topology_down(
        &mut self,
        event: &MouseDownEvent,
        button: PointerButton,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.held_buttons |= button.bit();
        if let Some(hitbox) = self.scene_hitbox.get() {
            window.capture_pointer(hitbox);
        }
        let pos = self.topology_local(event.position);
        self.dispatch_editor(EditorInput::PointerDown { pos, button }, cx);
    }

    /// Registered per-paint via `window.on_mouse_event`; see the module
    /// docs for the capture story.
    fn on_topology_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let pos = self.topology_local(event.position);
        let buttons = self.held_buttons;
        self.dispatch_editor(EditorInput::PointerMove { pos, buttons }, cx);
    }

    /// Registered per-paint via `window.on_mouse_event`; also fires for
    /// releases outside the window while the pointer is captured.
    fn on_topology_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(button) = pointer_button(event.button) else {
            return;
        };
        self.held_buttons &= !button.bit();
        let pos = self.topology_local(event.position);
        self.dispatch_editor(EditorInput::PointerUp { pos, button }, cx);
    }

    /// Wheel scroll: pans, or zooms about the cursor with Ctrl.
    fn on_topology_scroll(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = match event.delta {
            ScrollDelta::Pixels(p) => Vec2 {
                x: f32::from(p.x),
                y: f32::from(p.y),
            },
            ScrollDelta::Lines(l) => Vec2 {
                x: l.x * LINE_PX,
                y: l.y * LINE_PX,
            },
        };
        let pos = self.topology_local(event.position);
        self.dispatch_editor(
            EditorInput::Scroll {
                pos,
                delta,
                ctrl: event.modifiers.control,
            },
            cx,
        );
    }

    /// Editor keys (spec "Editor behaviour"): Tab/Shift+Tab cycle the
    /// selection, arrows nudge, Delete removes, Escape deselects,
    /// Ctrl+Z/Ctrl+Y undo and redo, Space held enables a left-drag pan.
    fn on_topology_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let key = match ks.key.as_str() {
            "tab" if ks.modifiers.shift => Some(EditorKey::ShiftTab),
            "tab" => Some(EditorKey::Tab),
            "left" => Some(EditorKey::ArrowLeft),
            "right" => Some(EditorKey::ArrowRight),
            "up" => Some(EditorKey::ArrowUp),
            "down" => Some(EditorKey::ArrowDown),
            "delete" | "backspace" => Some(EditorKey::Delete),
            "escape" => Some(EditorKey::Escape),
            "space" => Some(EditorKey::Space(true)),
            "z" if ks.modifiers.control && ks.modifiers.shift => Some(EditorKey::Redo),
            "z" if ks.modifiers.control => Some(EditorKey::Undo),
            "y" if ks.modifiers.control => Some(EditorKey::Redo),
            _ => None,
        };
        if let Some(key) = key {
            self.dispatch_editor(EditorInput::Key(key), cx);
            cx.stop_propagation();
        }
    }

    /// Releasing Space ends the pan-drag modifier.
    fn on_topology_key_up(
        &mut self,
        event: &KeyUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "space" {
            self.dispatch_editor(EditorInput::Key(EditorKey::Space(false)), cx);
            cx.stop_propagation();
        }
    }

    /// "Fit to view": frame every node inside the scene.
    fn topology_fit(&mut self, cx: &mut Context<Self>) {
        let size = self.scene_size.get();
        let outputs = self.editor.fit_to_view(Vec2 {
            x: f32::from(size.width),
            y: f32::from(size.height),
        });
        self.apply_editor_outputs(outputs, cx);
    }

    /// The direction of the currently selected link, if a link is
    /// selected (drives the one-way/two-way toolbar toggle).
    fn selected_link_direction(&self, view: &EditorView) -> Option<Direction> {
        let Some(Selection::Link(id)) = self.editor.selection() else {
            return None;
        };
        view.links.iter().find(|l| l.id == id).map(|l| l.direction)
    }

    /// The topology page: the host edits in the linear slot editor;
    /// members get the read-only canvas scene below.
    pub(crate) fn render_topology(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.editor_state.editable {
            return self.render_linear_topology(snapshot, cx);
        }
        self.render_member_topology(snapshot, cx)
    }

    /// The member's read-only topology page: toolbar over a full-window
    /// canvas scene. The page keeps its own column (no scroll container —
    /// the canvas must get exact bounds, not content size).
    fn render_member_topology(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = self.editor.view();
        let editable = self.editor_state.editable;
        let entity = cx.entity();
        // Banners here matter most: a rejected layout update is a notice
        // the host sees while editing.
        let banners = notice_banners(snapshot);
        // The draft's validation issues in words — broken links flag
        // warning-yellow, fatal violations red.
        let issues: Vec<(bool, String)> = view
            .issues
            .iter()
            .map(|e| (e.is_broken(), layout_error_text(e)))
            .collect();

        let mut toolbar = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(space(theme::SPACE_3))
            .px(space(theme::SPACE_6))
            .py(space(theme::SPACE_3))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(div().text_lg().child("Screen layout"));
        toolbar = toolbar.child(muted(if editable {
            "Drag a PC next to another to link its screens"
        } else {
            "View only — the host arranges screens"
        }));
        toolbar = toolbar.child(div().flex_1());
        // The selected link can be deleted, reversed or made one-way
        // (spec "Editor behaviour"); the model refuses these read-only.
        if editable && let Some(direction) = self.selected_link_direction(&view) {
            let flip = if direction == Direction::AToB {
                Direction::Both
            } else {
                Direction::AToB
            };
            toolbar = toolbar
                .child(
                    Button::new("link-reverse", "Reverse")
                        .variant(ButtonVariant::Secondary)
                        .on_press(cx.listener(|this, _: &(), _, cx| {
                            let outputs = this.editor.reverse_selected_link();
                            this.apply_editor_outputs(outputs, cx);
                        })),
                )
                .child(
                    Button::new(
                        "link-direction",
                        if direction == Direction::AToB {
                            "Make two-way"
                        } else {
                            "Make one-way"
                        },
                    )
                    .variant(ButtonVariant::Secondary)
                    .on_press(cx.listener(move |this, _: &(), _, cx| {
                        let outputs = this.editor.set_selected_link_direction(flip);
                        this.apply_editor_outputs(outputs, cx);
                    })),
                )
                .child(
                    Button::new("link-remove", "Remove")
                        .variant(ButtonVariant::Danger)
                        .on_press(cx.listener(|this, _: &(), _, cx| {
                            let outputs = this.editor.delete_selected();
                            this.apply_editor_outputs(outputs, cx);
                        })),
                );
        }
        // "Suggest links" links every still-unlinked PC to its nearest
        // neighbour — host only, like the link ops above; the model
        // also refuses a read-only call.
        if editable {
            toolbar = toolbar.child(
                Button::new("suggest-links", "Suggest links")
                    .variant(ButtonVariant::Secondary)
                    .disabled(!view.suggest_available)
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        let outputs = this.editor.apply_suggested_links();
                        this.apply_editor_outputs(outputs, cx);
                    })),
            );
        }
        // The host's draft reaches the room only through Sync (the one
        // ReplaceLayout); Discard drops unsent edits. Members pull the
        // newest room layout with Refresh — the hint flags when the
        // room is ahead of what the page shows.
        if editable {
            toolbar = toolbar
                .child(
                    Button::new("layout-discard", "Discard")
                        .variant(ButtonVariant::Secondary)
                        .disabled(!view.unsynced)
                        .on_press(cx.listener(|this, _: &(), _, cx| {
                            this.dispatch_editor(EditorInput::DiscardDraft, cx);
                        })),
                )
                .child(
                    Button::new("layout-sync", "Sync")
                        .disabled(!view.unsynced)
                        .on_press(cx.listener(|this, _: &(), _, cx| {
                            this.dispatch_editor(EditorInput::Sync, cx);
                        })),
                );
        } else {
            if self.editor_state.revision > self.editor.shown_revision() {
                toolbar = toolbar.child(muted("A newer layout is available"));
            }
            toolbar = toolbar.child(
                Button::new("layout-refresh", "Refresh")
                    .variant(ButtonVariant::Secondary)
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        this.editor.sync(&this.editor_state);
                        cx.notify();
                    })),
            );
        }
        toolbar = toolbar.child(
            Button::new("topology-fit", "Fit to view")
                .variant(ButtonVariant::Secondary)
                .on_press(cx.listener(|this, _: &(), _, cx| this.topology_fit(cx))),
        );

        let labels = self.topology_labels(&view);
        let hint = view.empty_hint.clone();

        let mut scene = div()
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .track_focus(&self.topology_focus)
            .key_context(ui::keys::TOPOLOGY_CONTEXT)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event, window, cx| {
                    this.on_topology_down(event, PointerButton::Left, window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, event, window, cx| {
                    this.on_topology_down(event, PointerButton::Middle, window, cx)
                }),
            )
            .on_scroll(cx.listener(Self::on_topology_scroll))
            .on_key_down(cx.listener(Self::on_topology_key_down))
            .on_key_up(cx.listener(Self::on_topology_key_up))
            .child(self.topology_canvas(view, entity))
            .children(labels);
        if let Some(hint) = hint {
            scene = scene.child(
                div()
                    .absolute()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .max_w(px(440.0))
                            .text_sm()
                            .text_color(color(theme::TEXT_MUTED))
                            .child(hint),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(toolbar)
            .when(!issues.is_empty(), |col| {
                let mut list = div().flex().flex_col().gap(space(theme::SPACE_2));
                for (broken, text) in &issues {
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space(theme::SPACE_3))
                            .px(space(theme::SPACE_4))
                            .py(space(theme::SPACE_2))
                            .rounded(space(theme::RADIUS))
                            .border_l_4()
                            .border_color(color(if *broken {
                                theme::FOCUS_RING
                            } else {
                                theme::DANGER
                            }))
                            .bg(color(theme::SURFACE_RAISED))
                            .child(div().flex_1().text_sm().child(text.clone())),
                    );
                }
                col.child(
                    div()
                        .flex_shrink_0()
                        .px(space(theme::SPACE_6))
                        .pt(space(theme::SPACE_2))
                        .child(list),
                )
            })
            .when(!banners.is_empty(), |col| {
                col.child(
                    div()
                        .flex_shrink_0()
                        .px(space(theme::SPACE_6))
                        .pt(space(theme::SPACE_2))
                        .child(self.render_banners(&banners, cx)),
                )
            })
            .child(scene)
            .into_any_element()
    }

    /// The painted scene plus the per-frame mouse listeners that track
    /// captured drags. `canvas` itself is not interactive (GPUI 0.3.0),
    /// so hit-testing lives on the manually inserted hitbox.
    fn topology_canvas(&self, view: EditorView, entity: Entity<YoinkView>) -> impl IntoElement {
        // Per-monitor paint info the EditorView omits (its monitor rects
        // carry ids only). Keyed by device too: monitor ids are only
        // unique per device.
        let mut monitor_styles = HashMap::new();
        for member in &self.editor_state.members {
            for mon in &member.monitors {
                monitor_styles.insert(
                    (member.device, mon.id.clone()),
                    (mon.primary, mon.scale_percent),
                );
            }
        }
        let origin = self.scene_origin.clone();
        let scene_size = self.scene_size.clone();
        let hitbox = self.scene_hitbox.clone();
        let hitbox_paint = hitbox.clone();
        canvas(
            move |bounds, window, _cx| {
                origin.set(bounds.origin);
                scene_size.set(bounds.size);
                hitbox.set(Some(
                    window.insert_hitbox(bounds, HitboxBehavior::Normal).id,
                ));
            },
            move |bounds, _prepaint, window, _cx| {
                for_each_mouse_event(window, &entity, &hitbox_paint);
                paint_topology(&view, &monitor_styles, bounds, window);
            },
        )
        .size_full()
    }

    /// Overlay labels in view space: name + badges under each node and
    /// the scale-percent caption inside every monitor rect.
    fn topology_labels(&self, view: &EditorView) -> Vec<Div> {
        let mut out = Vec::new();
        let to_local = |p: DiagramPoint| Vec2 {
            x: p.x * view.zoom + view.pan.x,
            y: p.y * view.zoom + view.pan.y,
        };
        for node in &view.nodes {
            let origin = to_local(node.origin);
            let w = node.size.w * view.zoom;
            let h = node.size.h * view.zoom;
            let mut label = div()
                .absolute()
                .left(px(origin.x + w / 2.0 - NODE_LABEL_W / 2.0))
                .top(px(origin.y + h + 6.0))
                .w(px(NODE_LABEL_W))
                .flex()
                .items_center()
                .justify_center()
                .gap(space(theme::SPACE_1))
                .text_xs()
                .text_color(color(if node.online {
                    theme::TEXT
                } else {
                    theme::TEXT_MUTED
                }))
                .child(node.name.clone());
            if node.is_self {
                label = label.child(badge("This PC", true));
            }
            if node.is_host {
                label = label.child(badge("Host", true));
            }
            if !node.online {
                label = label.child(badge("Offline", false));
            }
            out.push(label);
            for (mid, mr) in &node.monitors {
                let Some(scale) = self
                    .editor_state
                    .members
                    .iter()
                    .find(|m| m.device == node.device)
                    .and_then(|m| m.monitors.iter().find(|mm| mm.id == *mid))
                    .map(|m| m.scale_percent)
                else {
                    continue;
                };
                let p = to_local(mr.origin);
                out.push(
                    div()
                        .absolute()
                        .left(px(p.x))
                        .top(px(p.y))
                        .w(px(mr.size.w * view.zoom))
                        .h(px(mr.size.h * view.zoom))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(color(theme::TEXT_MUTED))
                        .child(format!("{scale}%")),
                );
            }
        }
        out
    }

    /// The host's linear editor: a toolbar (Discard/Sync like the old
    /// canvas) over a centred row of five slot cards with a connector
    /// between neighbours. Pickers are small modals.
    fn render_linear_topology(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = self.linear.view();
        // A drag that ended outside every drop zone (or while the page
        // was off) leaves no live drag: the insert marker clears.
        if !cx.has_active_drag() {
            self.linear_insert_at = None;
        }
        if self.topology_popup_stale(&view) {
            self.topology_popup = None;
        }
        // A real dialog (join request, reset, …) pre-empts the picker:
        // it renders over the page and takes focus, so the picker would
        // sit open but unreachable underneath.
        if self.topology_popup.is_some()
            && active_modal_from_snapshot(snapshot, self.code_prompt.visible_target()).is_some()
        {
            self.topology_popup = None;
        }
        let banners = notice_banners(snapshot);
        // The draft's validation issues in words — broken links flag
        // warning-yellow, fatal violations red (same row the canvas used).
        let issues: Vec<(bool, String)> = view
            .issues
            .iter()
            .map(|e| (e.is_broken(), layout_error_text(e)))
            .collect();

        let toolbar = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(space(theme::SPACE_3))
            .px(space(theme::SPACE_6))
            .py(space(theme::SPACE_3))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(div().text_lg().child("Screen layout"))
            .child(muted("Pick a PC for each slot — neighbours share a link"))
            .child(div().flex_1())
            // The host's draft reaches the room only through Sync (the
            // one ReplaceLayout); Discard drops unsent edits. Sync is
            // disabled while a link end has no usable edge.
            .child(
                Button::new("layout-discard", "Discard")
                    .variant(ButtonVariant::Secondary)
                    .disabled(!view.unsynced)
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        let outputs = this.linear.discard();
                        this.apply_editor_outputs(outputs, cx);
                    })),
            )
            .child(
                Button::new("layout-sync", "Sync")
                    .disabled(!view.unsynced || view.sync_blocked)
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        let outputs = this.linear.publish();
                        this.apply_editor_outputs(outputs, cx);
                    })),
            );

        // Render one slot per room device (a draft holding a device
        // further out keeps that slot visible), not all five. The thin
        // bars are the drag-drop insert markers: they light up where
        // the dragged card would land.
        let occupied = view
            .slots
            .iter()
            .rposition(|slot| slot.device.is_some())
            .map(|i| i + 1)
            .unwrap_or(0);
        let show = view.devices.len().max(occupied).clamp(1, SLOT_COUNT);
        let marker = |gap: usize| -> Div {
            div().w(px(6.0)).h(px(96.0)).rounded(px(3.0)).bg(
                if self.linear_insert_at == Some(gap) {
                    color(theme::ACCENT)
                } else {
                    theme::color_alpha(0x00000000)
                },
            )
        };
        let mut row = div().flex().items_start().gap(space(theme::SPACE_3));
        for (i, slot) in view.slots.iter().enumerate().take(show) {
            row = row.child(marker(i));
            if i > 0 {
                row = row.child(self.linear_connector(&view, &view.connectors[i - 1], cx));
            }
            row = row.child(self.linear_slot(slot, cx));
        }
        row = row.child(marker(show));

        let scene = div()
            .id("linear-scene")
            .flex_1()
            .min_h_0()
            .overflow_x_scroll()
            .track_focus(&self.topology_focus)
            .child(
                div()
                    .min_w_full()
                    .min_h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(space(theme::SPACE_6))
                    .child(row),
            );

        let mut page = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(toolbar)
            .when_some(view.empty_hint.clone(), |col, hint| {
                col.child(
                    div()
                        .flex_shrink_0()
                        .px(space(theme::SPACE_6))
                        .pt(space(theme::SPACE_2))
                        .child(muted(hint)),
                )
            });
        if !issues.is_empty() {
            let mut list = div().flex().flex_col().gap(space(theme::SPACE_2));
            for (broken, text) in &issues {
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space(theme::SPACE_3))
                        .px(space(theme::SPACE_4))
                        .py(space(theme::SPACE_2))
                        .rounded(space(theme::RADIUS))
                        .border_l_4()
                        .border_color(color(if *broken {
                            theme::FOCUS_RING
                        } else {
                            theme::DANGER
                        }))
                        .bg(color(theme::SURFACE_RAISED))
                        .child(div().flex_1().text_sm().child(text.clone())),
                );
            }
            page = page.child(
                div()
                    .flex_shrink_0()
                    .px(space(theme::SPACE_6))
                    .pt(space(theme::SPACE_2))
                    .child(list),
            );
        }
        page = page
            .when(!banners.is_empty(), |col| {
                col.child(
                    div()
                        .flex_shrink_0()
                        .px(space(theme::SPACE_6))
                        .pt(space(theme::SPACE_2))
                        .child(self.render_banners(&banners, cx)),
                )
            })
            .child(scene);
        if let Some(picker) = self.render_topology_picker(&view, cx) {
            page = page.child(picker);
        }
        page.into_any_element()
    }

    /// One slot card: the device's name and badges, or "Empty". Click,
    /// Enter or Space opens the device picker.
    fn linear_slot(&self, slot: &SlotView, cx: &mut Context<Self>) -> Stateful<Div> {
        let index = slot.index;
        let taken = slot.device.is_some();
        let mut card = div()
            .id(("linear-slot", index))
            .w(px(170.0))
            .min_h(px(84.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space(theme::SPACE_1))
            .p(space(theme::SPACE_3))
            .rounded(space(theme::RADIUS * 2.0))
            .border_2()
            .border_color(color(if taken { theme::ACCENT } else { theme::BORDER }))
            .bg(color(theme::SURFACE))
            .cursor_pointer()
            .hover(|style| style.bg(color(theme::SURFACE_RAISED)))
            .child(
                div()
                    .text_sm()
                    .text_color(color(if !taken || slot.online {
                        theme::TEXT
                    } else {
                        theme::TEXT_MUTED
                    }))
                    .child(slot.name.clone().unwrap_or_else(|| "Empty".to_owned())),
            );
        let mut badges = div().flex().gap(space(theme::SPACE_1));
        let mut has_badge = false;
        if slot.is_self {
            badges = badges.child(badge("This PC", true));
            has_badge = true;
        }
        if slot.is_host {
            badges = badges.child(badge("Host", true));
            has_badge = true;
        }
        if taken && !slot.online {
            badges = badges.child(badge("Offline", false));
            has_badge = true;
        }
        if has_badge {
            card = card.child(badges);
        }
        card = card.child(muted(if taken {
            "Click to change"
        } else {
            "Click to pick a PC"
        }));
        // Drag to reorder: the card's ghost follows the cursor and the
        // row's insert markers light up. A drop on this card's left or
        // right half inserts before/after it; landing back on the same
        // gap (or off every zone) leaves the model untouched — the card
        // snaps home instead of drawing an arbitrary layout.
        card = card
            .can_drop(|value, _, _| value.is::<SlotDrag>())
            .on_drop(cx.listener(move |this, drag: &SlotDrag, _window, cx| {
                let gap = this.linear_insert_at.unwrap_or(index);
                this.linear_insert_at = None;
                let out = this.linear.move_slot(drag.index, gap);
                this.apply_editor_outputs(out, cx);
            }));
        card = card.on_drag_move(cx.listener(
            move |this, event: &DragMoveEvent<SlotDrag>, _window, cx| {
                let half_right =
                    event.event.position.x >= event.bounds.origin.x + event.bounds.size.width / 2.0;
                let gap = index + usize::from(half_right);
                if this.linear_insert_at != Some(gap) {
                    this.linear_insert_at = Some(gap);
                    cx.notify();
                }
            },
        ));
        if taken {
            let drag = SlotDrag {
                index,
                name: slot.name.clone().unwrap_or_else(|| "PC".to_owned()),
            };
            card = card.on_drag(drag, |drag, _offset, _window, cx| {
                cx.new(|_| SlotGhost {
                    name: drag.name.clone(),
                })
            });
        }
        card.tab_index(0)
            .key_context(PRESSABLE_CONTEXT)
            .focus(theme::focus_ring)
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.open_topology_popup(TopologyPopup::Slot(index), window, cx);
            }))
            .on_action(cx.listener(move |this, _: &Confirm, window, cx| {
                this.open_topology_popup(TopologyPopup::Slot(index), window, cx);
            }))
            .on_action(cx.listener(move |this, _: &Activate, window, cx| {
                this.open_topology_popup(TopologyPopup::Slot(index), window, cx);
            }))
    }

    /// The connector between two adjacent slots: a rule plus, while the
    /// pair is occupied, the two ends' side and monitor pickers and any
    /// warnings.
    fn linear_connector(
        &self,
        view: &LinearView,
        conn: &ConnectorView,
        cx: &mut Context<Self>,
    ) -> Div {
        let pair = conn.pair;
        // The whole connector accepts a drop between its two slots.
        let mut col = div()
            .w(px(200.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(space(theme::SPACE_2))
            .pt(space(theme::SPACE_4))
            .can_drop(|value, _, _| value.is::<SlotDrag>())
            .on_drop(cx.listener(move |this, drag: &SlotDrag, _window, cx| {
                this.linear_insert_at = None;
                let out = this.linear.move_slot(drag.index, pair + 1);
                this.apply_editor_outputs(out, cx);
            }))
            .on_drag_move(cx.listener(
                move |this, _event: &DragMoveEvent<SlotDrag>, _window, cx| {
                    if this.linear_insert_at != Some(pair + 1) {
                        this.linear_insert_at = Some(pair + 1);
                        cx.notify();
                    }
                },
            ))
            .child(div().h(px(2.0)).w_full().bg(color(if conn.active {
                theme::ACCENT
            } else {
                theme::BORDER
            })));
        if let Some((left, right)) = &conn.ends {
            let left_name = view.slots[pair]
                .name
                .clone()
                .unwrap_or_else(|| "This PC".to_owned());
            let right_name = view.slots[pair + 1]
                .name
                .clone()
                .unwrap_or_else(|| "PC".to_owned());
            col = col
                .child(self.linear_end(pair, PairEnd::Left, &left_name, left, cx))
                .child(self.linear_end(pair, PairEnd::Right, &right_name, right, cx));
            if left.needs_pick || right.needs_pick {
                col = col.child(muted("Order changed — set both ends"));
            }
        }
        col
    }

    /// One link end's controls under the connector: "name exits/enters",
    /// the side picker, the monitor picker (only when the device reports
    /// more than one monitor) and the warning when the end is unusable.
    fn linear_end(
        &self,
        pair: usize,
        end: PairEnd,
        name: &str,
        ev: &EndView,
        cx: &mut Context<Self>,
    ) -> Div {
        let verb = match end {
            PairEnd::Left => "exits",
            PairEnd::Right => "enters",
        };
        let end_idx = match end {
            PairEnd::Left => 0usize,
            PairEnd::Right => 1usize,
        };
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(space(theme::SPACE_1))
            .child(muted(format!("{name} {verb}")))
            .child(
                Button::new(
                    ("end-side", pair * 2 + end_idx),
                    format!("{} ▾", side_label(ev.side)),
                )
                // A reordered end flags itself so the user re-checks the
                // edge rather than silently keeping the default.
                .variant(if ev.needs_pick {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                })
                .on_press(cx.listener(move |this, _: &(), window, cx| {
                    this.open_topology_popup(TopologyPopup::Side { pair, end }, window, cx);
                })),
            );
        if !ev.monitors.is_empty() {
            let label = match &ev.monitor_choice {
                Some(id) => ev
                    .monitors
                    .iter()
                    .find(|(m, _)| m == id)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| "Monitor".to_owned()),
                None => "Auto".to_owned(),
            };
            col = col.child(
                Button::new(("end-monitor", pair * 2 + end_idx), format!("{label} ▾"))
                    .variant(ButtonVariant::Secondary)
                    .on_press(cx.listener(move |this, _: &(), window, cx| {
                        this.open_topology_popup(TopologyPopup::Monitor { pair, end }, window, cx);
                    })),
            );
        }
        if let Some(warning) = &ev.warning {
            col = col.child(error_text(format!("{name}: {warning}")));
        }
        col
    }

    /// Whether the open picker no longer matches the draft (the pair
    /// broke, or the device dropped to one monitor).
    fn topology_popup_stale(&self, view: &LinearView) -> bool {
        match self.topology_popup {
            None => false,
            Some(TopologyPopup::Slot(index)) => index >= view.slots.len(),
            Some(TopologyPopup::Side { pair, .. }) => view
                .connectors
                .get(pair)
                .and_then(|c| c.ends.as_ref())
                .is_none(),
            Some(TopologyPopup::Monitor { pair, end }) => {
                match view.connectors.get(pair).and_then(|c| c.ends.as_ref()) {
                    Some((left, right)) => match end {
                        PairEnd::Left => left.monitors.is_empty(),
                        PairEnd::Right => right.monitors.is_empty(),
                    },
                    None => true,
                }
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

    /// The open picker's modal: rows of buttons for the devices, sides
    /// or monitors on offer. `None` when no picker is open.
    fn render_topology_picker(
        &mut self,
        view: &LinearView,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let cancel = |id: &'static str| {
            Button::new(id, "Cancel")
                .variant(ButtonVariant::Secondary)
                .on_press(cx.listener(|this, _: &(), window, cx| {
                    this.close_topology_popup(window, cx);
                }))
        };
        let on_cancel = cx.listener(|this, _: &(), window, cx| {
            this.close_topology_popup(window, cx);
        });
        match self.topology_popup? {
            TopologyPopup::Slot(index) => {
                let mut list = div().flex().flex_col().gap(space(theme::SPACE_2));
                let empty_now = view.slots.get(index).is_some_and(|s| s.device.is_none());
                list = list.child(
                    Button::new("pick-empty", "Empty")
                        .variant(if empty_now {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        })
                        .on_press(cx.listener(move |this, _: &(), window, cx| {
                            let out = this.linear.set_slot(index, SlotChoice::Empty);
                            this.apply_editor_outputs(out, cx);
                            this.close_topology_popup(window, cx);
                        })),
                );
                for (i, dev) in view.devices.iter().enumerate() {
                    let device = dev.device;
                    let current = view.slots[index].device == Some(device);
                    let mut label = dev.name.clone();
                    if dev.is_self {
                        label.push_str(" · this PC");
                    }
                    if dev.is_host {
                        label.push_str(" · host");
                    }
                    if !dev.online {
                        label.push_str(" · offline");
                    }
                    if self.linear.slots().contains(&Some(device)) && !current {
                        label.push_str(" · moves here");
                    }
                    list = list.child(
                        Button::new(("pick-device", i), label)
                            .variant(if current {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            })
                            .on_press(cx.listener(move |this, _: &(), window, cx| {
                                let out = this.linear.set_slot(index, SlotChoice::Device(device));
                                this.apply_editor_outputs(out, cx);
                                this.close_topology_popup(window, cx);
                            })),
                    );
                }
                Some(
                    Modal::new(
                        "slot-picker",
                        format!("Device for slot {}", index + 1),
                        &self.modal_focus,
                    )
                    .child(list)
                    .button(cancel("slot-picker-cancel"))
                    .on_cancel(on_cancel)
                    .into_any_element(),
                )
            }
            TopologyPopup::Side { pair, end } => {
                let (left, right) = view.connectors.get(pair)?.ends.clone()?;
                let ev = match end {
                    PairEnd::Left => left,
                    PairEnd::Right => right,
                };
                let mut list = div().flex().flex_col().gap(space(theme::SPACE_2));
                for (i, side) in [Side::Left, Side::Right, Side::Top, Side::Bottom]
                    .iter()
                    .enumerate()
                {
                    let side = *side;
                    list = list.child(
                        Button::new(("pick-side", i), side_label(side))
                            .variant(if ev.side == side {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            })
                            .on_press(cx.listener(move |this, _: &(), window, cx| {
                                let out = this.linear.set_end_side(pair, end, side);
                                this.apply_editor_outputs(out, cx);
                                this.close_topology_popup(window, cx);
                            })),
                    );
                }
                let which = match end {
                    PairEnd::Left => "Left",
                    PairEnd::Right => "Right",
                };
                Some(
                    Modal::new(
                        "side-picker",
                        format!("{which} end's edge"),
                        &self.modal_focus,
                    )
                    .child(list)
                    .child(muted(
                        "A physical monitor on that side shows a warning and blocks Sync.",
                    ))
                    .button(cancel("side-picker-cancel"))
                    .on_cancel(on_cancel)
                    .into_any_element(),
                )
            }
            TopologyPopup::Monitor { pair, end } => {
                let (left, right) = view.connectors.get(pair)?.ends.clone()?;
                let ev = match end {
                    PairEnd::Left => left,
                    PairEnd::Right => right,
                };
                let mut list = div().flex().flex_col().gap(space(theme::SPACE_2));
                list = list.child(
                    Button::new("pick-auto", "Automatic")
                        .variant(if ev.monitor_choice.is_none() {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        })
                        .on_press(cx.listener(move |this, _: &(), window, cx| {
                            let out = this.linear.set_end_monitor(pair, end, None);
                            this.apply_editor_outputs(out, cx);
                            this.close_topology_popup(window, cx);
                        })),
                );
                for (i, (id, label)) in ev.monitors.iter().enumerate() {
                    let id = id.clone();
                    let current = ev.monitor_choice.as_ref() == Some(&id);
                    list = list.child(
                        Button::new(("pick-monitor", i), label.clone())
                            .variant(if current {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            })
                            .on_press(cx.listener(move |this, _: &(), window, cx| {
                                let out = this.linear.set_end_monitor(pair, end, Some(id.clone()));
                                this.apply_editor_outputs(out, cx);
                                this.close_topology_popup(window, cx);
                            })),
                    );
                }
                let which = match end {
                    PairEnd::Left => "Left",
                    PairEnd::Right => "Right",
                };
                Some(
                    Modal::new(
                        "monitor-picker",
                        format!("{which} end's monitor"),
                        &self.modal_focus,
                    )
                    .child(list)
                    .child(muted(
                        "Automatic prefers the primary monitor with a free edge.",
                    ))
                    .button(cancel("monitor-picker-cancel"))
                    .on_cancel(on_cancel)
                    .into_any_element(),
                )
            }
        }
    }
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

/// Registers the scene's move/up listeners for the painted frame,
/// gated on the scene hitbox so they act only inside the scene or while
/// its pointer is captured. They re-register on every paint.
fn for_each_mouse_event(
    window: &mut Window,
    entity: &Entity<YoinkView>,
    hitbox: &Rc<Cell<Option<HitboxId>>>,
) {
    {
        let hitbox = hitbox.clone();
        let handler = window.listener_for(
            entity,
            |this: &mut YoinkView, event: &MouseMoveEvent, _window, cx| {
                this.on_topology_move(event, cx)
            },
        );
        window.on_mouse_event::<MouseMoveEvent>(move |event, phase, window, cx| {
            if phase == DispatchPhase::Bubble && scene_active(&hitbox, window) {
                handler(event, window, cx);
            }
        });
    }
    {
        let hitbox = hitbox.clone();
        let handler = window.listener_for(
            entity,
            |this: &mut YoinkView, event: &MouseUpEvent, _window, cx| {
                this.on_topology_up(event, cx)
            },
        );
        window.on_mouse_event::<MouseUpEvent>(move |event, phase, window, cx| {
            if phase == DispatchPhase::Bubble && scene_active(&hitbox, window) {
                handler(event, window, cx);
            }
        });
    }
}

/// `(device, monitor)` -> `(primary, scale_percent)` — paint info the
/// `EditorView` omits (its monitor rects carry ids only), built from the
/// synced `EditorState`. Keyed by device too: monitor ids are only
/// unique per device.
type MonitorStyles = HashMap<(DeviceId, MonitorId), (bool, u16)>;

/// Paints grid, links, nodes (monitor arrangement to scale), edge
/// handles, the in-flight link preview and the selection outline.
fn paint_topology(
    view: &EditorView,
    styles: &MonitorStyles,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    let ox = bounds.origin.x;
    let oy = bounds.origin.y;
    let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let (pan, zoom) = (view.pan, view.zoom);
    let rect = |r: DiagramRect| to_bounds(r, pan, zoom, ox, oy);

    // --- grid -------------------------------------------------------
    let mut grid = PathBuilder::stroke(px(1.0));
    let mut lines = 0usize;
    let mut gx = ((-pan.x) / zoom / GRID_STEP).floor() * GRID_STEP;
    while gx <= (w - pan.x) / zoom && lines < GRID_MAX_LINES {
        let sx = gx * zoom + pan.x;
        grid.move_to(point(ox + px(sx), oy));
        grid.line_to(point(ox + px(sx), oy + bounds.size.height));
        gx += GRID_STEP;
        lines += 1;
    }
    let mut gy = ((-pan.y) / zoom / GRID_STEP).floor() * GRID_STEP;
    while gy <= (h - pan.y) / zoom && lines < GRID_MAX_LINES {
        let sy = gy * zoom + pan.y;
        grid.move_to(point(ox, oy + px(sy)));
        grid.line_to(point(ox + bounds.size.width, oy + px(sy)));
        gy += GRID_STEP;
        lines += 1;
    }
    if let Ok(path) = grid.build() {
        window.paint_path(path, color(theme::SURFACE_RAISED));
    }

    // --- links: edge strip to edge strip -----------------------------
    for link in &view.links {
        let selected = matches!(view.selection, Some(Selection::Link(id)) if id == link.id);
        let c = if selected {
            theme::FOCUS_RING
        } else if link.broken {
            theme::DANGER
        } else {
            theme::ACCENT
        };
        let (a, b) = (rect(link.a), rect(link.b));
        if link.a.size.w > 0.0 || link.a.size.h > 0.0 {
            window.paint_quad(fill(a, color(c)));
        }
        if link.b.size.w > 0.0 || link.b.size.h > 0.0 {
            window.paint_quad(fill(b, color(c)));
        }
        let (pa, pb) = (mid(a), mid(b));
        stroke_line(
            window,
            pa,
            pb,
            px(1.5_f32.max(1.5 * zoom)),
            color(c).alpha(0.8),
            link.broken,
        );
        if link.direction == Direction::AToB {
            arrow_head(window, pa, pb, c);
        }
    }

    // --- device nodes ------------------------------------------------
    for node in &view.nodes {
        let outer = rect(DiagramRect {
            origin: node.origin,
            size: node.size,
        });
        let (fill_c, border_c) = if node.online {
            (theme::SURFACE, theme::BORDER)
        } else {
            (theme::BG, theme::SURFACE_RAISED)
        };
        window.paint_quad(
            fill(outer, color(fill_c))
                .corner_radii(px(6.0 * zoom))
                .border_widths(px(1.0))
                .border_color(color(border_c)),
        );
        for (mid_id, mr) in &node.monitors {
            let primary = styles
                .get(&(node.device, mid_id.clone()))
                .is_some_and(|(p, _)| *p);
            window.paint_quad(
                fill(
                    rect(*mr),
                    color(if node.online {
                        theme::SURFACE_RAISED
                    } else {
                        theme::SURFACE
                    }),
                )
                .border_widths(px(1.0_f32.max(zoom)))
                .border_color(color(if primary {
                    theme::ACCENT
                } else {
                    theme::BORDER
                })),
            );
        }
        if matches!(view.selection, Some(Selection::Device(d)) if d == node.device) {
            window.paint_quad(
                fill(outer, transparent_black())
                    .corner_radii(px(6.0 * zoom))
                    .border_widths(px(2.0))
                    .border_color(color(theme::FOCUS_RING)),
            );
        }
    }

    // --- edge handles on every device --------------------------------
    // The drag origin is ringed so the link reads start -> end; drop
    // targets stay accent while incompatible edges dim. With no drag
    // in flight the selected device's handles are full-strength and
    // the rest faint — a standing "grab an edge" affordance.
    let link_drag = view.preview.is_some();
    let selected_device = match view.selection {
        Some(Selection::Device(d)) => Some(d),
        _ => None,
    };
    for handle in &view.handles {
        let c = if handle.source {
            color(theme::FOCUS_RING)
        } else if link_drag {
            if handle.compatible {
                color(theme::ACCENT)
            } else {
                color(theme::BORDER).alpha(0.4)
            }
        } else if selected_device == Some(handle.device) {
            color(theme::ACCENT)
        } else {
            color(theme::ACCENT).alpha(0.35)
        };
        window.paint_quad(fill(rect(handle.strip), c).corner_radii(px(2.0)));
    }

    // --- in-flight link preview --------------------------------------
    if let Some(preview) = &view.preview {
        let a = to_px(preview.from, pan, zoom, ox, oy);
        let b = to_px(preview.to, pan, zoom, ox, oy);
        let c = if preview.valid {
            theme::FOCUS_RING
        } else {
            theme::TEXT_MUTED
        };
        stroke_line(window, a, b, px(2.0), color(c).alpha(0.8), true);
        // Arrowhead at the pointer end: the link reads start -> end.
        arrow_head(window, a, b, c);
    }
}
