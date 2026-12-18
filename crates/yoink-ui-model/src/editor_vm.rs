//! The topology editor model (phase 2, "Editor behaviour"): a pure state
//! machine that turns pointer and key events into an editable
//! [`yoink_layout::Layout`] draft plus read-only paint data for the view.
//! It has no GPUI dependency, no engine types and no I/O, so the whole
//! editing flow is testable without a window.
//!
//! Coordinates: [`Layout::positions`] and every `DiagramRect` the view
//! receives are in *world* (diagram) units. Pointer positions arrive in
//! *view* space (canvas pixels); `screen = world * zoom + pan` converts
//! between them. Each device node is drawn as its real monitor
//! arrangement scaled by [`NODE_SCALE`] world units per physical pixel.

use std::collections::BTreeMap;

use yoink_layout::{
    DeviceId, DiagramPoint, DiagramSize, Direction, DisplayMap, EdgeRef, Layout, LinkId, Monitor,
    MonitorId, Side, broken_links, suggest_position,
};
use yoink_proto::DEFAULT_DEVICE_NAME;

use crate::display_name;

/// World units per physical pixel: a device node is its monitor layout
/// scaled down by this factor.
pub const NODE_SCALE: f32 = 0.04;

/// World units: node edges within this distance of another device's edge
/// snap to it during a drag.
pub const SNAP_DISTANCE: f32 = 12.0;

/// Smallest zoom factor (clamped like S5's editor research suggests).
pub const ZOOM_MIN: f32 = 0.25;

/// Largest zoom factor.
pub const ZOOM_MAX: f32 = 4.0;

/// Bit in [`EditorInput::PointerMove`]'s `buttons` set while the left
/// button is held.
pub const BUTTON_BIT_LEFT: u8 = 0b0000_0001;

/// Bit in [`EditorInput::PointerMove`]'s `buttons` set while the middle
/// button is held.
pub const BUTTON_BIT_MIDDLE: u8 = 0b0000_0010;

/// Multiplicative zoom change per wheel notch (`WHEEL_NOTCH_UNITS`).
const ZOOM_STEP: f32 = 1.2;

/// Scroll delta units that count as one wheel notch (the Windows
/// `WHEEL_DELTA` convention).
const WHEEL_NOTCH_UNITS: f32 = 120.0;

/// World units a selected node moves per arrow-key nudge. A Shift-modified
/// nudge (10 units) is not expressible: `EditorKey` has no shifted-arrow
/// variant, so Shift state never reaches the model.
const NUDGE_STEP: f32 = 1.0;

/// World-unit thickness of an edge-handle strip drawn just outside a
/// monitor edge.
const HANDLE_THICKNESS: f32 = 4.0;

/// World-unit thickness of a link's edge strips.
const LINK_THICKNESS: f32 = 3.0;

/// Extra world units around a link strip that still count for clicking.
const LINK_PICK_PAD: f32 = 3.0;

/// Fraction of the viewport left as margin by [`EditorModel::fit_to_view`].
const FIT_MARGIN_FRACTION: f32 = 0.9;

/// Width of a node for a device that reports no monitors.
const EMPTY_NODE_W: f32 = 64.0;

/// Height of a node for a device that reports no monitors.
const EMPTY_NODE_H: f32 = 36.0;

/// Shown when the model has no members at all (not in a room).
const HINT_NO_ROOM: &str =
    "You are not in a room yet. Create or join a room, then arrange your screens here.";

/// Shown when this PC is the room's only member.
const HINT_ONE_DEVICE: &str =
    "Only this PC is in the room. Join the room from another PC to arrange its screens here.";

/// A point or delta. The same type serves view-space positions (pointer
/// input, [`EditorView::pan`]) and small view-space deltas (scroll).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Vec2 {
    /// Horizontal component.
    pub x: f32,
    /// Vertical component.
    pub y: f32,
}

/// A pointer button the editor understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    /// Primary button: select, drag nodes, Space+drag pans.
    Left,
    /// Middle button: drag anywhere to pan.
    Middle,
}

impl PointerButton {
    /// This button's bit in [`EditorInput::PointerMove`]'s `buttons` set.
    pub const fn bit(self) -> u8 {
        match self {
            PointerButton::Left => BUTTON_BIT_LEFT,
            PointerButton::Middle => BUTTON_BIT_MIDDLE,
        }
    }
}

/// One input event from the view. Pointer positions are in view space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditorInput {
    /// A pointer button went down at `pos` (view space).
    PointerDown {
        /// Where the press happened.
        pos: Vec2,
        /// Which button.
        button: PointerButton,
    },
    /// The pointer moved; `buttons` is the set of held buttons as a
    /// bitset ([`PointerButton::bit`]).
    PointerMove {
        /// Current pointer position.
        pos: Vec2,
        /// Held buttons (`BUTTON_BIT_LEFT`, `BUTTON_BIT_MIDDLE`).
        buttons: u8,
    },
    /// A pointer button went up at `pos` (view space).
    PointerUp {
        /// Where the release happened.
        pos: Vec2,
        /// Which button.
        button: PointerButton,
    },
    /// Wheel/trackpad scroll. Without Ctrl it pans (`delta` is added to
    /// the pan offset in view units); with Ctrl it zooms about `pos`.
    Scroll {
        /// Pointer position (the zoom anchor).
        pos: Vec2,
        /// Scroll amount in view units; 120 units is one wheel notch.
        delta: Vec2,
        /// Whether Ctrl was held.
        ctrl: bool,
    },
    /// A key event.
    Key(EditorKey),
}

/// Keys the editor consumes. `Space` carries its pressed state so the
/// model knows when the pan-drag modifier is held.
///
/// There is no Shift-modified arrow variant, so a "big nudge" cannot be
/// expressed; arrows always nudge by one world unit (see [`NUDGE_STEP`]).
/// `Delete`, `Undo` and `Redo` are accepted and ignored until the link
/// operations land (P2-T5b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorKey {
    /// Cycle selection forward: devices, then links, then nothing.
    Tab,
    /// Cycle selection backward.
    ShiftTab,
    /// Nudge the selected node left one world unit.
    ArrowLeft,
    /// Nudge the selected node right one world unit.
    ArrowRight,
    /// Nudge the selected node up one world unit.
    ArrowUp,
    /// Nudge the selected node down one world unit.
    ArrowDown,
    /// Delete the selection. Reserved for P2-T5b; ignored for now.
    Delete,
    /// Clear the selection and any in-flight draft.
    Escape,
    /// Undo a committed layout change. Reserved for P2-T5b.
    Undo,
    /// Redo an undone layout change. Reserved for P2-T5b.
    Redo,
    /// Space held (`true`) enables a left-drag pan; released (`false`)
    /// ends it.
    Space(bool),
}

/// What the model wants the view or app to do in response to input.
#[derive(Debug, Clone, PartialEq)]
pub enum EditorOutput {
    /// Paint data changed; redraw.
    NeedsRepaint,
    /// Commit `layout` — the app turns this into
    /// `Command::ReplaceLayout`. `base_revision` is the revision the edit
    /// was made on top of; the engine rejects stale bases.
    ApplyLayout {
        /// The layout revision the change is based on.
        base_revision: u64,
        /// The proposed layout, revision set to `base_revision + 1`.
        layout: Layout,
    },
}

/// What the model needs from the engine: the current room, layout and
/// member list, in plain layout types. `state_from_snapshot` (P2-T5b)
/// fills this from a `yoink_core::Snapshot`.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorState {
    /// The device this app runs on.
    pub this_device: DeviceId,
    /// The device hosting the room (the layout's only writer).
    pub host_device: DeviceId,
    /// Whether this device may edit the layout (it is the host).
    pub editable: bool,
    /// The engine's current layout revision.
    pub revision: u64,
    /// The committed layout.
    pub layout: Layout,
    /// The room's members, including this device.
    pub members: Vec<EditorMember>,
}

/// One room member as the editor needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorMember {
    /// The member's device id.
    pub device: DeviceId,
    /// Display name.
    pub name: String,
    /// Whether the host currently reaches the device.
    pub online: bool,
    /// The device's monitors (last reported while offline).
    pub monitors: Vec<Monitor>,
}

/// Read-only paint data for the view: plain geometry in world units,
/// no GPUI types.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorView {
    /// View-space offset of the world origin: `screen = world * zoom + pan`.
    pub pan: Vec2,
    /// World-to-view scale.
    pub zoom: f32,
    /// Device nodes in paint order; the last entry draws on top.
    pub nodes: Vec<NodeView>,
    /// One per layout link, with each end's edge strip.
    pub links: Vec<LinkView>,
    /// Draggable outer-edge handles for the selected device (empty
    /// unless the model is editable and a device is selected).
    pub handles: Vec<HandleView>,
    /// The in-progress link drag or touch proposal — `None` until the
    /// link operations land in P2-T5b.
    pub preview: Option<LinkPreview>,
    /// The current selection, mirrored for the view's convenience.
    pub selection: Option<Selection>,
    /// Plain-English guidance when the canvas is empty or near-empty.
    pub empty_hint: Option<String>,
}

/// One device node in diagram space: its outer rect is the scaled union
/// of the device's monitor rects.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeView {
    /// The device.
    pub device: DeviceId,
    /// Sanitised display name.
    pub name: String,
    /// Whether the host currently reaches the device.
    pub online: bool,
    /// This node is the PC the app runs on.
    pub is_self: bool,
    /// This node hosts the room.
    pub is_host: bool,
    /// Top-left corner in diagram space.
    pub origin: DiagramPoint,
    /// Scaled union of the monitor rects (or a fixed placeholder when
    /// the device reported none).
    pub size: DiagramSize,
    /// Each monitor's rect in diagram space; all lie inside the node rect.
    pub monitors: Vec<(MonitorId, DiagramRect)>,
}

/// A rectangle in diagram space (top-left + size).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiagramRect {
    /// Top-left corner.
    pub origin: DiagramPoint,
    /// Extent.
    pub size: DiagramSize,
}

/// One link for painting: both edge strips in diagram space.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkView {
    /// The link's id inside the layout.
    pub id: LinkId,
    /// Edge strip for the `a` end (zero-size if the end is missing).
    pub a: DiagramRect,
    /// Edge strip for the `b` end (zero-size if the end is missing).
    pub b: DiagramRect,
    /// The link's traversal direction.
    pub direction: Direction,
    /// An end names a missing device or monitor (kept until it returns).
    pub broken: bool,
}

/// A draggable outer-edge handle on the selected device.
#[derive(Debug, Clone, PartialEq)]
pub struct HandleView {
    /// The device owning the edge.
    pub device: DeviceId,
    /// The monitor whose edge is exposed.
    pub monitor: MonitorId,
    /// Which edge of the monitor.
    pub side: Side,
    /// The covered pixel range along the edge, as offsets from the edge
    /// start in the same units [`yoink_layout::Span::to_px`] produces.
    pub span_px: (i32, i32),
    /// Where to draw the handle: a thin strip just outside the edge.
    pub strip: DiagramRect,
    /// Whether a link dragged onto it now would be accepted — always
    /// `true` until link dragging lands in P2-T5b.
    pub compatible: bool,
}

/// A link being drawn or proposed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkPreview {
    /// Where the preview starts (the dragged handle's edge).
    pub from: DiagramPoint,
    /// The current pointer end.
    pub to: DiagramPoint,
    /// The compatible edge under the pointer, if any.
    pub target: Option<(DeviceId, Side)>,
    /// Whether releasing now would create a valid link.
    pub valid: bool,
}

/// The current target of keyboard selection and editing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// A device node.
    Device(DeviceId),
    /// A layout link.
    Link(LinkId),
}

/// The editor's mutable state: the committed base layout, a working
/// draft, the viewport, any in-flight drag and the selection.
#[derive(Debug)]
pub struct EditorModel {
    editable: bool,
    this_device: DeviceId,
    host_device: DeviceId,
    /// The engine's revision for `base`; bumped optimistically after
    /// each emitted `ApplyLayout` so consecutive edits chain.
    revision: u64,
    /// The layout last synced from the engine (or optimistically
    /// committed).
    base: Layout,
    /// The working layout the view draws. Equals `base` except while a
    /// node drag is in flight, when it keeps the old base plus the
    /// dragged node's live position.
    draft: Layout,
    members: Vec<EditorMember>,
    pan: Vec2,
    zoom: f32,
    space_held: bool,
    drag: Option<Drag>,
    selection: Option<Selection>,
}

impl Default for EditorModel {
    fn default() -> Self {
        Self::new()
    }
}

/// An in-progress pointer drag.
#[derive(Debug, Clone, Copy)]
enum Drag {
    /// Panning by middle button or Space+left.
    Pan { last: Vec2, button: PointerButton },
    /// Moving a node. `grab` is the world-space offset from the node's
    /// origin to the pointer at drag start; `start` is the node's origin
    /// then.
    Node {
        device: DeviceId,
        grab: Vec2,
        start: DiagramPoint,
    },
}

/// What a world-space point hits, in priority order.
enum Hit {
    /// Nothing.
    Empty,
    /// A device node body.
    Node(DeviceId),
    /// A link's edge strip.
    Link(LinkId),
    /// An edge handle of the selected device (link dragging lands in
    /// P2-T5b; for now grabbing a handle is a no-op that must still beat
    /// the node body underneath).
    Handle,
}

impl EditorModel {
    /// An empty, read-only model at 1x zoom.
    pub fn new() -> Self {
        Self {
            editable: false,
            this_device: DeviceId([0; 32]),
            host_device: DeviceId([0; 32]),
            revision: 0,
            base: Layout::default(),
            draft: Layout::default(),
            members: Vec::new(),
            pan: Vec2::default(),
            zoom: 1.0,
            space_held: false,
            drag: None,
            selection: None,
        }
    }

    /// Adopt the latest engine state. If a node drag is in flight it
    /// keeps drawing on the old base; the drag's final position is
    /// rebased onto the new base when the pointer is released.
    pub fn sync(&mut self, state: &EditorState) {
        self.this_device = state.this_device;
        self.host_device = state.host_device;
        self.editable = state.editable;
        self.revision = state.revision;
        self.base = state.layout.clone();
        self.members = state.members.clone();
        if !matches!(self.drag, Some(Drag::Node { .. })) {
            self.draft = self.base.clone();
        }
        // Drop a selection that names a gone device or link.
        let gone = match self.selection {
            Some(Selection::Device(d)) => !self.members.iter().any(|m| m.device == d),
            Some(Selection::Link(id)) => !self.draft.links.iter().any(|l| l.id == id),
            None => false,
        };
        if gone {
            self.selection = None;
        }
    }

    /// Feed one input event; returns what the view should do.
    pub fn handle(&mut self, input: EditorInput) -> Vec<EditorOutput> {
        // Non-finite input (NaN/inf) can never be a real pointer event;
        // dropping it here keeps it out of pan/zoom math and out of any
        // `ApplyLayout` the model emits.
        let finite = match &input {
            EditorInput::PointerDown { pos, .. }
            | EditorInput::PointerMove { pos, .. }
            | EditorInput::PointerUp { pos, .. } => pos.x.is_finite() && pos.y.is_finite(),
            EditorInput::Scroll { pos, delta, .. } => {
                pos.x.is_finite() && pos.y.is_finite() && delta.x.is_finite() && delta.y.is_finite()
            }
            EditorInput::Key(_) => true,
        };
        if !finite {
            return Vec::new();
        }
        match input {
            EditorInput::PointerDown { pos, button } => self.pointer_down(pos, button),
            EditorInput::PointerMove { pos, buttons } => self.pointer_move(pos, buttons),
            EditorInput::PointerUp { button, .. } => self.pointer_up(button),
            EditorInput::Scroll { pos, delta, ctrl } => self.scroll(pos, delta, ctrl),
            EditorInput::Key(key) => self.key(key),
        }
    }

    /// Read-only paint data for the view.
    pub fn view(&self) -> EditorView {
        let positions = self.positions();
        let geoms = self.node_geoms(&positions);
        let displays = self.display_map();
        let broken = broken_links(&self.draft, &displays);
        EditorView {
            pan: self.pan,
            zoom: self.zoom,
            nodes: self
                .paint_order()
                .iter()
                .filter_map(|&i| {
                    geoms
                        .get(&self.members[i].device)
                        .map(|g| self.node_view(&self.members[i], g))
                })
                .collect(),
            links: self
                .draft
                .links
                .iter()
                .map(|l| LinkView {
                    id: l.id,
                    a: self.edge_strip(&l.a, &geoms),
                    b: self.edge_strip(&l.b, &geoms),
                    direction: l.direction,
                    broken: broken.contains(&l.id),
                })
                .collect(),
            handles: self.handles(&geoms),
            preview: None,
            selection: self.selection,
            empty_hint: match self.members.len() {
                0 => Some(HINT_NO_ROOM.to_owned()),
                1 => Some(HINT_ONE_DEVICE.to_owned()),
                _ => None,
            },
        }
    }

    /// The current selection.
    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    /// Set pan and zoom so every node fits inside `viewport` (view-space
    /// size) with a [`FIT_MARGIN_FRACTION`] margin. With no nodes, world
    /// origin is centred at 1x.
    pub fn fit_to_view(&mut self, viewport: Vec2) -> Vec<EditorOutput> {
        let positions = self.positions();
        let geoms = self.node_geoms(&positions);
        let mut bbox: Option<(f32, f32, f32, f32)> = None;
        for geom in geoms.values() {
            let (l, t) = (geom.origin.x, geom.origin.y);
            let (r, b) = (l + geom.size.w, t + geom.size.h);
            bbox = Some(match bbox {
                None => (l, t, r, b),
                Some((bl, bt, br, bb)) => (bl.min(l), bt.min(t), br.max(r), bb.max(b)),
            });
        }
        match bbox {
            None => {
                self.zoom = 1.0;
                self.pan = mul(viewport, 0.5);
            }
            Some((l, t, r, b)) => {
                let (cw, ch) = (r - l, b - t);
                let usable = mul(viewport, FIT_MARGIN_FRACTION);
                let fit = if cw > 0.0 && ch > 0.0 {
                    (usable.x / cw).min(usable.y / ch)
                } else {
                    ZOOM_MAX
                };
                self.zoom = fit.clamp(ZOOM_MIN, ZOOM_MAX);
                let centre = Vec2 {
                    x: (l + r) / 2.0,
                    y: (t + b) / 2.0,
                };
                self.pan = sub(mul(viewport, 0.5), mul(centre, self.zoom));
            }
        }
        vec![EditorOutput::NeedsRepaint]
    }

    /// View-space point to world space: `world = (view - pan) / zoom`.
    fn to_world(&self, view_pos: Vec2) -> Vec2 {
        Vec2 {
            x: (view_pos.x - self.pan.x) / self.zoom,
            y: (view_pos.y - self.pan.y) / self.zoom,
        }
    }

    fn pointer_down(&mut self, pos: Vec2, button: PointerButton) -> Vec<EditorOutput> {
        if self.drag.is_some() {
            return Vec::new();
        }
        if button == PointerButton::Middle || (button == PointerButton::Left && self.space_held) {
            self.drag = Some(Drag::Pan { last: pos, button });
            return Vec::new();
        }
        let world = self.to_world(pos);
        match self.hit_test(world) {
            // Grabbing an edge handle is reserved for the link drag in
            // P2-T5b; the hit still wins over the node body.
            Hit::Handle => Vec::new(),
            Hit::Node(d) => {
                let out = self.set_selection(Some(Selection::Device(d)));
                if self.editable {
                    let origin = self
                        .positions()
                        .get(&d)
                        .copied()
                        .unwrap_or(DiagramPoint { x: 0.0, y: 0.0 });
                    self.drag = Some(Drag::Node {
                        device: d,
                        grab: Vec2 {
                            x: world.x - origin.x,
                            y: world.y - origin.y,
                        },
                        start: origin,
                    });
                }
                out
            }
            Hit::Link(id) => self.set_selection(Some(Selection::Link(id))),
            Hit::Empty => self.set_selection(None),
        }
    }

    fn pointer_move(&mut self, pos: Vec2, buttons: u8) -> Vec<EditorOutput> {
        match self.drag {
            Some(Drag::Pan { last, button }) => {
                if buttons & button.bit() == 0 {
                    // The button went away without a PointerUp (missed
                    // event); stop panning.
                    self.drag = None;
                    return Vec::new();
                }
                self.pan = add(self.pan, sub(pos, last));
                self.drag = Some(Drag::Pan { last: pos, button });
                vec![EditorOutput::NeedsRepaint]
            }
            Some(Drag::Node { device, grab, .. }) => {
                if !self.editable || buttons & BUTTON_BIT_LEFT == 0 {
                    return self.finish_node_drag();
                }
                let world = self.to_world(pos);
                let raw = DiagramPoint {
                    x: world.x - grab.x,
                    y: world.y - grab.y,
                };
                let snapped = self.snap_position(device, raw);
                self.draft.positions.insert(device, snapped);
                vec![EditorOutput::NeedsRepaint]
            }
            None => Vec::new(),
        }
    }

    fn pointer_up(&mut self, button: PointerButton) -> Vec<EditorOutput> {
        match self.drag {
            Some(Drag::Pan { button: b, .. }) if b == button => {
                self.drag = None;
                Vec::new()
            }
            Some(Drag::Node { .. }) if button == PointerButton::Left => self.finish_node_drag(),
            _ => Vec::new(),
        }
    }

    /// End a node drag: commit the draft position of the dragged device
    /// onto the latest base in one `ApplyLayout`. A press that never
    /// moved (or that lost editability) applies nothing.
    fn finish_node_drag(&mut self) -> Vec<EditorOutput> {
        let Some(Drag::Node { device, start, .. }) = self.drag.take() else {
            return Vec::new();
        };
        if !self.editable {
            self.draft = self.base.clone();
            return Vec::new();
        }
        match self.draft.positions.get(&device).copied() {
            Some(pos) if pos != start => self.commit_position(device, pos),
            _ => {
                // Nothing moved: catch the draft up to the (possibly
                // re-synced) base and apply nothing.
                self.draft = self.base.clone();
                Vec::new()
            }
        }
    }

    fn scroll(&mut self, pos: Vec2, delta: Vec2, ctrl: bool) -> Vec<EditorOutput> {
        if ctrl {
            // Zoom about the cursor: the world point under `pos` stays
            // fixed, so `pan = pos - world * new_zoom`.
            let world = self.to_world(pos);
            let factor = ZOOM_STEP.powf(delta.y / WHEEL_NOTCH_UNITS);
            let new_zoom = (self.zoom * factor).clamp(ZOOM_MIN, ZOOM_MAX);
            if new_zoom == self.zoom {
                return Vec::new();
            }
            self.pan = sub(pos, mul(world, new_zoom));
            self.zoom = new_zoom;
        } else {
            self.pan = add(self.pan, delta);
        }
        vec![EditorOutput::NeedsRepaint]
    }

    fn key(&mut self, key: EditorKey) -> Vec<EditorOutput> {
        match key {
            EditorKey::Tab => self.cycle_selection(true),
            EditorKey::ShiftTab => self.cycle_selection(false),
            EditorKey::ArrowLeft => self.nudge(-NUDGE_STEP, 0.0),
            EditorKey::ArrowRight => self.nudge(NUDGE_STEP, 0.0),
            EditorKey::ArrowUp => self.nudge(0.0, -NUDGE_STEP),
            EditorKey::ArrowDown => self.nudge(0.0, NUDGE_STEP),
            EditorKey::Escape => {
                let had_drag = match self.drag {
                    Some(Drag::Node { .. }) => {
                        self.draft = self.base.clone();
                        true
                    }
                    Some(Drag::Pan { .. }) => true,
                    None => false,
                };
                self.drag = None;
                let had_selection = self.selection.take().is_some();
                if had_drag || had_selection {
                    vec![EditorOutput::NeedsRepaint]
                } else {
                    Vec::new()
                }
            }
            // Link ops and history land in P2-T5b.
            EditorKey::Delete | EditorKey::Undo | EditorKey::Redo => Vec::new(),
            EditorKey::Space(held) => {
                self.space_held = held;
                if !held
                    && matches!(
                        self.drag,
                        Some(Drag::Pan {
                            button: PointerButton::Left,
                            ..
                        })
                    )
                {
                    self.drag = None;
                }
                Vec::new()
            }
        }
    }

    /// Move the selection to the next (`forward`) or previous selectable:
    /// devices in member order, then links in layout order, then none.
    fn cycle_selection(&mut self, forward: bool) -> Vec<EditorOutput> {
        let mut items: Vec<Selection> = self
            .members
            .iter()
            .map(|m| Selection::Device(m.device))
            .collect();
        items.extend(self.draft.links.iter().map(|l| Selection::Link(l.id)));
        let next = match self.selection {
            None => {
                if forward {
                    items.first().copied()
                } else {
                    items.last().copied()
                }
            }
            Some(s) => match items.iter().position(|x| *x == s) {
                Some(i) if forward => items.get(i + 1).copied(),
                Some(0) => None,
                Some(i) => items.get(i - 1).copied(),
                // A stale selection restarts the cycle.
                None => {
                    if forward {
                        items.first().copied()
                    } else {
                        items.last().copied()
                    }
                }
            },
        };
        self.set_selection(next)
    }

    /// Nudge the selected node by `(dx, dy)` world units and apply the
    /// new position immediately.
    fn nudge(&mut self, dx: f32, dy: f32) -> Vec<EditorOutput> {
        if !self.editable {
            return Vec::new();
        }
        let Some(Selection::Device(d)) = self.selection else {
            return Vec::new();
        };
        let Some(&cur) = self.positions().get(&d) else {
            return Vec::new();
        };
        self.commit_position(
            d,
            DiagramPoint {
                x: cur.x + dx,
                y: cur.y + dy,
            },
        )
    }

    /// Emit `ApplyLayout` for `layout` (its revision becomes
    /// `self.revision + 1`) and adopt it as the new base so consecutive
    /// edits chain while the engine's sync is still in flight.
    fn commit_layout(&mut self, mut layout: Layout) -> Vec<EditorOutput> {
        layout.revision = self.revision + 1;
        let out = vec![EditorOutput::ApplyLayout {
            base_revision: self.revision,
            layout: layout.clone(),
        }];
        self.revision += 1;
        self.base = layout.clone();
        self.draft = layout;
        out
    }

    /// Commit one device position onto the latest base.
    fn commit_position(&mut self, device: DeviceId, pos: DiagramPoint) -> Vec<EditorOutput> {
        let mut layout = self.base.clone();
        layout.positions.insert(device, pos);
        self.commit_layout(layout)
    }

    /// Change the selection, repainting when it actually changed.
    fn set_selection(&mut self, next: Option<Selection>) -> Vec<EditorOutput> {
        if self.selection == next {
            return Vec::new();
        }
        self.selection = next;
        vec![EditorOutput::NeedsRepaint]
    }

    /// Every member's position: stored positions plus a
    /// [`suggest_position`] fallback for members the layout does not
    /// place yet (suggested one by one, so fallbacks never pile up).
    fn positions(&self) -> BTreeMap<DeviceId, DiagramPoint> {
        let mut pos = self.draft.positions.clone();
        for m in &self.members {
            if !pos.contains_key(&m.device) {
                let p = suggest_position(&pos);
                pos.insert(m.device, p);
            }
        }
        pos
    }

    /// Paint order for nodes: member order, with the dragged node last
    /// (on top).
    fn paint_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.members.len()).collect();
        if let Some(Drag::Node { device, .. }) = self.drag
            && let Some(i) = order.iter().position(|&m| self.members[m].device == device)
        {
            order.remove(i);
            order.push(i);
        }
        order
    }

    /// The room's monitors as a [`DisplayMap`] for `yoink_layout` helpers.
    fn display_map(&self) -> DisplayMap {
        let mut map = DisplayMap::new();
        for m in &self.members {
            map.set(m.device, m.monitors.clone());
        }
        map
    }

    /// Each member's [`NodeGeom`], keyed by device.
    fn node_geoms(
        &self,
        positions: &BTreeMap<DeviceId, DiagramPoint>,
    ) -> BTreeMap<DeviceId, NodeGeom> {
        self.members
            .iter()
            .map(|m| {
                let origin = positions
                    .get(&m.device)
                    .copied()
                    .unwrap_or(DiagramPoint { x: 0.0, y: 0.0 });
                (m.device, NodeGeom::of(m, origin))
            })
            .collect()
    }

    /// What a world-space point hits, in paint-priority order: the
    /// selected device's edge handles, then node bodies topmost first,
    /// then link strips.
    fn hit_test(&self, world: Vec2) -> Hit {
        let positions = self.positions();
        let geoms = self.node_geoms(&positions);
        if self.editable
            && self
                .handles(&geoms)
                .iter()
                .any(|h| rect_contains(h.strip, world))
        {
            return Hit::Handle;
        }
        for &i in self.paint_order().iter().rev() {
            let Some(geom) = geoms.get(&self.members[i].device) else {
                continue;
            };
            if rect_contains(
                DiagramRect {
                    origin: geom.origin,
                    size: geom.size,
                },
                world,
            ) {
                return Hit::Node(self.members[i].device);
            }
        }
        for link in &self.draft.links {
            for end in [&link.a, &link.b] {
                let strip = self.edge_strip(end, &geoms);
                let padded = DiagramRect {
                    origin: DiagramPoint {
                        x: strip.origin.x - LINK_PICK_PAD,
                        y: strip.origin.y - LINK_PICK_PAD,
                    },
                    size: DiagramSize {
                        w: strip.size.w + 2.0 * LINK_PICK_PAD,
                        h: strip.size.h + 2.0 * LINK_PICK_PAD,
                    },
                };
                if rect_contains(padded, world) {
                    return Hit::Link(link.id);
                }
            }
        }
        Hit::Empty
    }

    /// A node's [`NodeView`].
    fn node_view(&self, member: &EditorMember, geom: &NodeGeom) -> NodeView {
        NodeView {
            device: member.device,
            name: display_name(&member.name, DEFAULT_DEVICE_NAME),
            online: member.online,
            is_self: member.device == self.this_device,
            is_host: member.device == self.host_device,
            origin: geom.origin,
            size: geom.size,
            monitors: member
                .monitors
                .iter()
                .filter(|m| m.rect.is_valid())
                .map(|m| (m.id.clone(), geom.monitor_rect(m)))
                .collect(),
        }
    }

    /// The diagram-space strip a link end paints on its monitor edge:
    /// `span` mapped onto the edge and thickened [`LINK_THICKNESS`]
    /// world units outward. Missing devices or monitors give a zero-size
    /// rect at the node's origin (the view skips painting those).
    fn edge_strip(&self, end: &EdgeRef, geoms: &BTreeMap<DeviceId, NodeGeom>) -> DiagramRect {
        let zero = |p: DiagramPoint| DiagramRect {
            origin: p,
            size: DiagramSize { w: 0.0, h: 0.0 },
        };
        let Some(member) = self.members.iter().find(|m| m.device == end.device) else {
            return zero(DiagramPoint { x: 0.0, y: 0.0 });
        };
        let Some(geom) = geoms.get(&end.device) else {
            return zero(DiagramPoint { x: 0.0, y: 0.0 });
        };
        let Some(mon) = member
            .monitors
            .iter()
            .find(|m| m.id == end.monitor && m.rect.is_valid())
        else {
            return zero(geom.origin);
        };
        let mr = geom.monitor_rect(mon);
        let (s0, s1) = match end.side {
            Side::Left | Side::Right => {
                let (a, b) = end.span.to_px(mon.rect.height());
                (a as f32 * NODE_SCALE, b as f32 * NODE_SCALE)
            }
            Side::Top | Side::Bottom => {
                let (a, b) = end.span.to_px(mon.rect.width());
                (a as f32 * NODE_SCALE, b as f32 * NODE_SCALE)
            }
        };
        strip_at_edge(mr, end.side, s0, s1 - s0, LINK_THICKNESS)
    }

    /// Edge handles for the selected device when the model is editable:
    /// one per exposed (outer) segment of each monitor's edges.
    fn handles(&self, geoms: &BTreeMap<DeviceId, NodeGeom>) -> Vec<HandleView> {
        if !self.editable {
            return Vec::new();
        }
        let Some(Selection::Device(d)) = self.selection else {
            return Vec::new();
        };
        let Some(member) = self.members.iter().find(|m| m.device == d) else {
            return Vec::new();
        };
        let Some(geom) = geoms.get(&d) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, mon) in member.monitors.iter().enumerate() {
            if !mon.rect.is_valid() {
                continue;
            }
            let mr = geom.monitor_rect(mon);
            for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
                for (s0, s1) in outer_segments(&member.monitors, i, side) {
                    let (o0, o1) = (s0 as f32 * NODE_SCALE, s1 as f32 * NODE_SCALE);
                    let strip = strip_at_edge(mr, side, o0, o1 - o0, HANDLE_THICKNESS);
                    out.push(HandleView {
                        device: d,
                        monitor: mon.id.clone(),
                        side,
                        span_px: (s0, s1),
                        strip,
                        compatible: true,
                    });
                }
            }
        }
        out
    }

    /// Apply edge snapping to `raw`: for each axis, the smallest move
    /// within [`SNAP_DISTANCE`] that aligns one of the dragged node's
    /// edges with another node's edge.
    fn snap_position(&self, device: DeviceId, raw: DiagramPoint) -> DiagramPoint {
        let positions = self.positions();
        let Some(member) = self.members.iter().find(|m| m.device == device) else {
            return raw;
        };
        let dragged = NodeGeom::of(member, raw);
        let (dl, dt) = (raw.x, raw.y);
        let (dr, db) = (raw.x + dragged.size.w, raw.y + dragged.size.h);
        let mut best_dx: Option<f32> = None;
        let mut best_dy: Option<f32> = None;
        for m in &self.members {
            if m.device == device {
                continue;
            }
            let Some(&o) = positions.get(&m.device) else {
                continue;
            };
            let g = NodeGeom::of(m, o);
            let (l, t) = (o.x, o.y);
            let (r, b) = (o.x + g.size.w, o.y + g.size.h);
            for dx in [l - dl, r - dl, l - dr, r - dr] {
                if dx.abs() <= SNAP_DISTANCE && best_dx.is_none_or(|b| dx.abs() < b.abs()) {
                    best_dx = Some(dx);
                }
            }
            for dy in [t - dt, b - dt, t - db, b - db] {
                if dy.abs() <= SNAP_DISTANCE && best_dy.is_none_or(|b| dy.abs() < b.abs()) {
                    best_dy = Some(dy);
                }
            }
        }
        DiagramPoint {
            x: raw.x + best_dx.unwrap_or(0.0),
            y: raw.y + best_dy.unwrap_or(0.0),
        }
    }
}

/// A node's place in diagram space plus the pixel-space bounding box of
/// its monitors, used to lay out monitor rects, handles and link strips.
#[derive(Debug, Clone, Copy)]
struct NodeGeom {
    /// Node top-left in diagram space.
    origin: DiagramPoint,
    /// Scaled monitor-union size.
    size: DiagramSize,
    /// Left edge of the monitor bounding box, device pixels.
    bbox_left_px: i32,
    /// Top edge of the monitor bounding box, device pixels.
    bbox_top_px: i32,
}

impl NodeGeom {
    /// The geometry of `member`'s node when placed at `origin`.
    /// Devices with no valid monitors get a fixed placeholder box.
    fn of(member: &EditorMember, origin: DiagramPoint) -> Self {
        let mut bbox: Option<(i32, i32, i32, i32)> = None;
        for m in &member.monitors {
            if !m.rect.is_valid() {
                continue;
            }
            let r = m.rect;
            bbox = Some(match bbox {
                None => (r.left, r.top, r.right, r.bottom),
                Some((l, t, rr, b)) => (
                    l.min(r.left),
                    t.min(r.top),
                    rr.max(r.right),
                    b.max(r.bottom),
                ),
            });
        }
        match bbox {
            Some((l, t, r, b)) => Self {
                origin,
                size: DiagramSize {
                    w: (r - l) as f32 * NODE_SCALE,
                    h: (b - t) as f32 * NODE_SCALE,
                },
                bbox_left_px: l,
                bbox_top_px: t,
            },
            None => Self {
                origin,
                size: DiagramSize {
                    w: EMPTY_NODE_W,
                    h: EMPTY_NODE_H,
                },
                bbox_left_px: 0,
                bbox_top_px: 0,
            },
        }
    }

    /// A monitor's rect in diagram space, inside the node.
    fn monitor_rect(&self, m: &Monitor) -> DiagramRect {
        DiagramRect {
            origin: DiagramPoint {
                x: self.origin.x + (m.rect.left - self.bbox_left_px) as f32 * NODE_SCALE,
                y: self.origin.y + (m.rect.top - self.bbox_top_px) as f32 * NODE_SCALE,
            },
            size: DiagramSize {
                w: m.rect.width() as f32 * NODE_SCALE,
                h: m.rect.height() as f32 * NODE_SCALE,
            },
        }
    }
}

/// The thin rect just outside `rect`'s `side` edge, covering `len` world
/// units of the edge starting `offset` units from its start, `thickness`
/// deep.
fn strip_at_edge(
    rect: DiagramRect,
    side: Side,
    offset: f32,
    len: f32,
    thickness: f32,
) -> DiagramRect {
    let (x, y, w, h) = match side {
        Side::Left => (
            rect.origin.x - thickness,
            rect.origin.y + offset,
            thickness,
            len,
        ),
        Side::Right => (
            rect.origin.x + rect.size.w,
            rect.origin.y + offset,
            thickness,
            len,
        ),
        Side::Top => (
            rect.origin.x + offset,
            rect.origin.y - thickness,
            len,
            thickness,
        ),
        Side::Bottom => (
            rect.origin.x + offset,
            rect.origin.y + rect.size.h,
            len,
            thickness,
        ),
    };
    DiagramRect {
        origin: DiagramPoint { x, y },
        size: DiagramSize { w, h },
    }
}

/// Whether a world-space point lies inside a diagram rect (inclusive).
fn rect_contains(r: DiagramRect, p: Vec2) -> bool {
    p.x >= r.origin.x
        && p.x <= r.origin.x + r.size.w
        && p.y >= r.origin.y
        && p.y <= r.origin.y + r.size.h
}

/// The segments of `monitors[idx]`'s `side` edge that no other monitor of
/// the same device is adjacent to (spec 3.5's "outer edge"), as pixel
/// offsets from the edge start — the same units [`yoink_layout::Span::to_px`] produces.
fn outer_segments(monitors: &[Monitor], idx: usize, side: Side) -> Vec<(i32, i32)> {
    let rect = monitors[idx].rect;
    let (lo, hi) = match side {
        Side::Left | Side::Right => (rect.top, rect.bottom),
        Side::Top | Side::Bottom => (rect.left, rect.right),
    };
    if lo >= hi {
        return Vec::new();
    }
    // Axis ranges of every monitor sharing that edge line.
    let mut covered: Vec<(i32, i32)> = monitors
        .iter()
        .enumerate()
        .filter(|(i, o)| {
            if *i == idx {
                return false;
            }
            let o = o.rect;
            match side {
                Side::Left => o.right == rect.left,
                Side::Right => o.left == rect.right,
                Side::Top => o.bottom == rect.top,
                Side::Bottom => o.top == rect.bottom,
            }
        })
        .map(|(_, o)| match side {
            Side::Left | Side::Right => (o.rect.top, o.rect.bottom),
            Side::Top | Side::Bottom => (o.rect.left, o.rect.right),
        })
        .collect();
    covered.sort_unstable();
    // Sweep covered half-open intervals off [lo, hi).
    let mut out = Vec::new();
    let mut cur = lo;
    for (cl, ch) in covered {
        if ch <= cur {
            continue;
        }
        if cl > cur {
            out.push((cur, cl.min(hi)));
        }
        cur = cur.max(ch);
        if cur >= hi {
            return out;
        }
    }
    if cur < hi {
        out.push((cur, hi));
    }
    out
}

fn add(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 {
        x: a.x + b.x,
        y: a.y + b.y,
    }
}

fn sub(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 {
        x: a.x - b.x,
        y: a.y - b.y,
    }
}

fn mul(a: Vec2, s: f32) -> Vec2 {
    Vec2 {
        x: a.x * s,
        y: a.y * s,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use yoink_layout::{PxRect, Span};

    use super::*;

    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    fn monitor(id: &str, left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
        Monitor {
            id: MonitorId(id.to_string()),
            rect: PxRect {
                left,
                top,
                right,
                bottom,
            },
            scale_percent: 100,
            primary: false,
        }
    }

    fn member(id: u8, name: &str, online: bool, monitors: Vec<Monitor>) -> EditorMember {
        EditorMember {
            device: device(id),
            name: name.to_string(),
            online,
            monitors,
        }
    }

    /// A state in which device 1 hosts and this app is the host:
    /// `editable` is true. `members` must already include every device.
    fn state(revision: u64, layout: Layout, members: Vec<EditorMember>) -> EditorState {
        EditorState {
            this_device: device(1),
            host_device: device(1),
            editable: true,
            revision,
            layout,
            members,
        }
    }

    fn layout(
        revision: u64,
        positions: &[(u8, (f32, f32))],
        links: Vec<yoink_layout::Link>,
    ) -> Layout {
        Layout {
            revision,
            links,
            positions: positions
                .iter()
                .map(|(d, (x, y))| (device(*d), DiagramPoint { x: *x, y: *y }))
                .collect(),
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    fn close_pt(a: DiagramPoint, b: DiagramPoint) -> bool {
        close(a.x, b.x) && close(a.y, b.y)
    }

    fn edge(dev: u8, monitor: &str, side: Side, span: Span) -> EdgeRef {
        EdgeRef {
            device: device(dev),
            monitor: MonitorId(monitor.to_string()),
            side,
            span,
        }
    }

    fn link(id: u64, a: EdgeRef, b: EdgeRef) -> yoink_layout::Link {
        yoink_layout::Link {
            id: LinkId(id),
            a,
            b,
            direction: Direction::Both,
        }
    }

    /// World-space point to view-space pointer position at zoom 1, pan 0.
    fn at(x: f32, y: f32) -> Vec2 {
        Vec2 { x, y }
    }

    fn applies(outputs: Vec<EditorOutput>) -> Vec<Layout> {
        outputs
            .into_iter()
            .filter_map(|o| match o {
                EditorOutput::ApplyLayout { layout, .. } => Some(layout),
                EditorOutput::NeedsRepaint => None,
            })
            .collect()
    }

    /// Two 1000x1000-px devices: d1 (40x40 world) at `p1`, d2 at `p2`.
    fn two_nodes(p1: (f32, f32), p2: (f32, f32)) -> EditorState {
        let members = vec![
            member(1, "Desk PC", true, vec![monitor("m1", 0, 0, 1000, 1000)]),
            member(2, "Laptop", true, vec![monitor("m1", 0, 0, 1000, 1000)]),
        ];
        state(5, layout(5, &[(1, p1), (2, p2)], vec![]), members)
    }

    #[test]
    fn pan_zoom_and_fit_math() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        // Middle-drag pans by the view-space delta.
        m.handle(EditorInput::PointerDown {
            pos: at(100.0, 100.0),
            button: PointerButton::Middle,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(130.0, 115.0),
            buttons: BUTTON_BIT_MIDDLE,
        });
        m.handle(EditorInput::PointerUp {
            pos: at(130.0, 115.0),
            button: PointerButton::Middle,
        });
        assert_eq!(m.view().pan, at(30.0, 15.0));

        // A plain wheel scroll pans too.
        m.handle(EditorInput::Scroll {
            pos: at(0.0, 0.0),
            delta: at(10.0, -5.0),
            ctrl: false,
        });
        assert_eq!(m.view().pan, at(40.0, 10.0));

        // Ctrl+wheel zooms in about the cursor: the world point under it
        // must not move.
        let cursor = at(200.0, 150.0);
        let world_before = m.to_world(cursor);
        let zoom_before = m.view().zoom;
        let out = m.handle(EditorInput::Scroll {
            pos: cursor,
            delta: at(0.0, 120.0),
            ctrl: true,
        });
        assert_eq!(out, vec![EditorOutput::NeedsRepaint]);
        let v = m.view();
        assert!(v.zoom > zoom_before);
        let world_after = m.to_world(cursor);
        assert!(close(world_after.x, world_before.x) && close(world_after.y, world_before.y));

        // Zoom out until clamped, then in until clamped.
        for _ in 0..40 {
            m.handle(EditorInput::Scroll {
                pos: cursor,
                delta: at(0.0, -480.0),
                ctrl: true,
            });
        }
        assert_eq!(m.view().zoom, ZOOM_MIN);
        for _ in 0..60 {
            m.handle(EditorInput::Scroll {
                pos: cursor,
                delta: at(0.0, 480.0),
                ctrl: true,
            });
        }
        assert_eq!(m.view().zoom, ZOOM_MAX);

        // Space+left-drag pans.
        m.handle(EditorInput::Key(EditorKey::Space(true)));
        m.handle(EditorInput::PointerDown {
            pos: at(10.0, 10.0),
            button: PointerButton::Left,
        });
        let pan_before = m.view().pan;
        m.handle(EditorInput::PointerMove {
            pos: at(30.0, 50.0),
            buttons: BUTTON_BIT_LEFT,
        });
        m.handle(EditorInput::PointerUp {
            pos: at(30.0, 50.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::Key(EditorKey::Space(false)));
        assert_eq!(m.view().pan, add(pan_before, at(20.0, 40.0)));

        // Fit to view frames every node inside the viewport.
        let viewport = at(800.0, 600.0);
        m.fit_to_view(viewport);
        let v = m.view();
        assert!((ZOOM_MIN..=ZOOM_MAX).contains(&v.zoom));
        for node in &v.nodes {
            let tl = add(
                mul(
                    Vec2 {
                        x: node.origin.x,
                        y: node.origin.y,
                    },
                    v.zoom,
                ),
                v.pan,
            );
            let br = add(
                tl,
                mul(
                    Vec2 {
                        x: node.size.w,
                        y: node.size.h,
                    },
                    v.zoom,
                ),
            );
            assert!(tl.x >= 0.0 && tl.y >= 0.0, "{node:?} -> {tl:?} {br:?}");
            assert!(
                br.x <= viewport.x && br.y <= viewport.y,
                "{node:?} -> {tl:?} {br:?}"
            );
        }
    }

    #[test]
    fn hit_test_picks_topmost_node_and_edge_handle() {
        // d1 (0..40) and d2 (50..90) overlap over x 50..40? no: d2 50..90,
        // d1 0..40 — shift d2 to overlap: position d2 at (30, 0).
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (30.0, 0.0)));

        // The overlap at x 30..40: the later member (d2) paints on top.
        m.handle(EditorInput::PointerDown {
            pos: at(35.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: at(35.0, 20.0),
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));

        // With d2 selected its edge handles are hit before any node body.
        // d2's left-edge handle strip sits at x 26..30 — inside d1's
        // body (0..40). Pressing there must NOT start a drag of d1.
        let strip = m
            .view()
            .handles
            .iter()
            .find(|h| h.side == Side::Left)
            .map(|h| h.strip)
            .unwrap();
        assert!(strip.origin.x >= 26.0 && strip.origin.x < 30.0);
        let centre = at(
            strip.origin.x + strip.size.w / 2.0,
            strip.origin.y + strip.size.h / 2.0,
        );
        m.handle(EditorInput::PointerDown {
            pos: centre,
            button: PointerButton::Left,
        });
        let out = m.handle(EditorInput::PointerMove {
            pos: add(centre, at(0.0, 30.0)),
            buttons: BUTTON_BIT_LEFT,
        });
        assert!(applies(out).is_empty());
        let out = m.handle(EditorInput::PointerUp {
            pos: add(centre, at(0.0, 30.0)),
            button: PointerButton::Left,
        });
        assert!(applies(out).is_empty());
        // Neither node moved.
        let v = m.view();
        let n1 = v.nodes.iter().find(|n| n.device == device(1)).unwrap();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n1.origin, DiagramPoint { x: 0.0, y: 0.0 }));
        assert!(close_pt(n2.origin, DiagramPoint { x: 30.0, y: 0.0 }));

        // Clicking empty space clears the selection.
        m.handle(EditorInput::PointerDown {
            pos: at(500.0, 500.0),
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), None);
        m.handle(EditorInput::PointerUp {
            pos: at(500.0, 500.0),
            button: PointerButton::Left,
        });

        // And a click on a link strip selects the link.
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        m.sync(&st);
        let strip = m.view().links[0].a;
        let centre = at(strip.origin.x + strip.size.w / 2.0, strip.origin.y + 10.0);
        m.handle(EditorInput::PointerDown {
            pos: centre,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: centre,
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));
    }

    #[test]
    fn node_drag_snaps_within_distance_and_commits_on_release() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        // Grab d2 at world (310, 20); the node sits at (300, 0).
        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        // Move so the unsnapped left edge would be 5 units right of d1's
        // right edge (40): pointer at 55 → origin 45, gap 5 < SNAP.
        m.handle(EditorInput::PointerMove {
            pos: at(55.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        // The view already shows the snapped position: edges touching.
        let v = m.view();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n2.origin, DiagramPoint { x: 40.0, y: 0.0 }));
        let out = m.handle(EditorInput::PointerUp {
            pos: at(55.0, 20.0),
            button: PointerButton::Left,
        });
        let committed = applies(out);
        assert_eq!(committed.len(), 1);
        assert_eq!(
            committed[0].positions.get(&device(2)),
            Some(&DiagramPoint { x: 40.0, y: 0.0 })
        );

        // A gap beyond SNAP_DISTANCE does not snap. d2 now sits at
        // (40,0); press on its body at (60,20) → grab offset (20,20).
        m.handle(EditorInput::PointerDown {
            pos: at(60.0, 20.0),
            button: PointerButton::Left,
        });
        // Move to (80,20) → raw origin (60,0), gap from d1's right edge
        // (40) is 20 > SNAP → no snap.
        m.handle(EditorInput::PointerMove {
            pos: at(80.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let v = m.view();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n2.origin, DiagramPoint { x: 60.0, y: 0.0 }));
        m.handle(EditorInput::PointerUp {
            pos: at(80.0, 20.0),
            button: PointerButton::Left,
        });
        assert_eq!(
            m.view()
                .nodes
                .iter()
                .find(|n| n.device == device(2))
                .map(|n| n.origin),
            Some(DiagramPoint { x: 60.0, y: 0.0 })
        );
    }

    #[test]
    fn drag_applies_once_not_per_move() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        // Every move repaints but never applies a layout.
        for i in 1..=8 {
            let out = m.handle(EditorInput::PointerMove {
                pos: at(310.0 + i as f32 * 10.0, 20.0),
                buttons: BUTTON_BIT_LEFT,
            });
            assert_eq!(out, vec![EditorOutput::NeedsRepaint]);
        }
        // The release emits exactly one ApplyLayout with the final spot.
        let out = m.handle(EditorInput::PointerUp {
            pos: at(390.0, 20.0),
            button: PointerButton::Left,
        });
        assert_eq!(applies(out).len(), 1);

        // A click without movement selects but applies nothing.
        let down = m.handle(EditorInput::PointerDown {
            pos: at(390.0, 20.0),
            button: PointerButton::Left,
        });
        assert!(applies(down).is_empty());
        let up = m.handle(EditorInput::PointerUp {
            pos: at(390.0, 20.0),
            button: PointerButton::Left,
        });
        assert!(applies(up).is_empty());
    }

    #[test]
    fn tab_cycles_devices_then_links_and_back() {
        let mut m = EditorModel::new();
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        m.sync(&st);

        let tab = |m: &mut EditorModel| m.handle(EditorInput::Key(EditorKey::Tab));
        let shift_tab = |m: &mut EditorModel| m.handle(EditorInput::Key(EditorKey::ShiftTab));

        assert_eq!(m.selection(), None);
        tab(&mut m);
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));
        tab(&mut m);
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));
        tab(&mut m);
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));
        tab(&mut m);
        assert_eq!(m.selection(), None);
        tab(&mut m);
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));

        // Shift+Tab walks the same cycle backwards.
        shift_tab(&mut m);
        assert_eq!(m.selection(), None);
        shift_tab(&mut m);
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));
        shift_tab(&mut m);
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));
        shift_tab(&mut m);
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));
        shift_tab(&mut m);
        assert_eq!(m.selection(), None);

        // Escape clears a selection.
        tab(&mut m);
        tab(&mut m);
        m.handle(EditorInput::Key(EditorKey::Escape));
        assert_eq!(m.selection(), None);
    }

    #[test]
    fn arrow_nudge_moves_selected_node_one_unit() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));
        m.handle(EditorInput::Key(EditorKey::Tab));
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));

        // ArrowRight: +1 on x, committed immediately on base revision 5.
        let out = m.handle(EditorInput::Key(EditorKey::ArrowRight));
        let applied = applies(out);
        assert_eq!(applied.len(), 1);
        assert_eq!(
            applied[0].positions.get(&device(1)),
            Some(&DiagramPoint { x: 1.0, y: 0.0 })
        );

        // ArrowDown: +1 on y, on the optimistically bumped revision.
        let out = m.handle(EditorInput::Key(EditorKey::ArrowDown));
        let applied: Vec<(u64, Layout)> = out
            .into_iter()
            .filter_map(|o| match o {
                EditorOutput::ApplyLayout {
                    base_revision,
                    layout,
                } => Some((base_revision, layout)),
                EditorOutput::NeedsRepaint => None,
            })
            .collect();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].0, 6);
        assert_eq!(
            applied[0].1.positions.get(&device(1)),
            Some(&DiagramPoint { x: 1.0, y: 1.0 })
        );
        assert_eq!(applied[0].1.revision, 7);

        // Arrows do nothing while a link is selected or nothing is.
        m.handle(EditorInput::Key(EditorKey::Escape));
        let out = m.handle(EditorInput::Key(EditorKey::ArrowLeft));
        assert!(out.is_empty());
    }

    #[test]
    fn member_model_rejects_all_editing_input() {
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.this_device = device(2);
        st.editable = false;
        let mut m = EditorModel::new();
        m.sync(&st);

        // Selection still works.
        m.handle(EditorInput::Key(EditorKey::Tab));
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));

        // Node drags are rejected: no ApplyLayout, no movement.
        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        let out = m.handle(EditorInput::PointerMove {
            pos: at(200.0, 200.0),
            buttons: BUTTON_BIT_LEFT,
        });
        assert!(out.is_empty() || out == vec![EditorOutput::NeedsRepaint]);
        assert!(applies(out).is_empty());
        let out = m.handle(EditorInput::PointerUp {
            pos: at(200.0, 200.0),
            button: PointerButton::Left,
        });
        assert!(applies(out).is_empty());
        let v = m.view();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n2.origin, DiagramPoint { x: 300.0, y: 0.0 }));

        // Arrow nudges on the selected node are rejected.
        let out = m.handle(EditorInput::Key(EditorKey::ArrowLeft));
        assert!(applies(out).is_empty());

        // Pan and zoom still work.
        m.handle(EditorInput::PointerDown {
            pos: at(0.0, 0.0),
            button: PointerButton::Middle,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(5.0, 5.0),
            buttons: BUTTON_BIT_MIDDLE,
        });
        assert_eq!(m.view().pan, at(5.0, 5.0));
        m.handle(EditorInput::Scroll {
            pos: at(0.0, 0.0),
            delta: at(0.0, 120.0),
            ctrl: true,
        });
        assert!(m.view().zoom > 1.0);
    }

    #[test]
    fn non_finite_input_is_ignored_not_corrupting() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));
        let nan = f32::NAN;
        // Every float-bearing input shape, poisoned.
        for input in [
            EditorInput::Scroll {
                pos: at(0.0, 0.0),
                delta: at(nan, 0.0),
                ctrl: false,
            },
            EditorInput::Scroll {
                pos: at(0.0, 0.0),
                delta: at(0.0, nan),
                ctrl: true,
            },
            EditorInput::PointerDown {
                pos: at(nan, 0.0),
                button: PointerButton::Left,
            },
            EditorInput::PointerMove {
                pos: at(nan, f32::INFINITY),
                buttons: BUTTON_BIT_LEFT,
            },
            EditorInput::PointerUp {
                pos: at(nan, 0.0),
                button: PointerButton::Left,
            },
        ] {
            let out = m.handle(input);
            assert!(applies(out).is_empty());
        }
        // State must be untouched: finite pan/zoom and a still-working model.
        let v = m.view();
        assert!(v.pan.x.is_finite() && v.pan.y.is_finite());
        assert!(v.zoom.is_finite());
        assert_eq!(v.pan, at(0.0, 0.0));
        m.handle(EditorInput::Key(EditorKey::Tab));
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));
    }

    #[test]
    fn sync_during_drag_rebases_on_release() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        // Start dragging d2 at (310,20) → grab offset (10,20).
        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(110.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });

        // A sync lands mid-drag: revision 6 moved d1 to (0, 50) and d2
        // elsewhere. The in-flight drag keeps drawing on the old base.
        let mut st = two_nodes((0.0, 50.0), (999.0, 999.0));
        st.revision = 6;
        st.layout.revision = 6;
        m.sync(&st);
        let v = m.view();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n2.origin, DiagramPoint { x: 100.0, y: 0.0 }));

        // On release the drag rebases onto revision 6: d1's new position
        // is kept and d2 commits at the drag result.
        let out = m.handle(EditorInput::PointerUp {
            pos: at(110.0, 20.0),
            button: PointerButton::Left,
        });
        let applied: Vec<(u64, Layout)> = out
            .into_iter()
            .filter_map(|o| match o {
                EditorOutput::ApplyLayout {
                    base_revision,
                    layout,
                } => Some((base_revision, layout)),
                EditorOutput::NeedsRepaint => None,
            })
            .collect();
        assert_eq!(applied.len(), 1);
        let (base_revision, committed) = &applied[0];
        assert_eq!(*base_revision, 6);
        assert_eq!(committed.revision, 7);
        assert_eq!(
            committed.positions.get(&device(1)),
            Some(&DiagramPoint { x: 0.0, y: 50.0 })
        );
        assert!(close_pt(
            committed.positions[&device(2)],
            DiagramPoint { x: 100.0, y: 0.0 }
        ));
    }

    #[test]
    fn device_node_drawn_as_monitor_arrangement_to_scale() {
        // A landscape monitor beside a taller portrait monitor shifted up.
        let members = vec![
            member(
                1,
                "Desk PC",
                true,
                vec![
                    monitor("m1", 0, 0, 1920, 1080),
                    monitor("m2", 1920, -300, 3000, 1620),
                ],
            ),
            member(2, "Laptop", false, vec![monitor("p", 0, 0, 1000, 1000)]),
        ];
        let st = state(
            3,
            layout(3, &[(1, (100.0, 200.0)), (2, (500.0, 0.0))], vec![]),
            members,
        );
        let mut m = EditorModel::new();
        m.sync(&st);
        let v = m.view();
        assert_eq!(v.nodes.len(), 2);

        let n = &v.nodes[0];
        assert_eq!(n.device, device(1));
        assert_eq!(n.name, "Desk PC");
        assert!(n.online && n.is_self && n.is_host);
        // Union of the monitor rects is 3000x1920 px → 120x76.8 world.
        assert!(close_pt(n.origin, DiagramPoint { x: 100.0, y: 200.0 }));
        assert!(close(n.size.w, 120.0) && close(n.size.h, 76.8));
        assert_eq!(n.monitors.len(), 2);
        // m1 sits 300 px below the union top → (100, 200+12) at 76.8x43.2.
        let (_, m1) = &n.monitors[0];
        assert!(close_pt(m1.origin, DiagramPoint { x: 100.0, y: 212.0 }));
        assert!(close(m1.size.w, 76.8) && close(m1.size.h, 43.2));
        // m2 at union x 1920 → 176.8, at union top → 200.
        let (_, m2) = &n.monitors[1];
        assert!(close_pt(m2.origin, DiagramPoint { x: 176.8, y: 200.0 }));
        assert!(close(m2.size.w, 43.2) && close(m2.size.h, 76.8));

        // The offline second member is neither self nor host and greyed.
        let n2 = &v.nodes[1];
        assert!(!n2.online && !n2.is_self && !n2.is_host);
    }
}
