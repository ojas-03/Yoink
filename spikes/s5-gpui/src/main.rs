//! Spike S5: GPUI 0.3.0 canvas prototype for Yoink.
//!
//! One window containing:
//!   * a custom `gpui::canvas` element painting a grid, 8 draggable device
//!     nodes and 20 links, with pan (middle-drag or wheel) and zoom
//!     (ctrl+wheel);
//!   * a hand-rolled text field (focus handle + `on_key_down`);
//!   * a hand-rolled modal dialog (absolute overlay + `stop_propagation`);
//!   * a `cx.spawn` task on `background_executor().timer` pushing a tick into
//!     the view every second (also drifts node 0);
//!   * a Win32 tray icon (see `tray.rs`) whose clicks are delivered into the
//!     view through an mpsc channel polled by a second `cx.spawn` task.
//!
//! Node labels are ordinary `div`s overlaid on the canvas — proof that
//! custom painting and the normal element tree compose.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gpui::*;

mod tray;

use tray::{Tray, TrayEvent};

/// World-space node size (logical px before zoom).
const NODE_W: f32 = 150.0;
const NODE_H: f32 = 56.0;
/// Grid spacing in world px.
const GRID: f32 = 100.0;
/// Zoom clamp range.
const ZOOM_MIN: f32 = 0.25;
const ZOOM_MAX: f32 = 4.0;
/// Wheel "line" -> px factor for `ScrollDelta::Lines`.
const LINE_PX: f32 = 20.0;
/// FPS window length (s) for the paint-frame counter.
const FPS_WINDOW_SECS: u64 = 2;
/// How often the tray-event channel is polled.
const TRAY_POLL_MS: u64 = 150;
/// Node palette.
const NODE_COLORS: [u32; 8] = [
    0x2f6fed, 0x2ea043, 0xd29922, 0xbf3989, 0x8250df, 0xcf222e, 0x1f6e8c, 0x6e7781,
];
const NODE_NAMES: [&str; 8] = [
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
];

/// A device node in world coordinates (top-left corner, logical px).
#[derive(Clone)]
struct Node {
    name: &'static str,
    pos: Point<f32>,
    color: u32,
}

/// In-progress pointer interaction.
#[derive(Clone, Copy)]
enum Drag {
    /// Dragging a node; `grab` is the world-space offset from node origin.
    Node { index: usize, grab: Point<f32> },
    /// Panning; `last` is the previous canvas-local mouse position.
    Pan { last: Point<f32> },
}

/// Rolling frame counter fed by the canvas paint closure.
struct FpsMeter {
    frames: VecDeque<Instant>,
}

impl FpsMeter {
    fn new() -> Self {
        Self {
            frames: VecDeque::with_capacity(240),
        }
    }

    /// Called once per painted frame from inside `canvas`'s paint closure.
    fn record(&mut self) {
        let now = Instant::now();
        self.frames.push_back(now);
        while let Some(front) = self.frames.front() {
            if now.duration_since(*front) > Duration::from_secs(FPS_WINDOW_SECS) {
                self.frames.pop_front();
            } else {
                break;
            }
        }
    }

    fn fps(&self) -> f32 {
        let (Some(first), Some(last)) = (self.frames.front(), self.frames.back()) else {
            return 0.0;
        };
        let span = last.duration_since(*first).as_secs_f32();
        if span <= f32::EPSILON || self.frames.len() < 2 {
            0.0
        } else {
            (self.frames.len() - 1) as f32 / span
        }
    }
}

struct SpikeView {
    nodes: Vec<Node>,
    links: Vec<(usize, usize)>,
    /// Canvas-local offset (screen px) applied after `world * zoom`.
    pan: Point<f32>,
    zoom: f32,
    drag: Option<Drag>,
    /// Window-space origin of the canvas, captured each frame in prepaint so
    /// mouse events (window coordinates) can be mapped into canvas space.
    canvas_origin: Rc<Cell<Point<Pixels>>>,
    fps: Rc<RefCell<FpsMeter>>,
    ticks: u64,
    text: String,
    focus_handle: FocusHandle,
    modal_open: bool,
    tray_clicks: u32,
    /// Kept alive so the tray icon lives as long as the view.
    _tray: Tray,
}

impl SpikeView {
    fn new(cx: &mut Context<Self>, tray_rx: mpsc::Receiver<TrayEvent>, tray: Tray) -> Self {
        // 8 nodes on a rough ring; node 0 will also be nudged by the tick task.
        let nodes: Vec<Node> = (0..8)
            .map(|i| {
                let angle = i as f32 * std::f32::consts::TAU / 8.0;
                Node {
                    name: NODE_NAMES[i],
                    pos: point(
                        600.0 + 260.0 * angle.cos() - NODE_W / 2.0,
                        360.0 + 220.0 * angle.sin() - NODE_H / 2.0,
                    ),
                    color: NODE_COLORS[i],
                }
            })
            .collect();
        // 20 deterministic links: ring neighbours, +2 skips, +3 skips.
        let links: Vec<(usize, usize)> =
            (0..20).map(|i| (i % 8, (i % 8 + 1 + i / 8) % 8)).collect();

        // Background -> UI path #1: a 1 Hz timer on the background executor.
        // The task never touches the entity directly; it re-enters the main
        // thread through `WeakEntity::update` and repaints via `cx.notify()`.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let updated = this.update(cx, |this, cx| {
                    this.ticks += 1;
                    let t = this.ticks as f32;
                    this.nodes[0].pos = point(
                        600.0 + 200.0 * (t * 0.35).cos() - NODE_W / 2.0,
                        360.0 + 140.0 * (t * 0.55).sin() - NODE_H / 2.0,
                    );
                    cx.notify();
                });
                if updated.is_err() {
                    break; // view dropped
                }
            }
        })
        .detach();

        // Background -> UI path #2: poll the tray channel. `try_recv` keeps
        // this non-blocking; the task still sleeps on the background executor
        // so it costs nothing while idle. Disconnected or a dead view ends it.
        cx.spawn(async move |this, cx| {
            loop {
                match tray_rx.try_recv() {
                    Ok(event) => {
                        let updated = this.update(cx, |this, cx| {
                            match event {
                                TrayEvent::LeftClick => this.tray_clicks += 1,
                                TrayEvent::RightClick => this.modal_open = true,
                            }
                            cx.notify();
                        });
                        if updated.is_err() {
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                cx.background_executor()
                    .timer(Duration::from_millis(TRAY_POLL_MS))
                    .await;
            }
        })
        .detach();

        Self {
            nodes,
            links,
            pan: point(0.0, 0.0),
            zoom: 1.0,
            drag: None,
            canvas_origin: Rc::new(Cell::new(point(px(0.0), px(0.0)))),
            fps: Rc::new(RefCell::new(FpsMeter::new())),
            ticks: 0,
            text: String::new(),
            focus_handle: cx.focus_handle(),
            modal_open: false,
            tray_clicks: 0,
            _tray: tray,
        }
    }

    /// World coords -> canvas-local screen px.
    fn to_screen(&self, world: Point<f32>) -> Point<f32> {
        point(
            world.x * self.zoom + self.pan.x,
            world.y * self.zoom + self.pan.y,
        )
    }

    /// Canvas-local screen px -> world coords.
    fn to_world(&self, local: Point<f32>) -> Point<f32> {
        point(
            (local.x - self.pan.x) / self.zoom,
            (local.y - self.pan.y) / self.zoom,
        )
    }

    /// Window-space mouse position -> canvas-local px.
    fn event_local(&self, position: Point<Pixels>) -> Point<f32> {
        let origin = self.canvas_origin.get();
        point(
            f32::from(position.x) - f32::from(origin.x),
            f32::from(position.y) - f32::from(origin.y),
        )
    }

    /// Topmost node (last drawn wins) containing `world`, if any.
    fn hit_node(&self, world: Point<f32>) -> Option<usize> {
        self.nodes.iter().rposition(|n| {
            world.x >= n.pos.x
                && world.x <= n.pos.x + NODE_W
                && world.y >= n.pos.y
                && world.y <= n.pos.y + NODE_H
        })
    }

    fn on_left_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let world = self.to_world(self.event_local(event.position));
        self.drag = match self.hit_node(world) {
            Some(index) => Some(Drag::Node {
                index,
                grab: point(
                    world.x - self.nodes[index].pos.x,
                    world.y - self.nodes[index].pos.y,
                ),
            }),
            // Left-drag on empty space pans too — cheap and handy.
            None => Some(Drag::Pan {
                last: self.event_local(event.position),
            }),
        };
        cx.notify();
    }

    fn on_middle_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.drag = Some(Drag::Pan {
            last: self.event_local(event.position),
        });
        cx.notify();
    }

    fn on_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let local = self.event_local(event.position);
        match self.drag {
            Some(Drag::Node { index, grab }) => {
                let world = self.to_world(local);
                self.nodes[index].pos = point(world.x - grab.x, world.y - grab.y);
                cx.notify();
            }
            Some(Drag::Pan { last }) => {
                self.pan.x += local.x - last.x;
                self.pan.y += local.y - last.y;
                self.drag = Some(Drag::Pan { last: local });
                cx.notify();
            }
            None => {}
        }
    }

    fn on_button_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.drag.is_some() {
            self.drag = None;
            cx.notify();
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (dx, dy) = match event.delta {
            ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
            ScrollDelta::Lines(l) => (l.x * LINE_PX, l.y * LINE_PX),
        };
        if event.modifiers.control {
            // Zoom about the cursor: keep the world point under the cursor fixed.
            let local = self.event_local(event.position);
            let world = self.to_world(local);
            self.zoom =
                (self.zoom * if dy > 0.0 { 1.1 } else { 1.0 / 1.1 }).clamp(ZOOM_MIN, ZOOM_MAX);
            self.pan = point(local.x - world.x * self.zoom, local.y - world.y * self.zoom);
        } else {
            self.pan.x += dx;
            self.pan.y += dy;
        }
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        if ks.key == "escape" && self.modal_open {
            self.modal_open = false;
            cx.notify();
        }
    }

    fn field_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        if ks.modifiers.control || ks.modifiers.platform {
            return; // leave shortcuts alone
        }
        match ks.key.as_str() {
            "backspace" => {
                self.text.pop();
            }
            "enter" => self.text.clear(),
            _ => {
                if let Some(chars) = &ks.key_char {
                    self.text.push_str(chars);
                }
            }
        }
        cx.notify();
    }

    /// The painted scene: grid + links in one stroked path each, node quads.
    fn scene_canvas(&self) -> impl IntoElement {
        let origin_cell = self.canvas_origin.clone();
        let meter = self.fps.clone();
        let nodes = self.nodes.clone();
        let links = self.links.clone();
        let pan = self.pan;
        let zoom = self.zoom;

        canvas(
            move |bounds, _window, _cx| origin_cell.set(bounds.origin),
            move |bounds, _prepaint, window, _cx| {
                meter.borrow_mut().record();
                let ox = bounds.origin.x;
                let oy = bounds.origin.y;
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);

                // --- grid -------------------------------------------------
                let mut grid = PathBuilder::stroke(px(1.0));
                let mut lines = 0usize;
                let mut gx = ((-pan.x) / zoom / GRID).floor() * GRID;
                let x1 = (-pan.x + w) / zoom;
                while gx <= x1 && lines < 400 {
                    let sx = gx * zoom + pan.x;
                    grid.move_to(point(ox + px(sx), oy));
                    grid.line_to(point(ox + px(sx), oy + bounds.size.height));
                    gx += GRID;
                    lines += 1;
                }
                let mut gy = ((-pan.y) / zoom / GRID).floor() * GRID;
                let y1 = (-pan.y + h) / zoom;
                while gy <= y1 && lines < 800 {
                    let sy = gy * zoom + pan.y;
                    grid.move_to(point(ox, oy + px(sy)));
                    grid.line_to(point(ox + bounds.size.width, oy + px(sy)));
                    gy += GRID;
                    lines += 1;
                }
                if let Ok(path) = grid.build() {
                    window.paint_path(path, rgb(0x1c2330));
                }

                // --- links (one path for all 20) ---------------------------
                let mut link_path = PathBuilder::stroke(px(2.0_f32.max(2.0 * zoom)));
                for &(a, b) in &links {
                    let na = &nodes[a];
                    let nb = &nodes[b];
                    let pa = point(
                        ox + px((na.pos.x + NODE_W / 2.0) * zoom + pan.x),
                        oy + px((na.pos.y + NODE_H / 2.0) * zoom + pan.y),
                    );
                    let pb = point(
                        ox + px((nb.pos.x + NODE_W / 2.0) * zoom + pan.x),
                        oy + px((nb.pos.y + NODE_H / 2.0) * zoom + pan.y),
                    );
                    link_path.move_to(pa);
                    link_path.line_to(pb);
                }
                if let Ok(path) = link_path.build() {
                    window.paint_path(path, rgb(0x58a6ff).alpha(0.7));
                }

                // --- nodes -------------------------------------------------
                for n in &nodes {
                    let quad_bounds = Bounds::new(
                        point(
                            ox + px(n.pos.x * zoom + pan.x),
                            oy + px(n.pos.y * zoom + pan.y),
                        ),
                        size(px(NODE_W * zoom), px(NODE_H * zoom)),
                    );
                    window.paint_quad(
                        fill(quad_bounds, rgb(n.color))
                            .corner_radii(px(8.0 * zoom))
                            .border_widths(px(1.0))
                            .border_color(rgb(0x0d1117)),
                    );
                }
            },
        )
        .size_full()
    }
}

impl Render for SpikeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fps = self.fps.borrow().fps();
        let field_focused = self.focus_handle.is_focused(window);

        // ---- toolbar ------------------------------------------------------
        let modal_button = div()
            .id("open-modal")
            .px_3()
            .py_1()
            .bg(rgb(0x2f6fed))
            .rounded_md()
            .cursor_pointer()
            .child("Open modal")
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _event, _window, cx| {
                    this.modal_open = true;
                    cx.notify();
                }),
            );

        let toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_4()
            .px_3()
            .py_2()
            .bg(rgb(0x161b26))
            .border_b_1()
            .border_color(rgb(0x2a3140))
            .text_sm()
            .child(format!("fps {:>3.0}", fps))
            .child(format!("tick {}", self.ticks))
            .child(format!("tray clicks {}", self.tray_clicks))
            .child(format!("zoom {:.0}%", self.zoom * 100.0))
            .child("left-drag node · left/middle-drag or wheel pans · ctrl+wheel zooms")
            .child(modal_button);

        // ---- text field ----------------------------------------------------
        let field_text = if self.text.is_empty() && !field_focused {
            "click here and type...".to_string()
        } else {
            format!("{}{}", self.text, if field_focused { "|" } else { "" })
        };
        let field = div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::field_key))
            .w(px(420.0))
            .h(px(34.0))
            .px_2()
            .flex()
            .items_center()
            .bg(rgb(0x0d1117))
            .border_1()
            .border_color(if field_focused {
                rgb(0x2f6fed)
            } else {
                rgb(0x3a4254)
            })
            .rounded_md()
            .text_color(if self.text.is_empty() {
                rgb(0x6b7280)
            } else {
                rgb(0xe6ebf5)
            })
            .child(field_text);
        let field_row = div()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(rgb(0x2a3140))
            .child(field);

        // ---- scene (canvas + overlay labels) -------------------------------
        let labels: Vec<Div> = self
            .nodes
            .iter()
            .map(|n| {
                let s = self.to_screen(n.pos);
                div()
                    .absolute()
                    .left(px(s.x))
                    .top(px(s.y))
                    .w(px(NODE_W * self.zoom))
                    .h(px(NODE_H * self.zoom))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(rgb(0xffffff))
                    .child(n.name)
            })
            .collect();

        let scene = div()
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(rgb(0x0d1117))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_left_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_middle_down))
            .on_mouse_move(cx.listener(Self::on_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_button_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_button_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_button_up))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_button_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(self.scene_canvas())
            .children(labels);

        // ---- modal overlay --------------------------------------------------
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x0d1117))
            .text_color(rgb(0xe6ebf5))
            .on_key_down(cx.listener(Self::on_key))
            .child(toolbar)
            .child(field_row)
            .child(scene);

        if self.modal_open {
            root = root.child(
                div()
                    .id("modal-overlay")
                    .absolute()
                    .inset_0()
                    .bg(rgb(0x000000).alpha(0.55))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(360.0))
                            .p_4()
                            .bg(rgb(0x1f2430))
                            .rounded_lg()
                            .border_1()
                            .border_color(rgb(0x3a4254))
                            .flex()
                            .flex_col()
                            .gap_3()
                            // Swallow clicks so they don't reach the canvas.
                            .on_mouse_up(MouseButton::Left, |_event, _window, cx| {
                                cx.stop_propagation()
                            })
                            .child(div().text_lg().child("Spike modal"))
                            .child("Hand-rolled overlay: proves dialogs work.")
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_end()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("modal-cancel")
                                            .px_3()
                                            .py_1()
                                            .bg(rgb(0x3a4254))
                                            .rounded_md()
                                            .cursor_pointer()
                                            .child("Cancel")
                                            .on_mouse_up(
                                                MouseButton::Left,
                                                cx.listener(|this, _event, _window, cx| {
                                                    this.modal_open = false;
                                                    cx.notify();
                                                }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("modal-ok")
                                            .px_3()
                                            .py_1()
                                            .bg(rgb(0x2f6fed))
                                            .rounded_md()
                                            .cursor_pointer()
                                            .child("OK")
                                            .on_mouse_up(
                                                MouseButton::Left,
                                                cx.listener(|this, _event, _window, cx| {
                                                    this.modal_open = false;
                                                    cx.notify();
                                                }),
                                            ),
                                    ),
                            ),
                    ),
            );
        }

        root
    }
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        let (tx, rx) = mpsc::channel::<TrayEvent>();
        let tray = tray::install(tx);

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1100.0), px(720.0)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Yoink S5 - GPUI canvas spike".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| cx.new(move |cx| SpikeView::new(cx, rx, tray)),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
