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

use std::collections::{BTreeMap, BTreeSet};

use yoink_core::{RoomState, Snapshot};
use yoink_layout::{
    DeviceId, DiagramPoint, DiagramSize, Direction, DisplayMap, EdgeRef, ErrorKind, Layout,
    LayoutError, Link, LinkId, Monitor, MonitorId, Side, Span, is_valid, suggest_links,
    suggest_position, validate,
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

/// Largest number of committed layouts kept for undo (the redo stack
/// is capped the same way).
const UNDO_CAP: usize = 64;

/// The four monitor edge sides, in the order handles are emitted.
const SIDES: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];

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

/// Shown when several devices are in the room but the draft has no
/// links yet (the same words the toolbar caption uses).
const HINT_NO_LINKS: &str = "Drag a PC next to another to link its screens.";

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
    /// Publish the draft: the one `ReplaceLayout` the Sync button sends.
    Sync,
    /// Drop the unsynced draft and draw the room's layout again.
    DiscardDraft,
}

/// Keys the editor consumes. `Space` carries its pressed state so the
/// model knows when the pan-drag modifier is held.
///
/// There is no Shift-modified arrow variant, so a "big nudge" cannot be
/// expressed; arrows always nudge by one world unit (see [`NUDGE_STEP`]).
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
    /// Delete the selection: a link, or a device together with its
    /// links and its stored position.
    Delete,
    /// Clear the selection and any in-flight draft.
    Escape,
    /// Step back to the previously committed layout.
    Undo,
    /// Re-apply a layout that was just undone.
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
/// member list, in plain layout types. The `yoink_core::Snapshot`
/// adapter lands later, together with the engine contract.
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
    /// The draft holds edits the room has not been sent yet; the Sync
    /// button is only enabled then.
    pub unsynced: bool,
    /// View-space offset of the world origin: `screen = world * zoom + pan`.
    pub pan: Vec2,
    /// World-to-view scale.
    pub zoom: f32,
    /// Device nodes in paint order; the last entry draws on top.
    pub nodes: Vec<NodeView>,
    /// One per layout link, with each end's edge strip.
    pub links: Vec<LinkView>,
    /// Draggable outer-edge handles: one per exposed monitor edge of
    /// every device whenever the model is editable — grabbing any of
    /// them starts a link drag, no prior selection needed. While a
    /// drag is in flight `compatible`/`source` mark the drop targets
    /// and the origin edge.
    pub handles: Vec<HandleView>,
    /// The in-flight handle→edge link drag: endpoints for the
    /// rubber-band line, the compatible target under the pointer and
    /// whether releasing now would commit.
    pub preview: Option<LinkPreview>,
    /// The current selection, mirrored for the view's convenience.
    pub selection: Option<Selection>,
    /// Plain-English guidance when the canvas is empty or near-empty.
    pub empty_hint: Option<String>,
    /// Every validation issue in the draft — fatal violations and
    /// recoverable broken links alike — for the view's banner row (see
    /// [`layout_error_text`]).
    pub issues: Vec<LayoutError>,
    /// Whether "Suggest links" would change anything right now —
    /// `false` when the model is read-only or every device is already
    /// linked (the button is disabled then instead of no-op'ing).
    pub suggest_available: bool,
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

/// A draggable outer-edge handle on a device node.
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
    /// Whether a link dragged onto it now would be accepted. Only
    /// meaningful while a link drag is in flight (incompatible edges
    /// are dimmed); always `true` otherwise.
    pub compatible: bool,
    /// The edge the in-flight link drag started from — painted
    /// highlighted so the link reads start → end. Always `false`
    /// when no link drag is in flight.
    pub source: bool,
}

/// A link being drawn or proposed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkPreview {
    /// Where the preview starts (the dragged handle's edge).
    pub from: DiagramPoint,
    /// The current pointer end.
    pub to: DiagramPoint,
    /// The edge under the pointer, if any — set for incompatible
    /// targets too; `valid` carries compatibility.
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
/// draft, the viewport, any in-flight drag, the selection and the
/// undo/redo history of committed layouts.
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
    /// While a Sync publish is in flight: the (revision, layout) the
    /// draft was built on, kept so a pre-commit snapshot can be told
    /// apart from an external change and so an engine refusal can
    /// restore the base.
    pending_publish: Option<(u64, Layout)>,
    members: Vec<EditorMember>,
    pan: Vec2,
    zoom: f32,
    space_held: bool,
    drag: Option<Drag>,
    selection: Option<Selection>,
    /// Committed layouts an [`EditorModel::undo`] steps back to, oldest
    /// first and capped at [`UNDO_CAP`]. Cleared when `sync` reports a
    /// revision or layout the model did not commit itself.
    undo_stack: Vec<Layout>,
    /// Layouts an [`EditorModel::redo`] steps forward to, newest last.
    /// Any fresh commit clears it.
    redo_stack: Vec<Layout>,
}

impl Default for EditorModel {
    fn default() -> Self {
        Self::new()
    }
}

/// An in-progress pointer drag.
#[derive(Debug, Clone)]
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
    /// Drawing a link from a grabbed edge handle. `from` is the
    /// grabbed outer edge segment; `to` is the latest pointer
    /// position in world units.
    Link { from: EdgeSeg, to: Vec2 },
}

/// What a world-space point hits, in priority order.
enum Hit {
    /// Nothing.
    Empty,
    /// A device node body.
    Node(DeviceId),
    /// A link's edge strip.
    Link(LinkId),
    /// A device's edge handle; carries the grabbed segment so a press
    /// can start a link drag. Handles lose to existing link strips
    /// (a linked edge can't take another link) but still beat node
    /// bodies — a strip can overlap a neighbour's body.
    Handle(EdgeSeg),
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
            pending_publish: None,
            members: Vec::new(),
            pan: Vec2::default(),
            zoom: 1.0,
            space_held: false,
            drag: None,
            selection: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    /// Adopt the latest engine state. If a node drag is in flight it
    /// keeps drawing on the old base; the drag's final position is
    /// rebased onto the new base when the pointer is released. A sync
    /// that merely echoes the model's own last commit keeps the undo
    /// history; a revision or layout the model did not produce is an
    /// external change and clears it (local history is linear).
    ///
    /// Losing the host role (step-down, ADR 0009 §1.9) cancels an
    /// in-flight node or link drag and drops its draft: the edit is
    /// never applied, and the last committed layout is what was handed
    /// over. A pan drag is not an edit and may continue.
    pub fn sync(&mut self, state: &EditorState) {
        if self.editable
            && !state.editable
            && matches!(self.drag, Some(Drag::Node { .. } | Drag::Link { .. }))
        {
            self.drag = None;
        }
        self.this_device = state.this_device;
        self.host_device = state.host_device;
        self.editable = state.editable;
        self.members = state.members.clone();
        // While a publish is in flight, a snapshot built from the
        // pre-commit engine state still shows the old base: it is not
        // an external change and must not flicker the canvas or drop
        // the undo history. Anything else means the publish resolved
        // (echo or refusal already handled by `note_publish_rejected`).
        if let Some((_, old)) = &self.pending_publish {
            if same_layout(&state.layout, old) {
                if self.selection_gone() {
                    self.selection = None;
                }
                return;
            }
            self.pending_publish = None;
        }
        // An echo of the room layout or of the unsynced draft keeps the
        // undo history; a layout the model did not produce is an
        // external change and clears it (local history is linear).
        let external =
            !same_layout(&state.layout, &self.base) && !same_layout(&state.layout, &self.draft);
        if external {
            self.undo_stack.clear();
            self.redo_stack.clear();
        }
        // Dirty is measured against the outgoing base: the draft only
        // counts as unsent work if it differs from the room layout it
        // was editing (the very first sync finds an empty draft).
        let dirty = self.dirty();
        if dirty && external && state.editable {
            // The room changed under the draft (e.g. the engine
            // auto-placed a newly joined member): fold in positions it
            // added and drop ones it removed so publishing cannot
            // silently revert the room's change. "Added" means absent
            // from the base the draft diverged from — a position the
            // draft itself deleted stays gone.
            for (dev, pos) in &state.layout.positions {
                if !self.base.positions.contains_key(dev) {
                    self.draft.positions.entry(*dev).or_insert(*pos);
                }
            }
            self.draft
                .positions
                .retain(|d, _| state.layout.positions.contains_key(d));
        }
        self.revision = state.revision;
        self.base = state.layout.clone();
        // A dirty draft is the host's unsent work; it survives until
        // `Sync` publishes it or `DiscardDraft` drops it. A clean draft
        // tracks the room's layout (a node drag leaves `draft` != `base`
        // only once the node actually moved).
        if !dirty || !state.editable {
            // Members hold no draft: a step-down hands over the room's
            // layout, never the unsent edit.
            self.draft = self.base.clone();
        }
        // Drop a selection that names a gone device or link.
        if self.selection_gone() {
            self.selection = None;
        }
    }

    /// Whether a Sync publish is waiting on the engine's echo (or
    /// refusal).
    pub fn publish_pending(&self) -> bool {
        self.pending_publish.is_some()
    }

    /// The engine refused the last publish (`LayoutUpdateRejected`):
    /// the room kept the old layout, so restore it as the base — the
    /// draft becomes unsent work again and can be re-synced or
    /// discarded.
    pub fn note_publish_rejected(&mut self) {
        if let Some((revision, base)) = self.pending_publish.take() {
            self.revision = revision;
            self.base = base;
        }
    }

    /// The [`EditorState`] the snapshot carries, in the layout ids the
    /// model works in (`yoink_proto` and `yoink_layout` ids are bytewise
    /// equal; no conversion trait can exist for two foreign types).
    /// `editable` is true only while this device hosts the room —
    /// members share the diagram read-only. The roster's `is_host`
    /// entry names the host; without one (no room) the fallback is this
    /// device. `broken_links` is NOT taken in: [`EditorModel::view`]
    /// recomputes it from the same data, like the engine does.
    pub fn state_from_snapshot(snapshot: &Snapshot) -> EditorState {
        let this_device = DeviceId(snapshot.this_device.id.0);
        EditorState {
            this_device,
            host_device: snapshot
                .roster
                .iter()
                .find(|m| m.is_host)
                .map(|m| DeviceId(m.device_id.0))
                .unwrap_or(this_device),
            editable: snapshot.room == RoomState::Hosting,
            revision: snapshot.layout.revision,
            layout: snapshot.layout.clone(),
            members: snapshot
                .roster
                .iter()
                .map(|m| {
                    let name = display_name(&m.name, DEFAULT_DEVICE_NAME);
                    EditorMember {
                        device: DeviceId(m.device_id.0),
                        // Same label as the roster list: a duplicate name
                        // gets the short-id disambiguator.
                        name: match &m.display_disambiguator {
                            Some(short_id) => format!("{name} (#{short_id})"),
                            None => name,
                        },
                        online: m.online,
                        monitors: m.monitors.clone(),
                    }
                })
                .collect(),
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
            EditorInput::Key(_) | EditorInput::Sync | EditorInput::DiscardDraft => true,
        };
        if !finite {
            return Vec::new();
        }
        match input {
            EditorInput::PointerDown { pos, button } => self.pointer_down(pos, button),
            EditorInput::PointerMove { pos, buttons } => self.pointer_move(pos, buttons),
            EditorInput::PointerUp { pos, button } => self.pointer_up(pos, button),
            EditorInput::Scroll { pos, delta, ctrl } => self.scroll(pos, delta, ctrl),
            EditorInput::Key(key) => self.key(key),
            EditorInput::Sync => self.publish_draft(),
            EditorInput::DiscardDraft => self.discard_draft(),
        }
    }

    /// Read-only paint data for the view.
    pub fn view(&self) -> EditorView {
        let positions = self.positions();
        let geoms = self.node_geoms(&positions);
        let displays = self.display_map();
        let issues = validate(&self.draft, &displays);
        // The broken set is exactly the recoverable issues (the same
        // `broken_links` computes), so one validation pass serves both.
        let broken: BTreeSet<LinkId> = issues
            .iter()
            .filter(|e| e.is_broken())
            .filter_map(|e| e.link)
            .collect();
        EditorView {
            unsynced: self.dirty(),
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
            preview: match &self.drag {
                Some(Drag::Link { from, to }) => {
                    let target = self.link_target_at(*to, from);
                    Some(LinkPreview {
                        from: strip_centre(from.strip),
                        to: DiagramPoint { x: to.x, y: to.y },
                        target: target.as_ref().map(|t| (t.seg.device, t.seg.side)),
                        valid: target.is_some_and(|t| t.compatible),
                    })
                }
                _ => None,
            },
            selection: self.selection,
            empty_hint: match self.members.len() {
                0 => Some(HINT_NO_ROOM.to_owned()),
                1 => Some(HINT_ONE_DEVICE.to_owned()),
                _ if self.draft.links.is_empty() => Some(HINT_NO_LINKS.to_owned()),
                _ => None,
            },
            issues,
            suggest_available: self.editable && !self.suggested_links(&geoms).is_empty(),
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
        // Same guard as `handle`: a non-finite viewport is not real
        // input and would poison pan and zoom.
        if !viewport.x.is_finite() || !viewport.y.is_finite() {
            return Vec::new();
        }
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
            // Grabbing any device's edge handle starts a link drag
            // (handles only exist while editable).
            Hit::Handle(seg) => {
                if !self.editable {
                    return Vec::new();
                }
                // Select the grabbed device too — the focus ring marks
                // which end of the link is the start.
                let mut out = self.set_selection(Some(Selection::Device(seg.device)));
                self.drag = Some(Drag::Link {
                    from: seg,
                    to: world,
                });
                if out.is_empty() {
                    out.push(EditorOutput::NeedsRepaint);
                }
                out
            }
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
        match self.drag.take() {
            Some(Drag::Pan { last, button }) => {
                if buttons & button.bit() == 0 {
                    // The button went away without a PointerUp (missed
                    // event); stop panning.
                    return Vec::new();
                }
                self.pan = add(self.pan, sub(pos, last));
                self.drag = Some(Drag::Pan { last: pos, button });
                vec![EditorOutput::NeedsRepaint]
            }
            Some(Drag::Node {
                device,
                grab,
                start,
            }) => {
                if !self.editable || buttons & BUTTON_BIT_LEFT == 0 {
                    self.drag = Some(Drag::Node {
                        device,
                        grab,
                        start,
                    });
                    return self.finish_node_drag();
                }
                let world = self.to_world(pos);
                let raw = DiagramPoint {
                    x: world.x - grab.x,
                    y: world.y - grab.y,
                };
                let snapped = self.snap_position(device, raw);
                self.draft.positions.insert(device, snapped);
                self.drag = Some(Drag::Node {
                    device,
                    grab,
                    start,
                });
                vec![EditorOutput::NeedsRepaint]
            }
            Some(Drag::Link { from, .. }) => {
                if !self.editable || buttons & BUTTON_BIT_LEFT == 0 {
                    // The button (or editability) went away without a
                    // PointerUp; the in-flight link is cancelled, its
                    // preview just stops being drawn.
                    return vec![EditorOutput::NeedsRepaint];
                }
                self.drag = Some(Drag::Link {
                    from,
                    to: self.to_world(pos),
                });
                vec![EditorOutput::NeedsRepaint]
            }
            None => Vec::new(),
        }
    }

    fn pointer_up(&mut self, pos: Vec2, button: PointerButton) -> Vec<EditorOutput> {
        match self.drag {
            Some(Drag::Pan { button: b, .. }) if b == button => {
                self.drag = None;
                Vec::new()
            }
            Some(Drag::Node { .. }) if button == PointerButton::Left => self.finish_node_drag(),
            Some(Drag::Link { .. }) if button == PointerButton::Left => self.finish_link_drag(pos),
            _ => Vec::new(),
        }
    }

    /// End a node drag: commit the draft position of the dragged device
    /// onto the latest base. When the released node's outer edge comes
    /// within [`SNAP_DISTANCE`] of another device's opposing edge the
    /// proposed link is folded into the SAME `ApplyLayout` — the touch
    /// is the intent (Windows-display-settings behaviour). A press
    /// that never moved (or that lost editability) applies nothing.
    fn finish_node_drag(&mut self) -> Vec<EditorOutput> {
        let Some(Drag::Node { device, start, .. }) = self.drag.take() else {
            return Vec::new();
        };
        if !self.editable {
            self.draft.positions.insert(device, start);
            return Vec::new();
        }
        match self.draft.positions.get(&device).copied() {
            Some(pos) if pos != start => {
                let link = self.touch_link(device, pos);
                // Back the drag out first: the undo entry is the draft
                // as it was before the node moved.
                self.draft.positions.insert(device, start);
                let mut layout = self.draft.clone();
                layout.positions.insert(device, pos);
                if let Some(link) = link {
                    layout.links.push(link);
                }
                self.commit_layout(layout)
            }
            _ => {
                // Nothing moved: the draft never changed — leave it
                // (prior unsynced edits are not the drag's to undo).
                Vec::new()
            }
        }
    }

    /// End a link drag: on a compatible target, commit the new
    /// [`Direction::Both`] link with the spans [`link_target_at`]
    /// resolved; anywhere else — or a target whose ends cannot be
    /// represented — cancels it (the preview just stops being drawn).
    fn finish_link_drag(&mut self, pos: Vec2) -> Vec<EditorOutput> {
        let Some(Drag::Link { from, .. }) = self.drag.take() else {
            return Vec::new();
        };
        if !self.editable {
            return vec![EditorOutput::NeedsRepaint];
        }
        let world = self.to_world(pos);
        let ends = self
            .link_target_at(world, &from)
            .filter(|t| t.compatible)
            .and_then(|t| t.ends);
        match ends {
            Some((a, b)) => self.propose_link(a, b, Direction::Both),
            None => vec![EditorOutput::NeedsRepaint],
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
                    Some(Drag::Node { device, start, .. }) => {
                        // Put the dragged node back; other unsynced
                        // edits stay.
                        self.draft.positions.insert(device, start);
                        true
                    }
                    Some(Drag::Pan { .. } | Drag::Link { .. }) => true,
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
            EditorKey::Delete => self.delete_selected(),
            EditorKey::Undo => self.undo(),
            EditorKey::Redo => self.redo(),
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

    /// Propose a link between edges `a` and `b`. Committed immediately
    /// when the new link itself would pass [`yoink_layout::validate`]
    /// cleanly — opposite sides of different devices, resolvable
    /// monitors, valid spans on outer edge parts and no overlapping
    /// outgoing spans — and refused otherwise. The handle drag and the
    /// node-release touch proposal funnel through here.
    ///
    /// Like [`EditorModel::handle`], returns the outputs for the view
    /// (`ApplyLayout` on success, nothing on refusal). Read-only models
    /// always refuse.
    pub fn propose_link(
        &mut self,
        a: EdgeRef,
        b: EdgeRef,
        direction: Direction,
    ) -> Vec<EditorOutput> {
        if !self.editable || !self.link_allowed(&a, &b, direction) {
            return Vec::new();
        }
        let mut layout = self.draft.clone();
        layout.links.push(Link {
            id: layout.next_link_id(),
            a,
            b,
            direction,
        });
        self.commit_layout(layout)
    }

    /// Delete the selection: a selected link is removed; a selected
    /// device has every link naming it removed AND its `positions`
    /// entry dropped — the member itself is untouched (the room owns
    /// membership), so its node reappears at a [`suggest_position`]ed
    /// spot. Both commit via `ApplyLayout`. A no-op when nothing is
    /// selected, nothing is removable, or the model is read-only.
    pub fn delete_selected(&mut self) -> Vec<EditorOutput> {
        if !self.editable {
            return Vec::new();
        }
        match self.selection {
            Some(Selection::Link(id)) => {
                let mut layout = self.draft.clone();
                if layout.links.iter().all(|l| l.id != id) {
                    return Vec::new();
                }
                layout.links.retain(|l| l.id != id);
                self.selection = None;
                self.commit_layout(layout)
            }
            Some(Selection::Device(d)) => {
                let mut layout = self.draft.clone();
                let had_pos = layout.positions.remove(&d).is_some();
                let links_before = layout.links.len();
                layout.links.retain(|l| l.a.device != d && l.b.device != d);
                if !had_pos && layout.links.len() == links_before {
                    return Vec::new();
                }
                self.selection = None;
                self.commit_layout(layout)
            }
            None => Vec::new(),
        }
    }

    /// Swap the selected link's ends — for [`Direction::AToB`] that
    /// flips the only allowed crossing direction. Refused when the
    /// result would leave the layout invalid (the new `a` end becomes
    /// an outgoing span and may collide with another link's). A no-op
    /// when no link is selected, the link is [`Direction::Both`]
    /// (swapping its ends changes nothing), or the model is read-only.
    pub fn reverse_selected_link(&mut self) -> Vec<EditorOutput> {
        if !self.editable {
            return Vec::new();
        }
        let Some(Selection::Link(id)) = self.selection else {
            return Vec::new();
        };
        let mut layout = self.draft.clone();
        let Some(link) = layout.links.iter_mut().find(|l| l.id == id) else {
            return Vec::new();
        };
        if link.direction == Direction::Both {
            return Vec::new();
        }
        std::mem::swap(&mut link.a, &mut link.b);
        if !is_valid(&validate(&layout, &self.display_map())) {
            return Vec::new();
        }
        self.commit_layout(layout)
    }

    /// Set the selected link's traversal direction. Refused when the
    /// change would leave the layout invalid — an `AToB` `b` end is not
    /// an outgoing span, so switching a link to [`Direction::Both`] can
    /// collide with another link's span. A no-op when the direction
    /// already matches, no link is selected, or the model is read-only.
    pub fn set_selected_link_direction(&mut self, direction: Direction) -> Vec<EditorOutput> {
        if !self.editable {
            return Vec::new();
        }
        let Some(Selection::Link(id)) = self.selection else {
            return Vec::new();
        };
        let mut layout = self.draft.clone();
        let Some(link) = layout.links.iter_mut().find(|l| l.id == id) else {
            return Vec::new();
        };
        if link.direction == direction {
            return Vec::new();
        }
        link.direction = direction;
        if !is_valid(&validate(&layout, &self.display_map())) {
            return Vec::new();
        }
        self.commit_layout(layout)
    }

    /// The toolbar's "suggest links" action: every still-unlinked
    /// device gets a full-span [`Direction::Both`] link to its nearest
    /// neighbour, pairing the closest opposing outer edges
    /// ([`yoink_layout::suggest_links`], which also assigns fresh ids
    /// continuing [`Layout::next_link_id`]). The suggestions are
    /// computed from and merged onto the same layout — the base, like
    /// every other commit path — and committed as ONE `ApplyLayout`,
    /// so a single undo restores the unlinked layout. A no-op when the
    /// model is read-only or nothing is suggested (every device
    /// already linked or missing a position).
    pub fn apply_suggested_links(&mut self) -> Vec<EditorOutput> {
        if !self.editable {
            return Vec::new();
        }
        let positions = self.positions();
        let geoms = self.node_geoms(&positions);
        let suggested = self.suggested_links(&geoms);
        if suggested.is_empty() {
            return Vec::new();
        }
        let mut layout = self.draft.clone();
        layout.links.extend(suggested);
        self.commit_layout(layout)
    }

    /// The links "suggest links" would add right now — shared by
    /// [`Self::apply_suggested_links`] and [`EditorView::suggest_available`].
    fn suggested_links(&self, geoms: &BTreeMap<DeviceId, NodeGeom>) -> Vec<Link> {
        let node_rect = |d: &DeviceId| {
            geoms.get(d).map(|g| yoink_layout::DiagramRect {
                origin: g.origin,
                size: g.size,
            })
        };
        suggest_links(&self.display_map(), &self.base, node_rect)
    }

    /// Step back to the previous draft. Nothing is emitted: the
    /// restored state is published by the next `Sync`. A no-op when the
    /// stack is empty or the model is read-only.
    pub fn undo(&mut self) -> Vec<EditorOutput> {
        if !self.editable {
            return Vec::new();
        }
        let Some(prev) = self.undo_stack.pop() else {
            return Vec::new();
        };
        push_capped(&mut self.redo_stack, self.draft.clone());
        self.draft = prev;
        if self.selection_gone() {
            self.selection = None;
        }
        vec![EditorOutput::NeedsRepaint]
    }

    /// Re-apply the draft the last [`EditorModel::undo`] stepped away
    /// from. A no-op when the stack is empty or the model is read-only.
    pub fn redo(&mut self) -> Vec<EditorOutput> {
        if !self.editable {
            return Vec::new();
        }
        let Some(next) = self.redo_stack.pop() else {
            return Vec::new();
        };
        push_capped(&mut self.undo_stack, self.draft.clone());
        self.draft = next;
        if self.selection_gone() {
            self.selection = None;
        }
        vec![EditorOutput::NeedsRepaint]
    }

    /// Whether [`EditorModel::undo`] currently has a state to restore.
    pub fn can_undo(&self) -> bool {
        self.editable && !self.undo_stack.is_empty()
    }

    /// Whether [`EditorModel::redo`] currently has a state to re-apply.
    pub fn can_redo(&self) -> bool {
        self.editable && !self.redo_stack.is_empty()
    }

    /// Stage `layout` as the working draft after recording the current
    /// draft on the undo stack and clearing redo (a fresh commit forks
    /// history). Nothing is sent: the Sync button publishes the draft
    /// (phase-3b §P3b-A).
    fn commit_layout(&mut self, layout: Layout) -> Vec<EditorOutput> {
        push_capped(&mut self.undo_stack, self.draft.clone());
        self.redo_stack.clear();
        self.draft = layout;
        vec![EditorOutput::NeedsRepaint]
    }

    /// `EditorInput::Sync`: publish the draft as one `ApplyLayout`
    /// (its revision becomes `self.revision + 1`) and adopt it as the
    /// new base — an engine refusal re-dirties it at the next state
    /// sync so it can be synced again or discarded.
    fn publish_draft(&mut self) -> Vec<EditorOutput> {
        if !self.editable || !self.dirty() {
            return Vec::new();
        }
        self.pending_publish = Some((self.revision, self.base.clone()));
        let mut layout = self.draft.clone();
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

    /// `EditorInput::DiscardDraft`: drop the unsent work.
    fn discard_draft(&mut self) -> Vec<EditorOutput> {
        if !self.dirty() {
            return Vec::new();
        }
        self.draft = self.base.clone();
        if self.selection_gone() {
            self.selection = None;
        }
        vec![EditorOutput::NeedsRepaint]
    }

    /// Whether the draft has edits the room has not been sent yet.
    /// Revisions are metadata — a draft taken before the room's last
    /// bump still counts clean.
    pub fn dirty(&self) -> bool {
        !same_layout(&self.draft, &self.base)
    }

    /// The revision of the room layout last synced in (for the member
    /// page's "updated layout available" hint).
    pub fn shown_revision(&self) -> u64 {
        self.revision
    }

    /// Whether a new `a`–`b` link would itself be free of validation
    /// errors (pre-existing issues elsewhere in the layout do not
    /// count). Both ends must resolve to a real device and monitor,
    /// join opposite sides of different devices, sit on outer edge
    /// parts and not overlap an existing outgoing span.
    fn link_allowed(&self, a: &EdgeRef, b: &EdgeRef, direction: Direction) -> bool {
        let mut candidate = self.draft.clone();
        let id = candidate.next_link_id();
        candidate.links.push(Link {
            id,
            a: a.clone(),
            b: b.clone(),
            direction,
        });
        validate(&candidate, &self.display_map())
            .iter()
            .all(|e| e.link != Some(id))
    }

    /// Whether a `Both` link from segment `a` to segment `b` is
    /// committable — the same check that dims handles during a drag.
    /// The ends tested are the ones a release would commit, so an
    /// edge whose overlap with `a` is free stays lit even when its
    /// full span collides.
    fn segs_compatible(&self, a: &EdgeSeg, b: &EdgeSeg) -> bool {
        self.ends_allowed(&seg_link_ends(a, b))
    }

    /// Whether the ends a drop resolved to — `None` when a span cannot
    /// be represented — would commit cleanly as a `Both` link.
    fn ends_allowed(&self, ends: &Option<(EdgeRef, EdgeRef)>) -> bool {
        ends.as_ref()
            .is_some_and(|(a, b)| self.link_allowed(a, b, Direction::Both))
    }

    /// Where a link drag released at `world` would land and what the
    /// drop would commit: a handle strip on any device first (topmost
    /// member wins ties) — the link's spans then cover each edge's
    /// part of the axis overlap — then the closest opposite-side
    /// outer edge segment of the topmost node under the pointer,
    /// which always commits full spans.
    fn link_target_at(&self, world: Vec2, from: &EdgeSeg) -> Option<LinkTarget> {
        let positions = self.positions();
        let geoms = self.node_geoms(&positions);
        let order = self.paint_order();
        for &i in order.iter().rev() {
            let member = &self.members[i];
            let Some(geom) = geoms.get(&member.device) else {
                continue;
            };
            for side in SIDES {
                for seg in edge_segs(member, geom, side) {
                    if rect_contains(seg.strip, world) {
                        let ends = seg_link_ends(from, &seg);
                        return Some(LinkTarget {
                            compatible: self.ends_allowed(&ends),
                            ends,
                            seg,
                        });
                    }
                }
            }
        }
        for &i in order.iter().rev() {
            let member = &self.members[i];
            let Some(geom) = geoms.get(&member.device) else {
                continue;
            };
            let node = DiagramRect {
                origin: geom.origin,
                size: geom.size,
            };
            if !rect_contains(node, world) {
                continue;
            }
            // The node's "closest edge": the segment on the side facing
            // the dragged handle nearest the pointer. A node with no
            // such segment (a monitorless placeholder) lets the drop
            // fall through to the node beneath it.
            let Some(seg) = edge_segs(member, geom, from.side.opposite())
                .into_iter()
                .min_by(|a, b| seg_dist(a, world).total_cmp(&seg_dist(b, world)))
            else {
                continue;
            };
            let ends = seg_end(from).zip(seg_end(&seg));
            return Some(LinkTarget {
                compatible: self.ends_allowed(&ends),
                ends,
                seg,
            });
        }
        None
    }

    /// The link a released node drag proposes, if any: for each facing
    /// pair of outer edge segments — one of the dragged node's, one of
    /// another member's — within [`SNAP_DISTANCE`] perpendicular and
    /// overlapping along the edge axis, the pair with the largest
    /// overlap wins (ties by smaller gap, then member and monitor
    /// order). Each end's span covers the touching part of its own
    /// edge — for two aligned stand-alone monitors that is
    /// [`Span::FULL`] — so the link never claims runs outside the
    /// touch. `None` when nothing touches or every candidate fails
    /// validation (e.g. the pair is already linked).
    fn touch_link(&self, device: DeviceId, pos: DiagramPoint) -> Option<Link> {
        let member = self.members.iter().find(|m| m.device == device)?;
        let geom = NodeGeom::of(member, pos);
        let positions = self.positions();
        const PAIRS: [(Side, Side); 4] = [
            (Side::Right, Side::Left),
            (Side::Left, Side::Right),
            (Side::Bottom, Side::Top),
            (Side::Top, Side::Bottom),
        ];
        // (axis overlap, perpendicular gap, overlap range, dragged seg,
        // other seg).
        let mut candidates: Vec<(f32, f32, f32, f32, EdgeSeg, EdgeSeg)> = Vec::new();
        for other in &self.members {
            if other.device == device {
                continue;
            }
            let Some(&o) = positions.get(&other.device) else {
                continue;
            };
            let o_geom = NodeGeom::of(other, o);
            for (d_side, o_side) in PAIRS {
                for sd in edge_segs(member, &geom, d_side) {
                    for so in edge_segs(other, &o_geom, o_side) {
                        let gap = (sd.perp - so.perp).abs();
                        let lo = sd.axis_lo.max(so.axis_lo);
                        let hi = sd.axis_hi.min(so.axis_hi);
                        if gap <= SNAP_DISTANCE && lo < hi {
                            candidates.push((hi - lo, gap, lo, hi, sd.clone(), so));
                        }
                    }
                }
            }
        }
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)));
        for (_, _, lo, hi, sd, so) in candidates {
            let (Some(a), Some(b)) = (seg_overlap_end(&sd, lo, hi), seg_overlap_end(&so, lo, hi))
            else {
                continue;
            };
            if self.link_allowed(&a, &b, Direction::Both) {
                return Some(Link {
                    id: self.base.next_link_id(),
                    a,
                    b,
                    direction: Direction::Both,
                });
            }
        }
        None
    }

    /// Commit one device position onto the latest base.
    fn commit_position(&mut self, device: DeviceId, pos: DiagramPoint) -> Vec<EditorOutput> {
        let mut layout = self.draft.clone();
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

    /// Whether the selection names a device or link the model no
    /// longer has.
    fn selection_gone(&self) -> bool {
        match self.selection {
            Some(Selection::Device(d)) => !self.members.iter().any(|m| m.device == d),
            Some(Selection::Link(id)) => !self.draft.links.iter().any(|l| l.id == id),
            None => false,
        }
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

    /// What a world-space point hits, in pick-priority order: existing
    /// link strips first (a linked edge can't take another link, so the
    /// press should select it), then every device's edge handles, then
    /// node bodies topmost first.
    fn hit_test(&self, world: Vec2) -> Hit {
        let positions = self.positions();
        let geoms = self.node_geoms(&positions);
        // Existing links first: a link's strip overlaps the same edge's
        // handle strip, and an already-linked edge can't take another
        // link — the press should select the link.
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
        // Every device's edge handles are grabbable — no prior
        // selection needed. A handle strip sits just outside its own
        // node (it can overlap a neighbour's body), so handles are hit
        // before node bodies.
        if self.editable {
            for m in &self.members {
                let Some(geom) = geoms.get(&m.device) else {
                    continue;
                };
                for side in SIDES {
                    for seg in edge_segs(m, geom, side) {
                        if rect_contains(seg.strip, world) {
                            return Hit::Handle(seg);
                        }
                    }
                }
            }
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

    /// Edge handles for the view when the model is editable: one per
    /// exposed (outer) segment of every device's monitor edges. While
    /// a link drag is in flight `compatible` marks where the other end
    /// may land and `source` marks the edge it started from.
    fn handles(&self, geoms: &BTreeMap<DeviceId, NodeGeom>) -> Vec<HandleView> {
        if !self.editable {
            return Vec::new();
        }
        let to_view = |seg: &EdgeSeg, compatible: bool, source: bool| HandleView {
            device: seg.device,
            monitor: seg.monitor.clone(),
            side: seg.side,
            span_px: (seg.start_px, seg.end_px),
            strip: seg.strip,
            compatible,
            source,
        };
        let mut out = Vec::new();
        for m in &self.members {
            let Some(geom) = geoms.get(&m.device) else {
                continue;
            };
            for side in SIDES {
                for seg in edge_segs(m, geom, side) {
                    if let Some(Drag::Link { from, .. }) = &self.drag {
                        let source = seg.device == from.device
                            && seg.monitor == from.monitor
                            && seg.side == from.side
                            && seg.start_px == from.start_px
                            && seg.end_px == from.end_px;
                        out.push(to_view(&seg, self.segs_compatible(from, &seg), source));
                    } else {
                        out.push(to_view(&seg, true, false));
                    }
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

/// A [`LayoutError`] as one plain-English sentence for the validation
/// banner. The offending link's id leads the sentence when the error
/// carries one; the recoverable "broken link" kinds say when the link
/// works again instead of what to fix, because nothing is wrong to fix.
pub fn layout_error_text(err: &LayoutError) -> String {
    let text = match err.kind {
        ErrorKind::SameDevice => "links a PC to itself; a link must run between two different PCs",
        // Never emitted: any pair of sides is allowed now (ADR 0012).
        // The arm stays so `layout_error_text` covers every variant.
        ErrorKind::WrongSides => "does not join opposite edges",
        ErrorKind::InvalidSpan => {
            "has an empty span or covers a screen edge another monitor already touches"
        }
        ErrorKind::OverlappingSpans => {
            "leaves from a part of a screen edge another link already uses"
        }
        ErrorKind::DuplicateLinkId => "has the same id as another link",
        ErrorKind::MissingDevice => {
            "names a device that is no longer in the room; it will work again when the device returns"
        }
        ErrorKind::MissingMonitor => {
            "names a monitor the device no longer reports; it will work again when the monitor returns"
        }
    };
    match err.link {
        Some(id) => format!("Link {} {text}.", id.0),
        None => format!("A link {text}."),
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
                    w: scaled_px(l, r),
                    h: scaled_px(t, b),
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
                x: self.origin.x + scaled_px(self.bbox_left_px, m.rect.left),
                y: self.origin.y + scaled_px(self.bbox_top_px, m.rect.top),
            },
            size: DiagramSize {
                w: scaled_px(m.rect.left, m.rect.right),
                h: scaled_px(m.rect.top, m.rect.bottom),
            },
        }
    }
}

/// The pixel distance `to - from` scaled to diagram space. Computed in
/// `i64` because monitor rects come from peers and may span the whole
/// `i32` range, where the `i32` difference overflows.
fn scaled_px(from: i32, to: i32) -> f32 {
    (i64::from(to) - i64::from(from)) as f32 * NODE_SCALE
}

/// One exposed (outer) run of a monitor edge: the geometric source of
/// [`HandleView`]s and of link endpoints. `start_px`/`end_px` are pixel
/// offsets from the edge start in the same units
/// [`yoink_layout::Span::to_px`] produces; `axis_*` and `perp` are the
/// same run in diagram space; `strip` is the handle's clickable rect
/// just outside the edge.
#[derive(Debug, Clone)]
struct EdgeSeg {
    /// The device owning the edge.
    device: DeviceId,
    /// The monitor whose edge is exposed.
    monitor: MonitorId,
    /// Which edge of the monitor.
    side: Side,
    /// Start of the covered pixel range along the edge.
    start_px: i32,
    /// End of the covered pixel range (exclusive).
    end_px: i32,
    /// Full edge length in pixels (monitor height or width).
    edge_len: i32,
    /// Diagram-space interval of the run along the edge axis.
    axis_lo: f32,
    /// End of the interval.
    axis_hi: f32,
    /// Diagram-space coordinate of the edge line itself.
    perp: f32,
    /// Where the handle is drawn: a thin strip just outside the edge.
    strip: DiagramRect,
}

/// The outer edge segments of `member` on `side`: every run of every
/// monitor's `side` edge that no sibling monitor is adjacent to, in
/// monitor order then pixel order.
fn edge_segs(member: &EditorMember, geom: &NodeGeom, side: Side) -> Vec<EdgeSeg> {
    let mut out = Vec::new();
    for (i, mon) in member.monitors.iter().enumerate() {
        if !mon.rect.is_valid() {
            continue;
        }
        let mr = geom.monitor_rect(mon);
        let edge_len = match side {
            Side::Left | Side::Right => mon.rect.height(),
            Side::Top | Side::Bottom => mon.rect.width(),
        };
        for (s0, s1) in outer_segments(&member.monitors, i, side) {
            let (o0, o1) = (s0 as f32 * NODE_SCALE, s1 as f32 * NODE_SCALE);
            let (axis_lo, axis_hi, perp) = match side {
                Side::Left => (mr.origin.y + o0, mr.origin.y + o1, mr.origin.x),
                Side::Right => (mr.origin.y + o0, mr.origin.y + o1, mr.origin.x + mr.size.w),
                Side::Top => (mr.origin.x + o0, mr.origin.x + o1, mr.origin.y),
                Side::Bottom => (mr.origin.x + o0, mr.origin.x + o1, mr.origin.y + mr.size.h),
            };
            out.push(EdgeSeg {
                device: member.device,
                monitor: mon.id.clone(),
                side,
                start_px: s0,
                end_px: s1,
                edge_len,
                axis_lo,
                axis_hi,
                perp,
                strip: strip_at_edge(mr, side, o0, o1 - o0, HANDLE_THICKNESS),
            });
        }
    }
    out
}

/// The link endpoint a segment contributes: its pixel range mapped to
/// a [`Span`] with inward rounding so it stays on the outer run —
/// [`Span::FULL`] when the segment is the whole edge. `None` when the
/// range cannot be represented.
fn seg_end(seg: &EdgeSeg) -> Option<EdgeRef> {
    px_end(seg, i64::from(seg.start_px), i64::from(seg.end_px))
}

/// The link endpoint the world-axis range `[lo, hi]` covers on `seg`:
/// clamped to the segment's run, converted to edge pixels and mapped
/// like [`seg_end`]. `None` when the range misses the run or cannot
/// be represented.
fn seg_overlap_end(seg: &EdgeSeg, lo: f32, hi: f32) -> Option<EdgeRef> {
    let lo = lo.max(seg.axis_lo);
    let hi = hi.min(seg.axis_hi);
    if !lo.is_finite() || !hi.is_finite() || lo >= hi {
        return None;
    }
    // `axis_lo` is `start_px` scaled to world units (see `edge_segs`),
    // so this recovers the pixel offset of `w` inside the run (the
    // f32 axis value is ~1e-6 px off; round to the nearest pixel and
    // let `px_to_span`'s inward rounding keep the span inside it).
    let to_px = |w: f32| ((w - seg.axis_lo) / NODE_SCALE).round() as i64;
    let start = i64::from(seg.start_px) + to_px(lo);
    let end = i64::from(seg.start_px) + to_px(hi);
    px_end(seg, start, end)
}

/// The ends a link between `a` and `b` commits: each end's span
/// covering the axis-overlapping part of its own edge, or the whole
/// segment when the runs do not overlap (the spec's "non-overlap
/// release").
fn seg_link_ends(a: &EdgeSeg, b: &EdgeSeg) -> Option<(EdgeRef, EdgeRef)> {
    let lo = a.axis_lo.max(b.axis_lo);
    let hi = a.axis_hi.min(b.axis_hi);
    if lo < hi {
        seg_overlap_end(a, lo, hi).zip(seg_overlap_end(b, lo, hi))
    } else {
        seg_end(a).zip(seg_end(b))
    }
}

/// The link endpoint the pixel range `[start, end)` along `seg`'s edge
/// maps to.
fn px_end(seg: &EdgeSeg, start: i64, end: i64) -> Option<EdgeRef> {
    let span = px_to_span(start, end, i64::from(seg.edge_len))?;
    Some(EdgeRef {
        device: seg.device,
        monitor: seg.monitor.clone(),
        side: seg.side,
        span,
    })
}

/// Point-to-segment distance in world units, for ranking node-body
/// drop targets.
fn seg_dist(seg: &EdgeSeg, world: Vec2) -> f32 {
    let (axis_p, perp_p) = match seg.side {
        Side::Left | Side::Right => (world.y, world.x),
        Side::Top | Side::Bottom => (world.x, world.y),
    };
    let da = if axis_p < seg.axis_lo {
        seg.axis_lo - axis_p
    } else if axis_p > seg.axis_hi {
        axis_p - seg.axis_hi
    } else {
        0.0
    };
    da.hypot((perp_p - seg.perp).abs())
}

/// A resolved link-drop target: the chosen segment, the ends a release
/// would commit (`None` when they cannot be represented) and whether
/// that commit would pass validation.
struct LinkTarget {
    /// The segment the drop would attach to.
    seg: EdgeSeg,
    /// The ends a release here commits — axis-overlap spans for a
    /// strip drop, full spans for a node-body drop.
    ends: Option<(EdgeRef, EdgeRef)>,
    /// Whether the resulting link is committable.
    compatible: bool,
}

/// Converts the pixel range `[start, end)` along an edge of `edge_len`
/// pixels into a [`Span`], rounding inward (start up, end down) so the
/// span's own pixel range — the same round-half-up mapping
/// [`Span::to_px`] applies — stays inside the range. `None` when the
/// range cannot be represented (empty, out of bounds, or collapsing to
/// a single fraction on a very long edge). Mirrors the private helper
/// of the same name in `yoink_layout::suggest`.
fn px_to_span(start: i64, end: i64, edge_len: i64) -> Option<Span> {
    const MAX: i64 = u16::MAX as i64;
    if edge_len <= 0 || start >= end {
        return None;
    }
    // start up, end down, so the mapped pixel range stays inside.
    let s = ((start * MAX) + edge_len - 1)
        .div_euclid(edge_len)
        .clamp(0, MAX);
    let e = (end * MAX).div_euclid(edge_len).clamp(0, MAX);
    if s >= e {
        return None;
    }
    Some(Span {
        start: s as u16,
        end: e as u16,
    })
}

/// Push onto a history stack, dropping the oldest entry past
/// [`UNDO_CAP`].
fn push_capped(stack: &mut Vec<Layout>, layout: Layout) {
    stack.push(layout);
    if stack.len() > UNDO_CAP {
        stack.remove(0);
    }
}

/// The centre point of a strip rect (the link-drag preview's origin).
fn strip_centre(r: DiagramRect) -> DiagramPoint {
    DiagramPoint {
        x: r.origin.x + r.size.w / 2.0,
        y: r.origin.y + r.size.h / 2.0,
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
    let mut runs = Vec::new();
    let mut cur = lo;
    for (cl, ch) in covered {
        if ch <= cur {
            continue;
        }
        if cl > cur {
            runs.push((cur, cl.min(hi)));
        }
        cur = cur.max(ch);
        if cur >= hi {
            break;
        }
    }
    if cur < hi {
        runs.push((cur, hi));
    }
    // Rebase onto the edge start in i64 (peer-supplied coordinates can
    // span more than i32), saturating like `PxRect::width`/`height`.
    let offset = |v: i32| {
        let d = i64::from(v) - i64::from(lo);
        i32::try_from(d).unwrap_or(i32::MAX)
    };
    runs.into_iter()
        .map(|(a, b)| (offset(a), offset(b)))
        .filter(|(a, b)| a < b)
        .collect()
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

/// Whether two layouts carry the same links and positions, regardless
/// of their revision stamps.
fn same_layout(a: &Layout, b: &Layout) -> bool {
    a.links == b.links && a.positions == b.positions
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

    /// The `ApplyLayout` layouts these outputs carry. Tests that only
    /// care about the committed layout flush a dirty draft through
    /// `Sync` too, so "the layout after this op" means the same thing
    /// as before edits became draft-only.
    fn applies(m: &mut EditorModel, outputs: Vec<EditorOutput>) -> Vec<Layout> {
        let mut out: Vec<Layout> = outputs
            .into_iter()
            .filter_map(|o| match o {
                EditorOutput::ApplyLayout { layout, .. } => Some(layout),
                EditorOutput::NeedsRepaint => None,
            })
            .collect();
        if m.dirty() {
            out.extend(
                m.handle(EditorInput::Sync)
                    .into_iter()
                    .filter_map(|o| match o {
                        EditorOutput::ApplyLayout { layout, .. } => Some(layout),
                        EditorOutput::NeedsRepaint => None,
                    }),
            );
        }
        out
    }

    /// `ApplyLayout` outputs with their base revisions kept; a dirty
    /// draft is flushed through `Sync` like in [`applies`].
    fn applies_rev(m: &mut EditorModel, outputs: Vec<EditorOutput>) -> Vec<(u64, Layout)> {
        let collect = |outputs: Vec<EditorOutput>| {
            outputs
                .into_iter()
                .filter_map(|o| match o {
                    EditorOutput::ApplyLayout {
                        base_revision,
                        layout,
                    } => Some((base_revision, layout)),
                    EditorOutput::NeedsRepaint => None,
                })
                .collect::<Vec<_>>()
        };
        let mut out = collect(outputs);
        if m.dirty() {
            out.extend(collect(m.handle(EditorInput::Sync)));
        }
        out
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
            .find(|h| h.device == device(2) && h.side == Side::Left)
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
        assert!(applies(&mut m, out).is_empty());
        let out = m.handle(EditorInput::PointerUp {
            pos: add(centre, at(0.0, 30.0)),
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, out).is_empty());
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
        let committed = applies(&mut m, out);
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
        assert_eq!(applies(&mut m, out).len(), 1);

        // A click without movement selects but applies nothing.
        let down = m.handle(EditorInput::PointerDown {
            pos: at(390.0, 20.0),
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, down).is_empty());
        let up = m.handle(EditorInput::PointerUp {
            pos: at(390.0, 20.0),
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, up).is_empty());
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
        let applied = applies(&mut m, out);
        assert_eq!(applied.len(), 1);
        assert_eq!(
            applied[0].positions.get(&device(1)),
            Some(&DiagramPoint { x: 1.0, y: 0.0 })
        );

        // ArrowDown: +1 on y, building on the draft the first nudge left;
        // Sync publishes the accumulated move as one commit.
        let out = m.handle(EditorInput::Key(EditorKey::ArrowDown));
        let applied = applies_rev(&mut m, out);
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
        assert!(applies(&mut m, out).is_empty());
        let out = m.handle(EditorInput::PointerUp {
            pos: at(200.0, 200.0),
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, out).is_empty());
        let v = m.view();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n2.origin, DiagramPoint { x: 300.0, y: 0.0 }));

        // Arrow nudges on the selected node are rejected.
        let out = m.handle(EditorInput::Key(EditorKey::ArrowLeft));
        assert!(applies(&mut m, out).is_empty());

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
            assert!(applies(&mut m, out).is_empty());
        }
        // State must be untouched: finite pan/zoom and a still-working model.
        let v = m.view();
        assert!(v.pan.x.is_finite() && v.pan.y.is_finite());
        assert!(v.zoom.is_finite());
        assert_eq!(v.pan, at(0.0, 0.0));

        // `fit_to_view` has the same guard: a non-finite viewport is
        // dropped without touching pan/zoom.
        for viewport in [at(nan, 600.0), at(800.0, f32::INFINITY)] {
            assert!(m.fit_to_view(viewport).is_empty());
        }
        assert_eq!(m.view().pan, at(0.0, 0.0));
        assert_eq!(m.view().zoom, 1.0);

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

        // On release the draft (what the user was looking at) is the
        // commit: it staged the dragged d2 and still shows the old d1 —
        // the Sync publishing it asks the room for revision 7 on base 6.
        let out = m.handle(EditorInput::PointerUp {
            pos: at(110.0, 20.0),
            button: PointerButton::Left,
        });
        let applied = applies_rev(&mut m, out);
        assert_eq!(applied.len(), 1);
        let (base_revision, committed) = &applied[0];
        assert_eq!(*base_revision, 6);
        assert_eq!(committed.revision, 7);
        assert_eq!(
            committed.positions.get(&device(1)),
            Some(&DiagramPoint { x: 0.0, y: 0.0 })
        );
        assert!(close_pt(
            committed.positions[&device(2)],
            DiagramPoint { x: 100.0, y: 0.0 }
        ));
    }

    #[test]
    fn losing_host_role_cancels_drag_and_turns_read_only() {
        // The acting host drags d2 when it steps down (ADR 0009 §1.9):
        // the drag is cancelled, the draft is dropped, nothing applies.
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(200.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let v = m.view();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n2.origin, DiagramPoint { x: 190.0, y: 0.0 }));

        // The host role is lost mid-drag: same layout, same revision.
        let mut stepped_down = two_nodes((0.0, 0.0), (300.0, 0.0));
        stepped_down.host_device = device(2);
        stepped_down.editable = false;
        m.sync(&stepped_down);

        // d2 is back at its committed position and the page is read-only.
        let v = m.view();
        let n2 = v.nodes.iter().find(|n| n.device == device(2)).unwrap();
        assert!(close_pt(n2.origin, DiagramPoint { x: 300.0, y: 0.0 }));
        assert!(v.preview.is_none());
        assert!(v.handles.is_empty());
        assert!(!v.suggest_available);

        // The release and any further input apply nothing.
        let out = m.handle(EditorInput::PointerUp {
            pos: at(200.0, 20.0),
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, out).is_empty());
        let out = m.handle(EditorInput::PointerMove {
            pos: at(150.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        assert!(applies(&mut m, out).is_empty());
        // The node press selected d2; Tab cycles back around to d1.
        m.handle(EditorInput::Key(EditorKey::Tab));
        m.handle(EditorInput::Key(EditorKey::Tab));
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));
        assert!(m.handle(EditorInput::Key(EditorKey::ArrowRight)).is_empty());
        assert!(
            m.propose_link(
                edge(1, "m1", Side::Right, Span::FULL),
                edge(2, "m1", Side::Left, Span::FULL),
                Direction::Both,
            )
            .is_empty()
        );

        // A link drag in flight is cancelled the same way: hosting
        // again (the room was taken back), grab an edge handle, then
        // lose the role before releasing.
        let hosting = two_nodes((0.0, 0.0), (300.0, 0.0));
        m.sync(&hosting);
        let strip = m
            .view()
            .handles
            .iter()
            .find(|h| h.device == device(1) && h.side == Side::Right)
            .map(|h| h.strip)
            .unwrap();
        let pos = at(
            strip.origin.x + strip.size.w / 2.0,
            strip.origin.y + strip.size.h / 2.0,
        );
        m.handle(EditorInput::PointerDown {
            pos,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(150.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        assert!(m.view().preview.is_some());
        let mut stepped_down = hosting;
        stepped_down.editable = false;
        m.sync(&stepped_down);
        assert!(m.view().preview.is_none());
        let out = m.handle(EditorInput::PointerUp {
            pos: at(150.0, 20.0),
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, out).is_empty());
    }

    #[test]
    fn gaining_host_role_turns_editable_without_reset() {
        // Hosting: commit an edit so the model has history.
        let st = two_nodes((0.0, 0.0), (300.0, 0.0));
        let mut m = EditorModel::new();
        m.sync(&st);
        m.handle(EditorInput::Key(EditorKey::Tab));
        let nudge = m.handle(EditorInput::Key(EditorKey::ArrowRight));
        let applied = applies_rev(&mut m, nudge);
        assert_eq!(applied.len(), 1);

        // The engine echoes the commit back; the undo history stays.
        let mut echo = st.clone();
        echo.revision = applied[0].1.revision;
        echo.layout = applied[0].1.clone();
        m.sync(&echo);
        assert!(m.can_undo());

        // Stepped down: the page turns read-only. The layout carries
        // over unchanged, so the history is not reset either.
        let mut member = echo.clone();
        member.editable = false;
        member.host_device = device(2);
        m.sync(&member);
        assert!(m.view().handles.is_empty());
        assert!(!m.can_undo());

        // A member may still pan and select.
        m.handle(EditorInput::PointerDown {
            pos: at(0.0, 0.0),
            button: PointerButton::Middle,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(5.0, 7.0),
            buttons: BUTTON_BIT_MIDDLE,
        });
        m.handle(EditorInput::PointerUp {
            pos: at(5.0, 7.0),
            button: PointerButton::Middle,
        });
        assert_eq!(m.view().pan, at(5.0, 7.0));
        m.handle(EditorInput::Key(EditorKey::Tab));
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));

        // The room is taken back (ADR 0009 §1.9): the same layout and
        // revision carry on, so nothing is reset — the pan, the
        // selection and the pre-step-down history are all still there.
        let mut again = member;
        again.editable = true;
        again.host_device = device(1);
        m.sync(&again);
        let v = m.view();
        assert!(!v.handles.is_empty());
        assert_eq!(v.pan, at(5.0, 7.0));
        assert_eq!(v.nodes.len(), 2);
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));
        assert!(m.can_undo());
        let undone = m.undo();
        let applied = applies_rev(&mut m, undone);
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].0, 6);
        assert_eq!(
            applied[0].1.positions.get(&device(1)),
            Some(&DiagramPoint { x: 0.0, y: 0.0 })
        );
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

    /// Asserts every size in `v` is finite and positive and every
    /// position finite.
    fn assert_view_finite(v: &EditorView) {
        for n in &v.nodes {
            assert!(n.origin.x.is_finite() && n.origin.y.is_finite());
            assert!(n.size.w.is_finite() && n.size.w > 0.0, "{:?}", n.size);
            assert!(n.size.h.is_finite() && n.size.h > 0.0, "{:?}", n.size);
            for (_, r) in &n.monitors {
                assert!(r.origin.x.is_finite() && r.origin.y.is_finite());
                assert!(r.size.w.is_finite() && r.size.w > 0.0, "{:?}", r.size);
                assert!(r.size.h.is_finite() && r.size.h > 0.0, "{:?}", r.size);
            }
        }
        for h in &v.handles {
            assert!(h.strip.origin.x.is_finite() && h.strip.origin.y.is_finite());
            assert!(h.strip.size.w.is_finite() && h.strip.size.h.is_finite());
        }
    }

    #[test]
    fn hostile_extreme_monitor_rects_do_not_overflow() {
        // Peer-supplied rects pass the wire check with `right > left`
        // and `bottom > top` alone, so the full i32 range must be safe:
        // one monitor spanning it, and two at opposite extremes.
        let members = vec![
            member(
                1,
                "Huge",
                true,
                vec![monitor("m", i32::MIN, i32::MIN, i32::MAX, i32::MAX)],
            ),
            member(
                2,
                "Split",
                true,
                vec![
                    monitor("a", i32::MIN, i32::MIN, i32::MIN + 1000, i32::MIN + 1000),
                    monitor("b", i32::MAX - 1000, i32::MAX - 1000, i32::MAX, i32::MAX),
                ],
            ),
        ];
        let st = state(
            1,
            layout(1, &[(1, (0.0, 0.0)), (2, (0.0, 0.0))], vec![]),
            members,
        );
        let mut m = EditorModel::new();
        m.sync(&st);
        let v = m.view();
        assert_eq!(v.nodes.len(), 2);
        assert_view_finite(&v);
        // The extents are the full 2^32 - 1 px, not a wrapped value.
        let full = (u32::MAX as f32) * NODE_SCALE;
        assert!(close(v.nodes[0].size.w / full, 1.0));
        assert!(close(v.nodes[1].size.h / full, 1.0));
        // Monitor `b` sits at the far corner of its node.
        let (_, b) = &v.nodes[1].monitors[1];
        assert!(close((b.origin.x + b.size.w) / full, 1.0));

        assert!(!v.handles.is_empty());
        m.fit_to_view(Vec2 { x: 800.0, y: 600.0 });
        assert_view_finite(&m.view());
    }

    /// Selects `dev` with a click at `pos` and returns the handle strip
    /// for `side` on it.
    fn select_and_handle(m: &mut EditorModel, dev: u8, pos: Vec2, side: Side) -> DiagramRect {
        m.handle(EditorInput::PointerDown {
            pos,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos,
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Device(device(dev))));
        m.view()
            .handles
            .iter()
            .find(|h| h.device == device(dev) && h.side == side)
            .map(|h| h.strip)
            .unwrap()
    }

    #[test]
    fn edge_handle_drag_creates_link_on_compatible_release() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        let strip = select_and_handle(&mut m, 1, at(20.0, 20.0), Side::Right);
        let grab = at(strip.origin.x + strip.size.w / 2.0, 20.0);

        // Pressing the handle starts a link drag: every device's
        // handles appear, the source device's own are dimmed, and the
        // preview is drawn.
        let out = m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });
        assert_eq!(out, vec![EditorOutput::NeedsRepaint]);
        let v = m.view();
        let preview = v.preview.unwrap();
        assert!(!preview.valid);
        assert!(v.handles.iter().any(|h| h.device == device(2)));
        assert!(
            v.handles
                .iter()
                .filter(|h| h.device == device(1))
                .all(|h| !h.compatible)
        );
        // Every edge of d2 is a compatible target — any pair of sides
        // links now (ADR-approved); only the source device's own edges
        // stay dimmed. The facing left edge is still the natural drop.
        let compatible: Vec<&HandleView> = v.handles.iter().filter(|h| h.compatible).collect();
        assert_eq!(compatible.len(), 4);
        assert!(compatible.iter().all(|h| h.device == device(2)));
        let facing = compatible.iter().find(|h| h.side == Side::Left).unwrap();

        // Dragging onto it marks the preview valid and names the target.
        let drop = at(
            facing.strip.origin.x + facing.strip.size.w / 2.0,
            facing.strip.origin.y + 10.0,
        );
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let preview = m.view().preview.unwrap();
        assert!(preview.valid);
        assert_eq!(preview.target, Some((device(2), Side::Left)));

        // Releasing commits exactly one Both link between the edges.
        let out = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links.len(), 1);
        let l = &committed[0].links[0];
        assert_eq!(l.a.device, device(1));
        assert_eq!(l.a.side, Side::Right);
        assert_eq!(l.a.span, Span::FULL);
        assert_eq!(l.b.device, device(2));
        assert_eq!(l.b.side, Side::Left);
        assert_eq!(l.b.span, Span::FULL);
        assert_eq!(l.direction, Direction::Both);
        assert!(m.view().preview.is_none());
        assert_eq!(m.view().links.len(), 1);
    }

    #[test]
    fn incompatible_edges_dimmed_and_release_rejected() {
        // d2's left edge is already linked to d3's right edge, so it is
        // an outgoing span that cannot take a second link.
        let members = vec![
            member(1, "Desk PC", true, vec![monitor("m1", 0, 0, 1000, 1000)]),
            member(2, "Laptop", true, vec![monitor("m1", 0, 0, 1000, 1000)]),
            member(3, "Tablet", true, vec![monitor("m1", 0, 0, 1000, 1000)]),
        ];
        let mut st = state(
            5,
            layout(
                5,
                &[(1, (0.0, 0.0)), (2, (300.0, 0.0)), (3, (600.0, 0.0))],
                vec![],
            ),
            members,
        );
        st.layout.links = vec![link(
            1,
            edge(3, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);

        let strip = select_and_handle(&mut m, 1, at(20.0, 20.0), Side::Right);
        let grab = at(strip.origin.x + 1.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });

        let v = m.view();
        let flag = |dev: u8, side: Side| {
            v.handles
                .iter()
                .find(|h| h.device == device(dev) && h.side == side)
                .map(|h| h.compatible)
        };
        assert_eq!(flag(2, Side::Left), Some(false)); // taken by link 1
        assert_eq!(flag(2, Side::Right), Some(true)); // free — any side pair is allowed
        assert_eq!(flag(2, Side::Top), Some(true)); // free — any side pair is allowed
        assert_eq!(flag(3, Side::Left), Some(true)); // free facing edge
        assert_eq!(flag(3, Side::Right), Some(false)); // taken by link 1
        assert_eq!(flag(1, Side::Left), Some(false)); // same device

        // Releasing on the taken d2 left edge cancels: no ApplyLayout.
        let taken = m
            .view()
            .handles
            .iter()
            .find(|h| h.device == device(2) && h.side == Side::Left)
            .unwrap()
            .strip;
        let drop = at(taken.origin.x + 1.0, taken.origin.y + 10.0);
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let preview = m.view().preview.unwrap();
        assert_eq!(preview.target, Some((device(2), Side::Left)));
        assert!(!preview.valid);
        let out = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, out).is_empty());
        assert!(m.view().preview.is_none());
        assert_eq!(m.view().links.len(), 1);

        // A drag released over empty space cancels too.
        m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(700.0, 500.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let out = m.handle(EditorInput::PointerUp {
            pos: at(700.0, 500.0),
            button: PointerButton::Left,
        });
        assert!(applies(&mut m, out).is_empty());
        assert_eq!(m.view().links.len(), 1);

        // Releasing over d3's node body picks its closest free edge on
        // the facing side and commits there.
        m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(620.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let preview = m.view().preview.unwrap();
        assert_eq!(preview.target, Some((device(3), Side::Left)));
        assert!(preview.valid);
        let out = m.handle(EditorInput::PointerUp {
            pos: at(620.0, 20.0),
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links.len(), 2);
        let l = &committed[0].links[1];
        assert_eq!((l.a.device, l.a.side), (device(1), Side::Right));
        assert_eq!((l.b.device, l.b.side), (device(3), Side::Left));
        // A node-body drop commits full spans on both ends.
        assert_eq!(l.a.span, Span::FULL);
        assert_eq!(l.b.span, Span::FULL);
    }

    #[test]
    fn touching_edges_propose_link_on_node_release() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        // Drag d2 next to d1: snapping lands it touching d1's right
        // edge, and the release commits position AND link in one
        // ApplyLayout — the touch IS the intent.
        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(55.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let out = m.handle(EditorInput::PointerUp {
            pos: at(55.0, 20.0),
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(
            committed[0].positions.get(&device(2)),
            Some(&DiagramPoint { x: 40.0, y: 0.0 })
        );
        assert_eq!(committed[0].links.len(), 1);
        let l = &committed[0].links[0];
        assert_eq!(l.direction, Direction::Both);
        // The dragged device is the `a` end; both ends cover the full
        // (wholly outer) edge.
        assert_eq!(
            (l.a.device, l.a.side, l.a.span),
            (device(2), Side::Left, Span::FULL)
        );
        assert_eq!(
            (l.b.device, l.b.side, l.b.span),
            (device(1), Side::Right, Span::FULL)
        );

        // A drag that stops short of touching commits only the position.
        m.handle(EditorInput::PointerDown {
            pos: at(50.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(150.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let out = m.handle(EditorInput::PointerUp {
            pos: at(150.0, 20.0),
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links.len(), 1);
        assert_eq!(
            committed[0].positions.get(&device(2)),
            Some(&DiagramPoint { x: 140.0, y: 0.0 })
        );

        // Touching the same edges again adds no duplicate: the existing
        // link already covers them.
        m.handle(EditorInput::PointerDown {
            pos: at(150.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(55.0, 20.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let out = m.handle(EditorInput::PointerUp {
            pos: at(55.0, 20.0),
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links.len(), 1);
        assert_eq!(
            committed[0].positions.get(&device(2)),
            Some(&DiagramPoint { x: 40.0, y: 0.0 })
        );
    }

    #[test]
    fn edge_handles_exist_for_every_device() {
        // No selection needed: every device's exposed edges show a
        // handle so an edge can be grabbed directly.
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));
        let v = m.view();
        assert!(m.selection().is_none());
        for dev in [device(1), device(2)] {
            for side in SIDES {
                assert!(
                    v.handles.iter().any(|h| h.device == dev && h.side == side),
                    "missing handle for {dev:?} {side:?}"
                );
            }
        }
    }

    #[test]
    fn grabbing_an_unselected_edge_selects_and_marks_the_source() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));

        // Grab d2's left-edge handle directly — no prior selection.
        let strip = m
            .view()
            .handles
            .iter()
            .find(|h| h.device == device(2) && h.side == Side::Left)
            .map(|h| h.strip)
            .unwrap();
        let grab = at(
            strip.origin.x + strip.size.w / 2.0,
            strip.origin.y + strip.size.h / 2.0,
        );
        let out = m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });
        assert_eq!(out, vec![EditorOutput::NeedsRepaint]);
        // The grabbed device is selected and the link drag is live.
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));
        assert!(m.view().preview.is_some());

        // Exactly one handle is the source — the grabbed edge.
        let v = m.view();
        let sources: Vec<&HandleView> = v.handles.iter().filter(|h| h.source).collect();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].device, device(2));
        assert_eq!(sources[0].side, Side::Left);
        assert_eq!(sources[0].strip, strip);

        // The drag still commits on a compatible release.
        let target = m
            .view()
            .handles
            .iter()
            .find(|h| h.device == device(1) && h.side == Side::Right)
            .map(|h| h.strip)
            .unwrap();
        let drop = at(target.origin.x + 1.0, target.origin.y + 10.0);
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let out = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links.len(), 1);
        assert_eq!((committed[0].links[0].a.device), device(2));
    }

    #[test]
    fn suggest_available_mirrors_whether_suggest_would_apply() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));
        assert!(m.view().suggest_available);

        // Once every device is linked there is nothing to suggest.
        let applied = m.apply_suggested_links();
        let committed = applies(&mut m, applied);
        assert_eq!(committed.len(), 1);
        assert!(!m.view().suggest_available);
        assert!(m.apply_suggested_links().is_empty());

        // Members (read-only) never see it as available.
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.editable = false;
        let mut ro = EditorModel::new();
        ro.sync(&st);
        assert!(!ro.view().suggest_available);
    }

    #[test]
    fn clicking_a_linked_edge_selects_the_link_not_a_drag() {
        // A link's strip overlaps its edge's handle strip: the press
        // must select the link — the edge can't take another link —
        // not start a link drag.
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);

        let strip = m.view().links[0].a;
        let press = at(strip.origin.x + strip.size.w / 2.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: press,
            button: PointerButton::Left,
        });
        assert!(m.view().preview.is_none());
        m.handle(EditorInput::PointerUp {
            pos: press,
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));
    }

    #[test]
    fn edge_handle_release_covers_only_the_axis_overlap() {
        // d1's right edge spans y 0..40 and d2's left edge y 20..60:
        // they share y 20..40 — px 500..1000 on d1's edge, px 0..500
        // on d2's.
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 20.0)));

        let strip = select_and_handle(&mut m, 1, at(20.0, 20.0), Side::Right);
        let grab = at(strip.origin.x + strip.size.w / 2.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });

        // Drop on d2's left-edge strip below the overlap: the link
        // still covers only the shared run.
        let target = m
            .view()
            .handles
            .iter()
            .find(|h| h.device == device(2) && h.side == Side::Left)
            .map(|h| h.strip)
            .unwrap();
        let drop = at(target.origin.x + 1.0, 55.0);
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let preview = m.view().preview.unwrap();
        assert_eq!(preview.target, Some((device(2), Side::Left)));
        assert!(preview.valid);

        let out = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links.len(), 1);
        let l = &committed[0].links[0];
        assert_eq!(l.direction, Direction::Both);
        assert_eq!((l.a.device, l.a.side), (device(1), Side::Right));
        assert_eq!(
            l.a.span,
            Span {
                start: 32768,
                end: 65535
            }
        );
        assert_eq!((l.b.device, l.b.side), (device(2), Side::Left));
        assert_eq!(
            l.b.span,
            Span {
                start: 0,
                end: 32767
            }
        );
    }

    #[test]
    fn non_overlap_and_body_releases_commit_full_spans() {
        // d2 sits below d1's right edge: its left edge (y 50..90) does
        // not overlap d1's (y 0..40) at all — a strip release still
        // commits full spans.
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 50.0)));

        let strip = select_and_handle(&mut m, 1, at(20.0, 20.0), Side::Right);
        let grab = at(strip.origin.x + 1.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });
        let target = m
            .view()
            .handles
            .iter()
            .find(|h| h.device == device(2) && h.side == Side::Left)
            .map(|h| h.strip)
            .unwrap();
        let drop = at(target.origin.x + 1.0, target.origin.y + 10.0);
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let out = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        let l = &committed[0].links[0];
        assert_eq!((l.a.device, l.a.side), (device(1), Side::Right));
        assert_eq!((l.b.device, l.b.side), (device(2), Side::Left));
        assert_eq!(l.a.span, Span::FULL);
        assert_eq!(l.b.span, Span::FULL);

        // A drop on the node body takes the closest facing edge and
        // keeps the full span even when the edges DO overlap (d2 at
        // y 20..60 shares y 20..40 with d1's right edge).
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 20.0)));
        let strip = select_and_handle(&mut m, 1, at(20.0, 20.0), Side::Right);
        let grab = at(strip.origin.x + 1.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });
        let drop = at(320.0, 30.0);
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let preview = m.view().preview.unwrap();
        assert_eq!(preview.target, Some((device(2), Side::Left)));
        assert!(preview.valid);
        let out = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        let l = &committed[0].links[0];
        assert_eq!((l.b.device, l.b.side), (device(2), Side::Left));
        assert_eq!(l.a.span, Span::FULL);
        assert_eq!(l.b.span, Span::FULL);
    }

    /// Asserts every handle of `dev` is a full-edge strip flush against
    /// its own monitor's `side` edge in the diagram, with `span_px`
    /// offsets from that edge's start, and that exactly `expected`
    /// monitor edges carry one.
    fn assert_handles_on_own_edges(
        m: &EditorModel,
        dev: u8,
        monitors: &[Monitor],
        expected: &[(&str, Side)],
    ) {
        let near = |a: f32, b: f32| (a - b).abs() < 1e-3;
        let v = m.view();
        let node = v.nodes.iter().find(|n| n.device == device(dev)).unwrap();
        let handles: Vec<&HandleView> = v
            .handles
            .iter()
            .filter(|h| h.device == device(dev))
            .collect();
        let mut got: Vec<(String, Side)> = handles
            .iter()
            .map(|h| (h.monitor.0.clone(), h.side))
            .collect();
        got.sort();
        let mut want: Vec<(String, Side)> = expected
            .iter()
            .map(|(id, side)| (id.to_string(), *side))
            .collect();
        want.sort();
        assert_eq!(got, want);
        for h in handles {
            let mon = monitors.iter().find(|mo| mo.id == h.monitor).unwrap();
            let (_, mr) = node
                .monitors
                .iter()
                .find(|(id, _)| *id == h.monitor)
                .unwrap();
            let edge_len = match h.side {
                Side::Left | Side::Right => mon.rect.height(),
                Side::Top | Side::Bottom => mon.rect.width(),
            };
            assert_eq!(h.span_px, (0, edge_len), "{h:?}");
            let s = h.strip;
            let (axis0, axis_len, strip_axis0, strip_axis_len) = match h.side {
                Side::Left | Side::Right => (mr.origin.y, mr.size.h, s.origin.y, s.size.h),
                Side::Top | Side::Bottom => (mr.origin.x, mr.size.w, s.origin.x, s.size.w),
            };
            assert!(near(strip_axis0, axis0), "{h:?} vs {mr:?}");
            assert!(near(strip_axis_len, axis_len), "{h:?} vs {mr:?}");
            let flush = match h.side {
                Side::Left => near(s.origin.x + s.size.w, mr.origin.x),
                Side::Right => near(s.origin.x, mr.origin.x + mr.size.w),
                Side::Top => near(s.origin.y + s.size.h, mr.origin.y),
                Side::Bottom => near(s.origin.y, mr.origin.y + mr.size.h),
            };
            assert!(flush, "{h:?} vs {mr:?}");
            let (n0, n_len) = match h.side {
                Side::Left | Side::Right => (node.origin.y, node.size.h),
                Side::Top | Side::Bottom => (node.origin.x, node.size.w),
            };
            assert!(strip_axis0 >= n0 - 1e-3, "{h:?} vs {node:?}");
            assert!(strip_axis0 + strip_axis_len <= n0 + n_len + 1e-3, "{h:?}");
        }
    }

    #[test]
    fn offset_monitor_handles_lie_on_their_own_edges() {
        // Side by side: m2 starts at x 1920, so its top and bottom
        // edges start 1920 px into the desktop.
        let side_by_side = vec![
            monitor("m1", 0, 0, 1920, 1080),
            monitor("m2", 1920, 0, 3840, 1080),
        ];
        // Stacked: m2 starts at y 1080, offsetting its left and right
        // edges.
        let stacked = vec![
            monitor("m1", 0, 0, 1920, 1080),
            monitor("m2", 0, 1080, 1920, 2160),
        ];
        let cases = [
            (
                side_by_side,
                vec![
                    ("m1", Side::Left),
                    ("m1", Side::Top),
                    ("m1", Side::Bottom),
                    ("m2", Side::Right),
                    ("m2", Side::Top),
                    ("m2", Side::Bottom),
                ],
            ),
            (
                stacked,
                vec![
                    ("m1", Side::Left),
                    ("m1", Side::Right),
                    ("m1", Side::Top),
                    ("m2", Side::Left),
                    ("m2", Side::Right),
                    ("m2", Side::Bottom),
                ],
            ),
        ];
        for (monitors, expected) in cases {
            let members = vec![
                member(1, "Desk PC", true, monitors.clone()),
                member(2, "Laptop", true, vec![monitor("p", 0, 0, 1000, 1000)]),
            ];
            let st = state(
                3,
                layout(3, &[(1, (100.0, 200.0)), (2, (500.0, 0.0))], vec![]),
                members,
            );
            let mut m = EditorModel::new();
            m.sync(&st);
            assert_handles_on_own_edges(&m, 1, &monitors, &expected);
        }
    }

    /// Drags a link from `dev`'s `monitor`/`side` handle onto `target`'s
    /// `target_side` handle at `along` world units on the edge axis and
    /// returns the single committed link.
    fn drag_link_between_handles(
        m: &mut EditorModel,
        (dev, monitor, side): (u8, &str, Side),
        (target, target_side): (u8, Side),
        along: f32,
    ) -> yoink_layout::Link {
        let find = |m: &EditorModel, dev: u8, mon: Option<&str>, side: Side| {
            m.view()
                .handles
                .iter()
                .find(|h| {
                    h.device == device(dev)
                        && h.side == side
                        && mon.is_none_or(|id| h.monitor.0 == id)
                })
                .map(|h| h.strip)
                .unwrap()
        };
        let grab = strip_centre(find(m, dev, Some(monitor), side));
        m.handle(EditorInput::PointerDown {
            pos: at(grab.x, grab.y),
            button: PointerButton::Left,
        });
        let c = strip_centre(find(m, target, None, target_side));
        let drop = match target_side {
            Side::Left | Side::Right => at(c.x, along),
            Side::Top | Side::Bottom => at(along, c.y),
        };
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let preview = m.view().preview.unwrap();
        assert_eq!(preview.target, Some((device(target), target_side)));
        assert!(preview.valid);
        let up = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        let committed = applies(&mut *m, up);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links.len(), 1);
        committed[0].links[0].clone()
    }

    #[test]
    fn link_from_offset_monitor_edge_covers_that_edge() {
        // Stacked: m2 (y 1080..2160) is world y 43.2..86.4 at node
        // y 0. d2's 2160-px-tall left edge spans world y 0..86.4, so
        // m2's whole right edge faces d2's lower half.
        let members = vec![
            member(
                1,
                "Desk PC",
                true,
                vec![
                    monitor("m1", 0, 0, 1920, 1080),
                    monitor("m2", 0, 1080, 1920, 2160),
                ],
            ),
            member(2, "Laptop", true, vec![monitor("p", 0, 0, 1000, 2160)]),
        ];
        let st = state(
            3,
            layout(3, &[(1, (0.0, 0.0)), (2, (300.0, 0.0))], vec![]),
            members,
        );
        let mut m = EditorModel::new();
        m.sync(&st);
        let l = drag_link_between_handles(&mut m, (1, "m2", Side::Right), (2, Side::Left), 70.0);
        assert_eq!(l.a, edge(1, "m2", Side::Right, Span::FULL));
        let lower_half = Span {
            start: 32768,
            end: 65535,
        };
        assert_eq!(l.b, edge(2, "p", Side::Left, lower_half));

        // Side by side: m2 (x 1920..3840) is world x 76.8..153.6 at
        // node x 0. d2's 3840-px-wide bottom edge above spans world
        // x 0..153.6, so m2's top edge faces d2's right half only.
        let members = vec![
            member(
                1,
                "Desk PC",
                true,
                vec![
                    monitor("m1", 0, 0, 1920, 1080),
                    monitor("m2", 1920, 0, 3840, 1080),
                ],
            ),
            member(2, "Laptop", true, vec![monitor("p", 0, 0, 3840, 1080)]),
        ];
        let st = state(
            3,
            layout(3, &[(1, (0.0, 100.0)), (2, (0.0, 0.0))], vec![]),
            members,
        );
        let mut m = EditorModel::new();
        m.sync(&st);
        let l = drag_link_between_handles(&mut m, (1, "m2", Side::Top), (2, Side::Bottom), 120.0);
        assert_eq!(l.a, edge(1, "m2", Side::Top, Span::FULL));
        assert_eq!(l.b, edge(2, "p", Side::Bottom, lower_half));
    }

    #[test]
    fn outer_segments_are_offsets_from_each_edge_start() {
        // m2 sits beside m1, shifted down by half its height: m1's
        // right edge is exposed above m2 and m2's left edge below m1.
        let mons = vec![
            monitor("m1", 0, 0, 1920, 1080),
            monitor("m2", 1920, 540, 3840, 1620),
        ];
        assert_eq!(outer_segments(&mons, 0, Side::Right), vec![(0, 540)]);
        assert_eq!(outer_segments(&mons, 1, Side::Left), vec![(540, 1080)]);
        assert_eq!(outer_segments(&mons, 1, Side::Top), vec![(0, 1920)]);
        assert_eq!(outer_segments(&mons, 1, Side::Right), vec![(0, 1080)]);

        // The handles report the same offsets.
        let members = vec![member(1, "Desk PC", true, mons)];
        let st = state(3, layout(3, &[(1, (0.0, 0.0))], vec![]), members);
        let mut m = EditorModel::new();
        m.sync(&st);
        let span = |mon: &str, side: Side| {
            m.view()
                .handles
                .iter()
                .find(|h| h.monitor.0 == mon && h.side == side)
                .map(|h| h.span_px)
                .unwrap()
        };
        assert_eq!(span("m1", Side::Right), (0, 540));
        assert_eq!(span("m2", Side::Left), (540, 1080));

        // Extreme peer coordinates saturate like `PxRect::width`
        // instead of overflowing.
        let wide = vec![
            monitor("a", i32::MIN, 0, i32::MAX, 10),
            monitor("b", 0, 10, 10, 20),
        ];
        assert_eq!(outer_segments(&wide, 0, Side::Bottom), vec![(0, i32::MAX)]);
        assert_eq!(outer_segments(&wide, 0, Side::Top), vec![(0, i32::MAX)]);
        assert_eq!(outer_segments(&wide, 1, Side::Top), Vec::new());
    }

    #[test]
    fn body_drop_falls_through_a_monitorless_node() {
        // d2 is a monitorless placeholder painted on top of d3: a drop
        // over it falls through to d3's closest facing edge.
        let members = vec![
            member(1, "Desk PC", true, vec![monitor("m1", 0, 0, 1000, 1000)]),
            member(3, "Tablet", true, vec![monitor("m1", 0, 0, 1000, 1000)]),
            member(2, "Empty", true, vec![]),
        ];
        let st = state(
            5,
            layout(
                5,
                &[(1, (0.0, 0.0)), (3, (300.0, 0.0)), (2, (300.0, 0.0))],
                vec![],
            ),
            members,
        );
        let mut m = EditorModel::new();
        m.sync(&st);

        let strip = select_and_handle(&mut m, 1, at(20.0, 20.0), Side::Right);
        let grab = at(strip.origin.x + 1.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: grab,
            button: PointerButton::Left,
        });
        let drop = at(310.0, 20.0);
        m.handle(EditorInput::PointerMove {
            pos: drop,
            buttons: BUTTON_BIT_LEFT,
        });
        let preview = m.view().preview.unwrap();
        assert_eq!(preview.target, Some((device(3), Side::Left)));
        assert!(preview.valid);
        let out = m.handle(EditorInput::PointerUp {
            pos: drop,
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(
            (committed[0].links[0].b.device, committed[0].links[0].b.side),
            (device(3), Side::Left)
        );
    }

    #[test]
    fn touch_proposal_covers_only_the_touching_span() {
        // Dragging d2 to (40,20) makes its left edge (y 20..60) touch
        // d1's right edge (y 0..40): the proposed link covers only
        // y 20..40 — px 0..500 on d2's edge, px 500..1000 on d1's.
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 300.0)));

        m.handle(EditorInput::PointerDown {
            pos: at(320.0, 320.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerMove {
            pos: at(60.0, 40.0),
            buttons: BUTTON_BIT_LEFT,
        });
        let out = m.handle(EditorInput::PointerUp {
            pos: at(60.0, 40.0),
            button: PointerButton::Left,
        });
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(
            committed[0].positions.get(&device(2)),
            Some(&DiagramPoint { x: 40.0, y: 20.0 })
        );
        assert_eq!(committed[0].links.len(), 1);
        let l = &committed[0].links[0];
        assert_eq!(l.direction, Direction::Both);
        // The dragged device is `a`; its span is the touching upper
        // part of its own left edge.
        assert_eq!((l.a.device, l.a.side), (device(2), Side::Left));
        assert_eq!(
            l.a.span,
            Span {
                start: 0,
                end: 32767
            }
        );
        assert_eq!((l.b.device, l.b.side), (device(1), Side::Right));
        assert_eq!(
            l.b.span,
            Span {
                start: 32768,
                end: 65535
            }
        );
    }

    #[test]
    fn reverse_on_both_link_is_a_noop() {
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);

        // Select the link, then reverse it: a Both link's ends are
        // interchangeable, so nothing is emitted and no undo state
        // is pushed.
        let strip = m.view().links[0].a;
        let click = at(strip.origin.x + strip.size.w / 2.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: click,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: click,
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));
        assert!(m.reverse_selected_link().is_empty());
        assert!(!m.can_undo() && !m.can_redo());
        let l = &m.draft.links[0];
        assert_eq!(l.a.device, device(1));
        assert_eq!(l.b.device, device(2));
        assert_eq!(l.direction, Direction::Both);
    }

    #[test]
    fn delete_reverse_and_one_way_link_ops() {
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);

        // Click the link's strip to select it (x 40..43 on d1's right).
        let strip = m.view().links[0].a;
        let click = at(strip.origin.x + strip.size.w / 2.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: click,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: click,
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));

        // Make it one-way.
        let out = m.set_selected_link_direction(Direction::AToB);
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links[0].direction, Direction::AToB);

        // Reverse swaps the ends (the cursor may only leave from `a`).
        let out = m.reverse_selected_link();
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].links[0].a.device, device(2));
        assert_eq!(committed[0].links[0].b.device, device(1));
        assert_eq!(committed[0].links[0].direction, Direction::AToB);

        // Back to Both; setting the same direction again is a no-op.
        let out = m.set_selected_link_direction(Direction::Both);
        assert_eq!(applies(&mut m, out)[0].links[0].direction, Direction::Both);
        assert!(m.set_selected_link_direction(Direction::Both).is_empty());

        // Delete removes the selected link and clears the selection.
        let out = m.delete_selected();
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert!(committed[0].links.is_empty());
        assert_eq!(m.selection(), None);
        assert!(m.delete_selected().is_empty());

        // Re-sync the link, then delete the device: its links AND its
        // position entry go; the member node itself stays.
        m.sync(&st);
        m.handle(EditorInput::PointerDown {
            pos: at(20.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: at(20.0, 20.0),
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));
        let out = m.delete_selected();
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert!(committed[0].links.is_empty());
        assert!(!committed[0].positions.contains_key(&device(1)));
        assert!(m.view().nodes.iter().any(|n| n.device == device(1)));

        // The Delete key routes to the same operation.
        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));
        let out = m.handle(EditorInput::Key(EditorKey::Delete));
        let committed = applies(&mut m, out);
        assert_eq!(committed.len(), 1);
        assert!(!committed[0].positions.contains_key(&device(2)));
    }

    /// A device-node delete clears its draft position. Click its node
    /// to select it first.
    fn delete_position(m: &mut EditorModel, pos: Vec2) {
        m.handle(EditorInput::PointerDown {
            pos,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos,
            button: PointerButton::Left,
        });
        m.delete_selected();
    }

    /// The room changed under the draft (the engine auto-placed a new
    /// member): the draft gains that position but keeps the user's own
    /// deletions and arrangement (phase-3b §P3b-A).
    #[test]
    fn external_change_rebases_dirty_draft() {
        let st = two_nodes((0.0, 0.0), (300.0, 0.0));
        let mut m = EditorModel::new();
        m.sync(&st);

        // Draft-only edit: delete device 2's position.
        delete_position(&mut m, at(310.0, 20.0));
        assert!(m.view().unsynced);

        // The engine meanwhile auto-placed member 3 (external write).
        let mut st2 = two_nodes((0.0, 0.0), (300.0, 0.0));
        st2.revision = 6;
        st2.layout = layout(
            6,
            &[(1, (0.0, 0.0)), (2, (300.0, 0.0)), (3, (600.0, 0.0))],
            vec![],
        );
        st2.members
            .push(member(3, "TV", true, vec![monitor("m1", 0, 0, 800, 600)]));
        m.sync(&st2);

        // Still dirty — and the publish carries the user's deletion AND
        // the engine's new position: neither side silently wins.
        assert!(m.view().unsynced);
        let sync_out = m.handle(EditorInput::Sync);
        let published = applies(&mut m, sync_out);
        assert_eq!(published.len(), 1);
        assert!(published[0].positions.contains_key(&device(1)));
        assert!(!published[0].positions.contains_key(&device(2)));
        assert_eq!(
            published[0].positions.get(&device(3)),
            Some(&DiagramPoint { x: 600.0, y: 0.0 })
        );
    }

    /// A snapshot built before the Sync commit can land after it: it
    /// must not revert the canvas or wipe the undo history
    /// (phase-3b §P3b-A).
    #[test]
    fn pre_commit_snapshot_does_not_revert_published_layout() {
        let st = two_nodes((0.0, 0.0), (300.0, 0.0));
        let mut m = EditorModel::new();
        m.sync(&st);

        delete_position(&mut m, at(310.0, 20.0));
        let sync_out = m.handle(EditorInput::Sync);
        let published = applies(&mut m, sync_out);
        assert_eq!(published.len(), 1);
        assert_eq!(m.shown_revision(), 6);
        assert!(!m.view().unsynced);
        assert!(m.publish_pending());

        // The stale snapshot: old layout at the old revision. Nothing
        // about the canvas or the draft may change.
        m.sync(&st);
        assert_eq!(m.shown_revision(), 6);
        assert!(!m.view().unsynced);
        assert!(m.publish_pending());
        // Undo history survived the stale snapshot.
        assert!(!m.undo().is_empty());
        m.redo();

        // The echo resolves the publish.
        let mut st2 = two_nodes((0.0, 0.0), (300.0, 0.0));
        st2.revision = 6;
        st2.layout = published[0].clone();
        m.sync(&st2);
        assert!(!m.publish_pending());
        assert!(!m.view().unsynced);
    }

    /// A refused publish restores the pre-commit base: the draft goes
    /// back to unsent work that can be re-synced (phase-3b §P3b-A).
    #[test]
    fn publish_rejection_restores_base() {
        let st = two_nodes((0.0, 0.0), (300.0, 0.0));
        let mut m = EditorModel::new();
        m.sync(&st);

        delete_position(&mut m, at(310.0, 20.0));
        let sync_out = m.handle(EditorInput::Sync);
        let published = applies(&mut m, sync_out);
        assert_eq!(published.len(), 1);

        m.note_publish_rejected();
        assert_eq!(m.shown_revision(), 5);
        assert!(m.view().unsynced);
        assert!(!m.publish_pending());

        // The unchanged room layout arrives: the draft stays dirty.
        m.sync(&st);
        assert!(m.view().unsynced);
        // Re-syncing publishes the same edit again.
        let sync_out = m.handle(EditorInput::Sync);
        let published = applies(&mut m, sync_out);
        assert_eq!(published.len(), 1);
        assert!(!published[0].positions.contains_key(&device(2)));
    }

    #[test]
    fn edits_stay_draft_until_sync() {
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);
        assert!(!m.view().unsynced);

        // Delete the link: the view changes but nothing is emitted.
        for _ in 0..3 {
            m.handle(EditorInput::Key(EditorKey::Tab));
        }
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));
        let out = m.delete_selected();
        assert!(out == [EditorOutput::NeedsRepaint]);
        assert!(m.view().links.is_empty() && m.view().unsynced);

        // Sync publishes the accumulated draft as one ApplyLayout.
        let sync_out = m.handle(EditorInput::Sync);
        let published = applies(&mut m, sync_out);
        assert_eq!(published.len(), 1);
        assert!(published[0].links.is_empty());
        assert!(!m.view().unsynced);

        // A clean draft publishes nothing.
        assert!(m.handle(EditorInput::Sync).is_empty());
    }

    #[test]
    fn discard_restores_room_layout() {
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);
        for _ in 0..3 {
            m.handle(EditorInput::Key(EditorKey::Tab));
        }
        m.delete_selected();
        assert!(m.view().links.is_empty() && m.dirty());

        m.handle(EditorInput::DiscardDraft);
        assert_eq!(m.view().links.len(), 1);
        assert!(!m.dirty());
        assert!(m.handle(EditorInput::Sync).is_empty());
    }

    #[test]
    fn engine_sync_keeps_unsynced_draft() {
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);
        for _ in 0..3 {
            m.handle(EditorInput::Key(EditorKey::Tab));
        }
        m.delete_selected();
        // A member join bumps the revision and adds a position; the
        // draft (minus its link) survives.
        let mut echo = st.clone();
        echo.revision = 6;
        echo.layout.revision = 6;
        m.sync(&echo);
        assert!(m.dirty());
        assert!(m.view().links.is_empty());
        let sync_out = m.handle(EditorInput::Sync);
        let published = applies(&mut m, sync_out);
        assert_eq!(published[0].links.len(), 0);
        assert_eq!(published[0].revision, 7);
    }

    #[test]
    fn undo_redo_restore_committed_layout_states() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));
        assert!(!m.can_undo());
        assert!(!m.can_redo());
        let at = |m: &EditorModel, dev: u8| {
            m.view()
                .nodes
                .iter()
                .find(|n| n.device == device(dev))
                .unwrap()
                .origin
        };

        // Two draft commits: a nudge, then a link. Nothing is sent yet.
        m.handle(EditorInput::Key(EditorKey::Tab));
        m.handle(EditorInput::Key(EditorKey::ArrowRight));
        let out = m.propose_link(
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
            Direction::Both,
        );
        assert!(out == [EditorOutput::NeedsRepaint]);
        assert_eq!(m.view().links.len(), 1);
        assert_eq!(at(&m, 1), DiagramPoint { x: 1.0, y: 0.0 });
        assert!(m.can_undo() && !m.can_redo() && m.dirty());

        // Undo pops the link commit: the draft loses it.
        let _ = m.undo();
        assert!(m.view().links.is_empty());
        assert!(m.can_undo() && m.can_redo());

        // Undo again restores the pre-nudge draft: clean again.
        let _ = m.undo();
        assert_eq!(at(&m, 1), DiagramPoint { x: 0.0, y: 0.0 });
        assert!(!m.can_undo() && !m.dirty());

        // Redo steps forward through the same drafts.
        let _ = m.redo();
        assert_eq!(at(&m, 1), DiagramPoint { x: 1.0, y: 0.0 });
        assert!(m.can_redo());
        let _ = m.redo();
        assert_eq!(m.view().links.len(), 1);
        assert!(!m.can_redo());

        // The accumulated draft publishes as one ApplyLayout.
        let committed = applies_rev(&mut m, Vec::new());
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].0, 5);
        assert_eq!(committed[0].1.revision, 6);
        assert_eq!(committed[0].1.links.len(), 1);

        // A new commit clears the redo stack.
        m.handle(EditorInput::Key(EditorKey::Tab));
        let _ = m.undo();
        m.handle(EditorInput::Key(EditorKey::ArrowRight));
        assert!(!m.can_redo());

        // The Undo/Redo keys reach the same paths through `handle`.
        m.handle(EditorInput::Key(EditorKey::Undo));
        m.handle(EditorInput::Key(EditorKey::Redo));
    }

    #[test]
    fn undo_stack_cleared_on_external_revision_change() {
        let mut m = EditorModel::new();
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));
        m.handle(EditorInput::Key(EditorKey::Tab));
        m.handle(EditorInput::Key(EditorKey::ArrowRight));
        assert!(m.can_undo());

        // A sync that merely echoes the committed layout keeps history.
        let mut st = two_nodes((1.0, 0.0), (300.0, 0.0));
        st.revision = 6;
        st.layout.revision = 6;
        m.sync(&st);
        assert!(m.can_undo());

        // An externally advanced revision clears it.
        let mut st = two_nodes((5.0, 0.0), (300.0, 0.0));
        st.revision = 9;
        st.layout.revision = 9;
        m.sync(&st);
        assert!(!m.can_undo());
        assert!(!m.can_redo());
        assert!(m.undo().is_empty());
        assert!(m.redo().is_empty());
        // The model adopted the external base.
        let v = m.view();
        let n1 = v.nodes.iter().find(|n| n.device == device(1)).unwrap();
        assert!(close_pt(n1.origin, DiagramPoint { x: 5.0, y: 0.0 }));
    }

    #[test]
    fn read_only_member_allows_pan_zoom_select_only() {
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.this_device = device(2);
        st.editable = false;
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        let mut m = EditorModel::new();
        m.sync(&st);

        // No edge handles are offered to a member.
        assert!(m.view().handles.is_empty());

        // Selection works: a node, then the link's strip.
        m.handle(EditorInput::PointerDown {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: at(310.0, 20.0),
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Device(device(2))));
        let strip = m.view().links[0].a;
        let click = at(strip.origin.x + strip.size.w / 2.0, 20.0);
        m.handle(EditorInput::PointerDown {
            pos: click,
            button: PointerButton::Left,
        });
        m.handle(EditorInput::PointerUp {
            pos: click,
            button: PointerButton::Left,
        });
        assert_eq!(m.selection(), Some(Selection::Link(LinkId(1))));

        // Every mutating op is refused: no outputs at all.
        assert!(m.delete_selected().is_empty());
        assert!(m.reverse_selected_link().is_empty());
        assert!(m.set_selected_link_direction(Direction::AToB).is_empty());
        assert!(
            m.propose_link(
                edge(1, "m1", Side::Left, Span::FULL),
                edge(2, "m1", Side::Right, Span::FULL),
                Direction::Both,
            )
            .is_empty()
        );
        assert!(m.undo().is_empty());
        assert!(m.redo().is_empty());
        assert!(!m.can_undo() && !m.can_redo());
        assert!(m.handle(EditorInput::Key(EditorKey::Delete)).is_empty());
        assert!(m.handle(EditorInput::Key(EditorKey::Undo)).is_empty());
        assert!(m.handle(EditorInput::Key(EditorKey::Redo)).is_empty());
        assert!(m.handle(EditorInput::Key(EditorKey::ArrowRight)).is_empty());

        // Pan, zoom and selection stay live.
        m.handle(EditorInput::Scroll {
            pos: at(0.0, 0.0),
            delta: at(5.0, 7.0),
            ctrl: false,
        });
        assert_eq!(m.view().pan, at(5.0, 7.0));
        m.handle(EditorInput::Scroll {
            pos: at(0.0, 0.0),
            delta: at(0.0, 120.0),
            ctrl: true,
        });
        assert!(m.view().zoom > 1.0);
        // The link was selected above, so Tab wraps the cycle.
        m.handle(EditorInput::Key(EditorKey::Tab));
        assert_eq!(m.selection(), None);
        m.handle(EditorInput::Key(EditorKey::Tab));
        assert_eq!(m.selection(), Some(Selection::Device(device(1))));
        // Still nothing applied.
        assert_eq!(m.view().links.len(), 1);
    }

    #[test]
    fn from_snapshot_maps_members_displays_and_flags() {
        let mut snap = crate::test_support::snapshot();
        snap.room = yoink_core::RoomState::Hosting;
        snap.layout = layout(7, &[(1, (10.0, 20.0)), (2, (300.0, 0.0))], vec![]);
        let info =
            |n: u8, name: &str, is_host: bool, online: bool, monitors| yoink_core::MemberInfo {
                device_id: crate::test_support::device(n),
                cert_fp: crate::test_support::cert(n),
                name: name.to_owned(),
                display_disambiguator: None,
                is_host,
                online,
                addrs: Vec::new(),
                monitors,
            };
        snap.roster = vec![
            info(
                1,
                "Desk PC",
                true,
                true,
                vec![monitor("m1", 0, 0, 1920, 1080)],
            ),
            info(2, "", false, false, vec![monitor("m1", 0, 0, 1366, 768)]),
        ];

        let st = EditorModel::state_from_snapshot(&snap);
        assert_eq!(st.this_device, device(1));
        assert_eq!(st.host_device, device(1));
        assert!(st.editable);
        assert_eq!(st.revision, 7);
        assert_eq!(st.layout, snap.layout);
        assert_eq!(st.members.len(), 2);
        assert_eq!(st.members[0].device, device(1));
        assert_eq!(st.members[0].name, "Desk PC");
        assert!(st.members[0].online);
        assert_eq!(st.members[0].monitors.len(), 1);
        assert_eq!(st.members[0].monitors[0].rect.right, 1920);
        // The empty name is sanitised to the fallback; `online` and the
        // member's reported monitors carry through unchanged.
        assert_eq!(st.members[1].device, device(2));
        assert_eq!(st.members[1].name, DEFAULT_DEVICE_NAME);
        assert!(!st.members[1].online);
        assert_eq!(st.members[1].monitors[0].rect.right, 1366);

        // A member sees the same diagram read-only.
        snap.room = yoink_core::RoomState::Joined;
        snap.this_device.id = crate::test_support::device(2);
        let st = EditorModel::state_from_snapshot(&snap);
        assert!(!st.editable);
        assert_eq!(st.this_device, device(2));
        assert_eq!(st.host_device, device(1));

        // With no `is_host` roster entry the host falls back to this
        // device (the no-room empty editor).
        snap.roster[0].is_host = false;
        snap.roster[1].is_host = false;
        let st = EditorModel::state_from_snapshot(&snap);
        assert_eq!(st.host_device, device(2));
    }

    #[test]
    fn guidance_text_for_each_empty_state() {
        let mut m = EditorModel::new();
        // Not in a room: no members at all.
        assert_eq!(m.view().empty_hint.as_deref(), Some(HINT_NO_ROOM));

        // In a room, but alone.
        m.sync(&state(
            1,
            layout(1, &[(1, (0.0, 0.0))], vec![]),
            vec![member(
                1,
                "Desk PC",
                true,
                vec![monitor("m1", 0, 0, 1000, 800)],
            )],
        ));
        assert_eq!(m.view().empty_hint.as_deref(), Some(HINT_ONE_DEVICE));

        // Several devices but nothing linked yet.
        m.sync(&two_nodes((0.0, 0.0), (300.0, 0.0)));
        assert_eq!(m.view().empty_hint.as_deref(), Some(HINT_NO_LINKS));

        // Once a link exists there is nothing left to explain.
        let mut st = two_nodes((0.0, 0.0), (300.0, 0.0));
        st.layout.links = vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        )];
        m.sync(&st);
        assert_eq!(m.view().empty_hint, None);
    }

    #[test]
    fn layout_error_text_covers_every_kind() {
        // Keep all ErrorKind variants here: each must produce a
        // distinct non-empty sentence naming the offending link.
        let kinds = [
            ErrorKind::SameDevice,
            ErrorKind::WrongSides,
            ErrorKind::InvalidSpan,
            ErrorKind::OverlappingSpans,
            ErrorKind::DuplicateLinkId,
            ErrorKind::MissingDevice,
            ErrorKind::MissingMonitor,
        ];
        let mut texts = BTreeSet::new();
        for kind in kinds {
            let text = layout_error_text(&LayoutError {
                link: Some(LinkId(3)),
                kind,
            });
            assert!(text.starts_with("Link 3 "), "{text}");
            assert!(texts.insert(text), "duplicate text for {kind:?}");
            // Without a link id the sentence still stands alone.
            assert!(
                !layout_error_text(&LayoutError { link: None, kind }).is_empty(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn suggest_links_action_merges_and_applies_once() {
        // Three single-monitor PCs in a row; devices 1 and 2 are
        // already linked, device 3 is not.
        let members = vec![
            member(1, "Desk PC", true, vec![monitor("m1", 0, 0, 1000, 800)]),
            member(2, "Laptop", true, vec![monitor("m1", 0, 0, 1000, 800)]),
            member(3, "Tablet", true, vec![monitor("m1", 0, 0, 1000, 800)]),
        ];
        let existing = link(
            7,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
        );
        let st = state(
            5,
            layout(
                5,
                &[(1, (0.0, 0.0)), (2, (100.0, 0.0)), (3, (200.0, 0.0))],
                vec![existing.clone()],
            ),
            members,
        );

        let mut m = EditorModel::new();
        m.sync(&st);
        assert!(m.view().issues.is_empty());

        let suggested = m.apply_suggested_links();
        let applied = applies_rev(&mut m, suggested);
        assert_eq!(applied.len(), 1, "the whole suggestion set is one commit");
        let (base_rev, merged) = &applied[0];
        assert_eq!(*base_rev, 5);
        assert_eq!(
            merged.links.len(),
            2,
            "the original link plus the suggestion"
        );
        assert_eq!(merged.links[0], existing);
        let new = &merged.links[1];
        // Device 3 was unlinked and is nearest to device 2 (it sits to
        // its right): the link is `a` = device 3's left edge, `b` =
        // device 2's right edge, full spans on equal-length edges,
        // two-way, with a fresh id continuing next_link_id.
        assert_eq!(new.id, LinkId(8));
        assert_eq!(new.direction, Direction::Both);
        assert_eq!(new.a.device, device(3));
        assert_eq!(new.b.device, device(2));
        assert_eq!(new.a.side, Side::Left);
        assert_eq!(new.b.side, Side::Right);
        assert_eq!(new.a.span, Span::FULL);
        assert_eq!(new.b.span, Span::FULL);
        assert!(is_valid(&validate(merged, &m.display_map())));

        // Every device is linked now: a second press has nothing to do.
        assert!(m.apply_suggested_links().is_empty());

        // A read-only member never emits.
        let mut st = st;
        st.editable = false;
        let mut m = EditorModel::new();
        m.sync(&st);
        assert!(m.apply_suggested_links().is_empty());
    }
}
