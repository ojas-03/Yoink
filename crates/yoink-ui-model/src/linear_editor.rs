//! The linear topology editor model: five fixed slots in a row, each
//! holding one room device or nothing. Every pair of adjacent occupied
//! slots is linked (a gap breaks the chain); each link's two ends are a
//! configurable side plus a monitor. Pure state, no GPUI dependency —
//! the view renders [`LinearView`] and feeds [`LinearEditor`] methods.
//!
//! Draft semantics mirror [`crate::editor_vm::EditorModel`]: edits stay
//! local until `publish` emits one `EditorOutput::ApplyLayout` (the
//! view's `Command::ReplaceLayout`), `discard` reverts to the synced
//! base, and members never hold a draft.

use std::collections::{BTreeMap, BTreeSet};

use yoink_layout::crossing::outer_edges;
use yoink_layout::{
    DeviceId, DiagramPoint, Direction, DisplayMap, EdgeRef, Layout, LayoutError, Link, LinkId,
    MonitorId, Side, Span, is_valid, validate,
};
use yoink_proto::DEFAULT_DEVICE_NAME;

use crate::display_name;
use crate::editor_vm::{EditorMember, EditorOutput, EditorState};

/// The number of slots in the row.
pub const SLOT_COUNT: usize = 5;

/// Diagram-space distance between consecutive slot positions written
/// into [`Layout::positions`] (roughly a 1080p node's width plus gap at
/// [`crate::editor_vm::NODE_SCALE`]).
const SLOT_X_STEP: f32 = 120.0;

/// Shown when the model has no members at all (not in a room).
const HINT_NO_ROOM: &str =
    "You are not in a room yet. Create or join a room, then arrange your screens here.";

/// Shown when this PC is the room's only member.
const HINT_ONE_DEVICE: &str =
    "Only this PC is in the room. Join the room from another PC to arrange its screens here.";

/// Shown when several devices are in the room but nothing is placed.
const HINT_EMPTY: &str = "Pick a PC for each slot; adjacent PCs share a link.";

/// The warning an end gets when its chosen side has no free outer-edge
/// run: a physical monitor covers that side.
const WARN_COVERED_SIDE: &str = "a physical monitor sits on that side";

/// Which end of an adjacent slot pair a change targets: the device in
/// the left slot or the one in the right slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PairEnd {
    /// The end on the left slot's device (the link's `a` end).
    Left,
    /// The end on the right slot's device (the link's `b` end).
    Right,
}

/// One link end as configured: a side plus a monitor choice. `None`
/// means automatic: the device's primary monitor when it has a free
/// outer-edge run on that side, else the first monitor that does.
#[derive(Debug, Clone, PartialEq)]
struct EndChoice {
    /// Which edge the cursor crosses.
    side: Side,
    /// Explicit monitor, or `None` for automatic.
    monitor: Option<MonitorId>,
}

/// Both ends of the link between two adjacent slots, stamped with the
/// devices they were configured for. A different pair in those slots
/// falls back to the defaults, so a stale choice can never leak onto a
/// link it was not made for.
#[derive(Debug, Clone, PartialEq)]
struct PairEnds {
    /// The device in the left slot when the ends were set.
    left_device: DeviceId,
    /// The device in the right slot when the ends were set.
    right_device: DeviceId,
    /// The left device's end (default: exits `Right`).
    left: EndChoice,
    /// The right device's end (default: enters `Left`).
    right: EndChoice,
}

impl PairEnds {
    /// The default ends for the link between `left` and `right`.
    fn new(left: DeviceId, right: DeviceId) -> Self {
        Self {
            left_device: left,
            right_device: right,
            left: EndChoice {
                side: Side::Right,
                monitor: None,
            },
            right: EndChoice {
                side: Side::Left,
                monitor: None,
            },
        }
    }
}

/// The editable state: which device each slot holds and any non-default
/// end configuration, keyed by the pair's left slot index.
#[derive(Debug, Clone, PartialEq)]
struct LinearDraft {
    /// The device each slot holds (`None` = empty).
    slots: [Option<DeviceId>; SLOT_COUNT],
    /// Configured ends for pair `(i, i + 1)`, keyed by `i`.
    ends: BTreeMap<usize, PairEnds>,
}

impl Default for LinearDraft {
    fn default() -> Self {
        Self {
            slots: [None; SLOT_COUNT],
            ends: BTreeMap::new(),
        }
    }
}

/// The slot a device occupies, or `None` — the picker's choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotChoice {
    /// The slot stays empty.
    Empty,
    /// This device goes into the slot (moving it off any other slot).
    Device(DeviceId),
}

/// Read-only render data for the linear editor.
#[derive(Debug, Clone, PartialEq)]
pub struct LinearView {
    /// This device may edit (it hosts the room).
    pub editable: bool,
    /// The draft holds edits the room has not been sent yet.
    pub unsynced: bool,
    /// Sync is blocked: an end has no usable monitor edge, or the
    /// resulting layout would fail validation. The Sync button is
    /// disabled; fix the warned end or empty a slot.
    pub sync_blocked: bool,
    /// The five slots, left to right.
    pub slots: Vec<SlotView>,
    /// The four connectors between adjacent slots.
    pub connectors: Vec<ConnectorView>,
    /// Every room device, for the slot picker.
    pub devices: Vec<DeviceRow>,
    /// Validation issues in the draft layout (same banner row the old
    /// editor used; see [`crate::layout_error_text`]).
    pub issues: Vec<LayoutError>,
    /// Plain-English guidance when the page is empty or near-empty.
    pub empty_hint: Option<String>,
}

/// One slot for painting.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotView {
    /// The slot's index (0..[`SLOT_COUNT`]).
    pub index: usize,
    /// The assigned device, or `None` for an empty slot.
    pub device: Option<DeviceId>,
    /// Display name (`None` when empty or the device left the room).
    pub name: Option<String>,
    /// Whether the host currently reaches the device.
    pub online: bool,
    /// This node is the PC the app runs on.
    pub is_self: bool,
    /// This device hosts the room.
    pub is_host: bool,
}

/// A room device, for the slot picker's row list.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceRow {
    /// The member's device id.
    pub device: DeviceId,
    /// Display name.
    pub name: String,
    /// Whether the host currently reaches the device.
    pub online: bool,
    /// This is the PC the app runs on.
    pub is_self: bool,
    /// This device hosts the room.
    pub is_host: bool,
}

/// The connector between slots `pair` and `pair + 1`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectorView {
    /// The pair's left slot index.
    pub pair: usize,
    /// Both slots are occupied, so the pair is linked.
    pub active: bool,
    /// The link's two ends (`left` is slot `pair`'s device, `right` is
    /// slot `pair + 1`'s). `None` while the pair has a gap.
    pub ends: Option<(EndView, EndView)>,
}

/// One link end for painting.
#[derive(Debug, Clone, PartialEq)]
pub struct EndView {
    /// The side the end is configured to use.
    pub side: Side,
    /// The explicit monitor choice (`None` = automatic).
    pub monitor_choice: Option<MonitorId>,
    /// The monitor the end resolves to, if any.
    pub resolved_monitor: Option<MonitorId>,
    /// Monitor picker rows `(id, label)`, non-empty only when the
    /// device reports more than one monitor.
    pub monitors: Vec<(MonitorId, String)>,
    /// Why this end cannot be used (`None` = usable).
    pub warning: Option<String>,
    /// A drag reorder changed this pair's devices: the end was reset
    /// and must be re-picked before Sync (no silent external-monitor
    /// edge grab).
    pub needs_pick: bool,
}

/// The linear editor's mutable state: the layout last synced from the
/// engine, its linearisation and the working draft.
#[derive(Debug)]
pub struct LinearEditor {
    editable: bool,
    this_device: DeviceId,
    host_device: DeviceId,
    /// The engine's revision for `base`; bumped optimistically after
    /// each emitted `ApplyLayout` so consecutive publishes chain.
    revision: u64,
    /// The layout last synced from the engine (or optimistically
    /// committed).
    base: Layout,
    /// The working draft the view renders.
    draft: LinearDraft,
    /// `base` linearised; `draft != base_draft` means unsent work.
    base_draft: LinearDraft,
    /// While a publish is in flight: the (revision, layout) the draft
    /// was built on, so a pre-commit snapshot is not mistaken for an
    /// external change and an engine refusal can restore the base.
    pending_publish: Option<(u64, Layout, LinearDraft)>,
    members: Vec<EditorMember>,
    /// False until the first sync: the empty default draft is not
    /// unsent work — the first room state always loads.
    seeded: bool,
    /// Pair ends a drag reorder reset: each `(pair, end)` entry blocks
    /// Sync until the user re-picks that end's side or monitor. Only
    /// counts while the pair is still occupied.
    reconfirm: BTreeSet<(usize, PairEnd)>,
}

impl Default for LinearEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl LinearEditor {
    /// An empty, read-only model.
    pub fn new() -> Self {
        Self {
            editable: false,
            this_device: DeviceId([0; 32]),
            host_device: DeviceId([0; 32]),
            revision: 0,
            base: Layout::default(),
            draft: LinearDraft::default(),
            base_draft: LinearDraft::default(),
            pending_publish: None,
            members: Vec::new(),
            seeded: false,
            reconfirm: BTreeSet::new(),
        }
    }

    /// Adopt the latest engine state. A dirty draft survives external
    /// layout changes (it is the host's unsent work until `publish` or
    /// `discard`); a clean draft — and a member's always — tracks the
    /// room layout re-linearised.
    pub fn sync(&mut self, state: &EditorState) {
        self.this_device = state.this_device;
        self.host_device = state.host_device;
        self.editable = state.editable;
        self.members = state.members.clone();
        if let Some((_, old, _)) = &self.pending_publish {
            if same_layout(&state.layout, old) {
                // A snapshot built from pre-commit engine state: not an
                // external change.
                return;
            }
            self.pending_publish = None;
        }
        self.revision = state.revision;
        if !same_layout(&state.layout, &self.base) {
            self.base = state.layout.clone();
            // Re-linearise the new base even while dirty, so Discard
            // reverts to the room's CURRENT layout, not the stale one.
            self.base_draft = linearize(&self.base, &self.members);
        }
        // Members hold no draft: a step-down hands over the room's
        // layout, never the unsent edit. A clean host draft tracks the
        // room; a dirty one survives. The first sync always loads —
        // the default draft is not unsent work.
        let fresh = !self.seeded;
        self.seeded = true;
        if !self.editable || !self.dirty() || fresh {
            self.draft = self.base_draft.clone();
            self.reconfirm.clear();
        }
    }

    /// Whether a publish is waiting on the engine's echo (or refusal).
    pub fn publish_pending(&self) -> bool {
        self.pending_publish.is_some()
    }

    /// The engine refused the last publish (`LayoutUpdateRejected`):
    /// restore the pre-publish base — including the synced draft — so
    /// the draft is unsent work again (`dirty`/`Discard` still work).
    pub fn note_publish_rejected(&mut self) {
        if let Some((revision, base, base_draft)) = self.pending_publish.take() {
            self.revision = revision;
            self.base = base;
            self.base_draft = base_draft;
        }
    }

    /// The revision of the room layout last synced in.
    pub fn shown_revision(&self) -> u64 {
        self.revision
    }

    /// The slots, for tests and the picker's "already placed" marker.
    pub fn slots(&self) -> [Option<DeviceId>; SLOT_COUNT] {
        self.draft.slots
    }

    /// Whether the draft has edits the room has not been sent yet.
    pub fn dirty(&self) -> bool {
        self.draft != self.base_draft
    }

    /// Put `choice` into slot `index`. Assigning a device already in
    /// another slot moves it (the old slot clears); `SlotChoice::Empty`
    /// clears the slot. A no-op when the model is read-only or `index`
    /// is out of range.
    pub fn set_slot(&mut self, index: usize, choice: SlotChoice) -> Vec<EditorOutput> {
        if !self.editable || index >= SLOT_COUNT {
            return Vec::new();
        }
        let device = match choice {
            SlotChoice::Empty => None,
            SlotChoice::Device(d) => Some(d),
        };
        if self.draft.slots[index] == device {
            return Vec::new();
        }
        // Dedupe: the device leaves whichever slot it occupied.
        if let Some(d) = device {
            for slot in &mut self.draft.slots {
                if *slot == Some(d) {
                    *slot = None;
                }
            }
        }
        self.draft.slots[index] = device;
        vec![EditorOutput::NeedsRepaint]
    }

    /// Move the device in slot `from` to gap `gap` (0 = before slot 0,
    /// `SLOT_COUNT` = after the last slot): the dragged-card drop
    /// target. Landing on its own gap does nothing — the card snaps
    /// back. A real reorder resets every pair whose device combo
    /// changed: its stored ends drop to the defaults and both ends are
    /// flagged [`Self::reconfirm`], so Sync waits for a fresh pick
    /// instead of silently grabbing an external-monitor edge.
    pub fn move_slot(&mut self, from: usize, gap: usize) -> Vec<EditorOutput> {
        if !self.editable || from >= SLOT_COUNT || gap > SLOT_COUNT {
            return Vec::new();
        }
        let Some(device) = self.draft.slots[from] else {
            return Vec::new();
        };
        let to = if gap > from { gap - 1 } else { gap };
        if to == from {
            return Vec::new();
        }
        let old = self.draft.slots;
        self.draft.slots[from] = None;
        // The remaining entries keep their relative order while the
        // gap between `to - 1` and `to` opens for the moved device.
        for i in (to..from).rev() {
            self.draft.slots[i + 1] = self.draft.slots[i];
        }
        for i in from + 1..=to {
            self.draft.slots[i - 1] = self.draft.slots[i];
        }
        self.draft.slots[to] = Some(device);
        for pair in 0..SLOT_COUNT - 1 {
            let changed =
                (old[pair], old[pair + 1]) != (self.draft.slots[pair], self.draft.slots[pair + 1]);
            if changed {
                self.draft.ends.remove(&pair);
                self.reconfirm.insert((pair, PairEnd::Left));
                self.reconfirm.insert((pair, PairEnd::Right));
            }
        }
        vec![EditorOutput::NeedsRepaint]
    }

    /// Set one end's side. Any side is allowed; a side with no free
    /// outer-edge run surfaces as a warning and blocks Sync rather than
    /// producing an invalid link.
    pub fn set_end_side(&mut self, pair: usize, end: PairEnd, side: Side) -> Vec<EditorOutput> {
        let Some(ends) = self.pair_ends_mut(pair) else {
            return Vec::new();
        };
        match end {
            PairEnd::Left => ends.left.side = side,
            PairEnd::Right => ends.right.side = side,
        }
        self.reconfirm.remove(&(pair, end));
        vec![EditorOutput::NeedsRepaint]
    }

    /// Set one end's monitor (`None` = automatic). The view only offers
    /// monitors the device reports.
    pub fn set_end_monitor(
        &mut self,
        pair: usize,
        end: PairEnd,
        monitor: Option<MonitorId>,
    ) -> Vec<EditorOutput> {
        let Some(ends) = self.pair_ends_mut(pair) else {
            return Vec::new();
        };
        match end {
            PairEnd::Left => ends.left.monitor = monitor,
            PairEnd::Right => ends.right.monitor = monitor,
        }
        self.reconfirm.remove(&(pair, end));
        vec![EditorOutput::NeedsRepaint]
    }

    /// `Sync`: publish the draft as one `ApplyLayout`. Refused when the
    /// model is read-only, the draft is clean, or [`Self::sync_blocked`]
    /// — a warned end never silently produces an invalid link.
    pub fn publish(&mut self) -> Vec<EditorOutput> {
        if !self.editable || !self.dirty() || self.sync_blocked() {
            return Vec::new();
        }
        self.pending_publish = Some((self.revision, self.base.clone(), self.base_draft.clone()));
        let mut layout = self.to_layout();
        layout.revision = self.revision + 1;
        let out = vec![EditorOutput::ApplyLayout {
            base_revision: self.revision,
            layout: layout.clone(),
        }];
        self.revision += 1;
        self.base = layout;
        self.base_draft = self.draft.clone();
        out
    }

    /// `Discard`: drop the unsent work, back to the room layout.
    pub fn discard(&mut self) -> Vec<EditorOutput> {
        if !self.dirty() {
            return Vec::new();
        }
        self.draft = self.base_draft.clone();
        self.reconfirm.clear();
        vec![EditorOutput::NeedsRepaint]
    }

    /// Whether Sync is blocked: an occupied pair has an end that
    /// resolves to no monitor edge, or the draft layout fails
    /// validation (e.g. two ends sharing one edge's outgoing span).
    pub fn sync_blocked(&self) -> bool {
        if self.reconfirm.iter().any(|&(pair, _)| {
            self.draft.slots[pair].is_some() && self.draft.slots[pair + 1].is_some()
        }) {
            return true;
        }
        if self.has_invalid_end() {
            return true;
        }
        !is_valid(&validate(&self.to_layout(), &self.display_map()))
    }

    /// The draft as a [`Layout`]: slot positions left to right and one
    /// [`Direction::Both`] link per adjacent occupied pair. Pairs with
    /// an unresolvable end contribute no link (the view warns and
    /// blocks Sync instead). Link ids reuse the base layout's ids for
    /// the same device pair where possible.
    pub fn to_layout(&self) -> Layout {
        let mut layout = Layout {
            revision: self.base.revision,
            links: Vec::new(),
            positions: BTreeMap::new(),
        };
        for (i, slot) in self.draft.slots.iter().enumerate() {
            if let Some(d) = slot {
                layout.positions.insert(
                    *d,
                    DiagramPoint {
                        x: i as f32 * SLOT_X_STEP,
                        y: 0.0,
                    },
                );
            }
        }
        // Reuse the base layout's link ids for the same device pair so
        // a republish keeps link identity stable.
        let mut pair_ids: BTreeMap<(DeviceId, DeviceId), LinkId> = BTreeMap::new();
        for link in &self.base.links {
            pair_ids
                .entry(pair_key(link.a.device, link.b.device))
                .or_insert(link.id);
        }
        let mut next_id = self.base.next_link_id().0;
        for pair in 0..SLOT_COUNT - 1 {
            let (Some(a_dev), Some(b_dev)) = (self.draft.slots[pair], self.draft.slots[pair + 1])
            else {
                continue;
            };
            let ends = self.pair_ends(pair, a_dev, b_dev);
            let (Some(a), Some(b)) = (
                self.resolve_end(a_dev, &ends.left),
                self.resolve_end(b_dev, &ends.right),
            ) else {
                continue;
            };
            let id = pair_ids.remove(&pair_key(a_dev, b_dev)).unwrap_or_else(|| {
                let id = LinkId(next_id);
                next_id = next_id.saturating_add(1);
                id
            });
            layout.links.push(Link {
                id,
                a,
                b,
                direction: Direction::Both,
            });
        }
        layout
    }

    /// Read-only render data for the view.
    pub fn view(&self) -> LinearView {
        let displays = self.display_map();
        let layout = self.to_layout();
        let issues = validate(&layout, &displays);
        let mut connectors = Vec::with_capacity(SLOT_COUNT - 1);
        for pair in 0..SLOT_COUNT - 1 {
            let (a_dev, b_dev) = (self.draft.slots[pair], self.draft.slots[pair + 1]);
            let ends = match (a_dev, b_dev) {
                (Some(a), Some(b)) => {
                    let ends = self.pair_ends(pair, a, b);
                    let (mut left, mut right) =
                        (self.end_view(a, &ends.left), self.end_view(b, &ends.right));
                    left.needs_pick = self.reconfirm.contains(&(pair, PairEnd::Left));
                    right.needs_pick = self.reconfirm.contains(&(pair, PairEnd::Right));
                    Some((left, right))
                }
                _ => None,
            };
            connectors.push(ConnectorView {
                pair,
                active: a_dev.is_some() && b_dev.is_some(),
                ends,
            });
        }
        LinearView {
            editable: self.editable,
            unsynced: self.dirty(),
            sync_blocked: self.sync_blocked(),
            slots: self
                .draft
                .slots
                .iter()
                .enumerate()
                .map(|(index, &slot)| {
                    let member = slot.and_then(|d| self.member(d));
                    SlotView {
                        index,
                        device: slot,
                        name: member.map(|m| display_name(&m.name, DEFAULT_DEVICE_NAME)),
                        online: member.is_some_and(|m| m.online),
                        is_self: slot == Some(self.this_device),
                        is_host: slot == Some(self.host_device),
                    }
                })
                .collect(),
            connectors,
            devices: self
                .members
                .iter()
                .map(|m| DeviceRow {
                    device: m.device,
                    name: display_name(&m.name, DEFAULT_DEVICE_NAME),
                    online: m.online,
                    is_self: m.device == self.this_device,
                    is_host: m.device == self.host_device,
                })
                .collect(),
            issues,
            empty_hint: match self.members.len() {
                0 => Some(HINT_NO_ROOM.to_owned()),
                1 => Some(HINT_ONE_DEVICE.to_owned()),
                _ if self.draft.slots.iter().all(Option::is_none) => Some(HINT_EMPTY.to_owned()),
                _ => None,
            },
        }
    }

    /// The member record for `device`, if it is in the room.
    fn member(&self, device: DeviceId) -> Option<&EditorMember> {
        self.members.iter().find(|m| m.device == device)
    }

    /// The ends configured for pair `(pair, pair + 1)`, or the defaults
    /// when nothing was stored for exactly this device pair.
    fn pair_ends(&self, pair: usize, a_dev: DeviceId, b_dev: DeviceId) -> PairEnds {
        match self.draft.ends.get(&pair) {
            Some(ends) if ends.left_device == a_dev && ends.right_device == b_dev => ends.clone(),
            _ => PairEnds::new(a_dev, b_dev),
        }
    }

    /// The stored ends for pair `(pair, pair + 1)`, created (and
    /// re-stamped) when the pair is occupied and the model is editable.
    /// `None` read-only, out of range or on a gap.
    fn pair_ends_mut(&mut self, pair: usize) -> Option<&mut PairEnds> {
        if !self.editable || pair >= SLOT_COUNT - 1 {
            return None;
        }
        let (Some(a), Some(b)) = (self.draft.slots[pair], self.draft.slots[pair + 1]) else {
            return None;
        };
        let ends = self
            .draft
            .ends
            .entry(pair)
            .or_insert_with(|| PairEnds::new(a, b));
        // An entry stamped for a different device pair belongs to it:
        // the ends the user sees are defaults for (a, b), so writes
        // must not land on the stale record.
        if ends.left_device != a || ends.right_device != b {
            *ends = PairEnds::new(a, b);
        }
        Some(ends)
    }

    /// One end's resolved [`EdgeRef`]: the configured or auto-chosen
    /// monitor plus the widest free outer-edge run on the configured
    /// side, mapped to a [`Span`]. `None` when the device is gone or no
    /// monitor has a free run on that side — the warning state.
    fn resolve_end(&self, device: DeviceId, choice: &EndChoice) -> Option<EdgeRef> {
        let member = self.member(device)?;
        let segments = outer_edges(device, &member.monitors);
        // Candidate monitor ids: the choice if given, else primary
        // first, then the rest in reported order.
        let mut order: Vec<&MonitorId> = Vec::new();
        match &choice.monitor {
            Some(id) => order.push(id),
            None => {
                order.extend(member.monitors.iter().filter(|m| m.primary).map(|m| &m.id));
                order.extend(member.monitors.iter().filter(|m| !m.primary).map(|m| &m.id));
            }
        }
        for monitor in order {
            // The monitor must exist and have a valid rect.
            let Some(mon) = member
                .monitors
                .iter()
                .find(|m| &m.id == monitor && m.rect.is_valid())
            else {
                continue;
            };
            let edge_len = match choice.side {
                Side::Left | Side::Right => mon.rect.height(),
                Side::Top | Side::Bottom => mon.rect.width(),
            };
            // The widest free run on this side wins (ties: first).
            let run = segments
                .iter()
                .filter(|s| &s.monitor == monitor && s.side == choice.side)
                .max_by_key(|s| s.end - s.start);
            let Some(run) = run else { continue };
            let span = px_to_span(
                i64::from(run.start),
                i64::from(run.end),
                i64::from(edge_len),
            )?;
            return Some(EdgeRef {
                device,
                monitor: monitor.clone(),
                side: choice.side,
                span,
            });
        }
        None
    }

    /// An [`EndView`] for `device`'s end.
    fn end_view(&self, device: DeviceId, choice: &EndChoice) -> EndView {
        let resolved = self.resolve_end(device, choice);
        let member = self.member(device);
        let monitors: Vec<(MonitorId, String)> = match member {
            Some(m) if m.monitors.len() > 1 => m
                .monitors
                .iter()
                .enumerate()
                .map(|(i, mon)| {
                    let label = if mon.primary {
                        format!("Monitor {} (primary)", i + 1)
                    } else {
                        format!("Monitor {}", i + 1)
                    };
                    (mon.id.clone(), label)
                })
                .collect(),
            _ => Vec::new(),
        };
        let warning = if resolved.is_none() {
            match member {
                None => Some("device is no longer in the room".to_owned()),
                Some(m) if m.monitors.is_empty() => Some("device reports no monitors".to_owned()),
                _ => Some(WARN_COVERED_SIDE.to_owned()),
            }
        } else {
            None
        };
        EndView {
            side: choice.side,
            monitor_choice: choice.monitor.clone(),
            resolved_monitor: resolved.map(|e| e.monitor),
            monitors,
            warning,
            needs_pick: false,
        }
    }

    /// Whether any occupied pair has an end that resolves to nothing.
    fn has_invalid_end(&self) -> bool {
        for pair in 0..SLOT_COUNT - 1 {
            let (Some(a_dev), Some(b_dev)) = (self.draft.slots[pair], self.draft.slots[pair + 1])
            else {
                continue;
            };
            let ends = self.pair_ends(pair, a_dev, b_dev);
            if self.resolve_end(a_dev, &ends.left).is_none()
                || self.resolve_end(b_dev, &ends.right).is_none()
            {
                return true;
            }
        }
        false
    }

    /// The room's monitors as a [`DisplayMap`] for `yoink_layout` helpers.
    fn display_map(&self) -> DisplayMap {
        let mut map = DisplayMap::new();
        for m in &self.members {
            map.set(m.device, m.monitors.clone());
        }
        map
    }
}

/// The unordered key of a device pair, for link-id reuse.
fn pair_key(a: DeviceId, b: DeviceId) -> (DeviceId, DeviceId) {
    (a.min(b), a.max(b))
}

/// Linearise `layout` for `members`: placed members order into slots by
/// `positions.x` (ties by `DeviceId`), and each link maps onto its
/// ends' slot pair when they sit adjacent. Links the row cannot
/// represent — non-adjacent ends or an unplaced device — drop out of
/// the draft; a Sync replaces them. Ends load as explicit monitor
/// choices so they round-trip unchanged.
fn linearize(layout: &Layout, members: &[EditorMember]) -> LinearDraft {
    let mut placed: Vec<DeviceId> = members
        .iter()
        .filter(|m| layout.positions.contains_key(&m.device))
        .map(|m| m.device)
        .collect();
    placed.sort_by(|a, b| {
        let pa = layout.positions[a];
        let pb = layout.positions[b];
        pa.x.total_cmp(&pb.x).then_with(|| a.cmp(b))
    });
    let mut draft = LinearDraft::default();
    for (i, d) in placed.into_iter().take(SLOT_COUNT).enumerate() {
        draft.slots[i] = Some(d);
    }
    let slot_of = |d: DeviceId| draft.slots.iter().position(|s| *s == Some(d));
    for link in &layout.links {
        let (Some(ia), Some(ib)) = (slot_of(link.a.device), slot_of(link.b.device)) else {
            continue;
        };
        let (lo, hi) = (ia.min(ib), ia.max(ib));
        if hi - lo != 1 {
            continue;
        }
        // The left end of the pair is whichever end sits in the lower
        // slot.
        let (end_lo, end_hi) = if ia < ib {
            (&link.a, &link.b)
        } else {
            (&link.b, &link.a)
        };
        draft.ends.insert(
            lo,
            PairEnds {
                left_device: end_lo.device,
                right_device: end_hi.device,
                left: EndChoice {
                    side: end_lo.side,
                    monitor: Some(end_lo.monitor.clone()),
                },
                right: EndChoice {
                    side: end_hi.side,
                    monitor: Some(end_hi.monitor.clone()),
                },
            },
        );
    }
    draft
}

/// Whether two layouts carry the same links and positions, regardless
/// of their revision stamps.
fn same_layout(a: &Layout, b: &Layout) -> bool {
    a.links == b.links && a.positions == b.positions
}

/// Converts the pixel range `[start, end)` along an edge of `edge_len`
/// pixels into a [`Span`], rounding inward (start up, end down) so the
/// span's own pixel range stays inside the run. `None` when the range
/// cannot be represented. Mirrors the helper of the same name in
/// `editor_vm` and `yoink_layout::suggest`.
fn px_to_span(start: i64, end: i64, edge_len: i64) -> Option<Span> {
    const MAX: i64 = u16::MAX as i64;
    if edge_len <= 0 || start >= end {
        return None;
    }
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use yoink_layout::{Monitor, PxRect};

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

    fn primary_monitor(id: &str, left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
        Monitor {
            primary: true,
            ..monitor(id, left, top, right, bottom)
        }
    }

    fn member(id: u8, name: &str, monitors: Vec<Monitor>) -> EditorMember {
        EditorMember {
            device: device(id),
            name: name.to_string(),
            online: true,
            monitors,
        }
    }

    /// A state in which device 1 hosts and this app is the host.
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

    /// A layout placing `devices` left to right with no links.
    fn layout_placing(revision: u64, devices: &[u8]) -> Layout {
        Layout {
            revision,
            links: Vec::new(),
            positions: devices
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    (
                        device(*d),
                        DiagramPoint {
                            x: i as f32 * SLOT_X_STEP,
                            y: 0.0,
                        },
                    )
                })
                .collect(),
        }
    }

    fn one_monitor_members(ids: &[u8]) -> Vec<EditorMember> {
        ids.iter()
            .map(|&d| member(d, &format!("PC {d}"), vec![monitor("m1", 0, 0, 1000, 800)]))
            .collect()
    }

    /// A host editor over the given members and layout.
    fn editor_with(revision: u64, layout: Layout, members: Vec<EditorMember>) -> LinearEditor {
        let mut ed = LinearEditor::new();
        ed.sync(&state(revision, layout, members));
        ed
    }

    fn link_ends(layout: &Layout, a: u8, b: u8) -> (&EdgeRef, &EdgeRef) {
        let link = layout
            .links
            .iter()
            .find(|l| {
                (l.a.device == device(a) && l.b.device == device(b))
                    || (l.a.device == device(b) && l.b.device == device(a))
            })
            .unwrap_or_else(|| panic!("no link {a}-{b}"));
        (&link.a, &link.b)
    }

    #[test]
    fn slots_place_and_dedupe() {
        let mut ed = editor_with(0, Layout::default(), one_monitor_members(&[1, 2]));
        ed.set_slot(0, SlotChoice::Device(device(2)));
        ed.set_slot(2, SlotChoice::Device(device(1)));
        // Moving b (device 2) from slot 0 to slot 3 leaves only slot 3.
        ed.set_slot(3, SlotChoice::Device(device(2)));
        assert_eq!(
            ed.slots(),
            [None, None, Some(device(1)), Some(device(2)), None]
        );
        // And the device is reported once in the layout positions.
        let layout = ed.to_layout();
        assert_eq!(layout.positions.len(), 2);
        assert_eq!(layout.links.len(), 1);
        // The link joins the adjacent pair 1-2.
        let (a, b) = link_ends(&layout, 1, 2);
        assert_eq!(a.side, Side::Right);
        assert_eq!(b.side, Side::Left);
        // Clearing a slot empties it.
        ed.set_slot(3, SlotChoice::Empty);
        assert_eq!(ed.slots(), [None, None, Some(device(1)), None, None]);
        assert!(ed.to_layout().links.is_empty());
    }

    #[test]
    fn consecutive_pairs_only() {
        let mut ed = editor_with(0, Layout::default(), one_monitor_members(&[1, 2, 3]));
        for (i, d) in [1, 2, 3].iter().enumerate() {
            ed.set_slot(i, SlotChoice::Device(device(*d)));
        }
        let layout = ed.to_layout();
        assert_eq!(layout.links.len(), 2);
        link_ends(&layout, 1, 2);
        link_ends(&layout, 2, 3);

        // A gap breaks the chain: [1, _, 3] produces no link.
        ed.set_slot(1, SlotChoice::Empty);
        assert!(ed.to_layout().links.is_empty());
        // Moving 1 to slot 4 leaves [_, _, 3, 1]: only 3-1 links.
        ed.set_slot(3, SlotChoice::Device(device(3)));
        ed.set_slot(4, SlotChoice::Device(device(1)));
        let layout = ed.to_layout();
        assert_eq!(layout.links.len(), 1);
        link_ends(&layout, 3, 1);
    }

    #[test]
    fn non_opposite_ends_and_monitors_roundtrip() {
        // Device 2 has two monitors; the link uses 1's right edge and
        // 2's second monitor's top edge.
        let members = vec![
            member(1, "A", vec![monitor("m1", 0, 0, 1000, 800)]),
            member(
                2,
                "B",
                vec![
                    monitor("m1", 0, 0, 1000, 800),
                    monitor("m2", 0, 900, 1000, 1700),
                ],
            ),
        ];
        let mut ed = editor_with(0, Layout::default(), members);
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));
        ed.set_end_side(0, PairEnd::Right, Side::Top);
        ed.set_end_monitor(0, PairEnd::Right, Some(MonitorId("m2".to_string())));

        let layout = ed.to_layout();
        let (a, b) = link_ends(&layout, 1, 2);
        assert_eq!(a.side, Side::Right);
        assert_eq!(a.monitor, MonitorId("m1".to_string()));
        assert_eq!(b.side, Side::Top);
        assert_eq!(b.monitor, MonitorId("m2".to_string()));

        // from_layout (a fresh sync of the emitted layout) reproduces
        // the same ends.
        let ed2 = editor_with(4, layout.clone(), ed_members(&ed));
        let view = ed2.view();
        let (left, right) = view.connectors[0].ends.clone().unwrap();
        assert_eq!(left.side, Side::Right);
        assert_eq!(right.side, Side::Top);
        assert_eq!(right.monitor_choice, Some(MonitorId("m2".to_string())));
        // And re-emitting yields an identical layout.
        assert!(same_layout(&ed2.to_layout(), &layout));
        assert!(!ed2.dirty());
    }

    /// The members the editor last synced (test shorthand).
    fn ed_members(ed: &LinearEditor) -> Vec<EditorMember> {
        ed.members.clone()
    }

    #[test]
    fn covered_side_warns_free_side_does_not() {
        // Device 2's right edge is fully covered by a second monitor.
        let members = vec![
            member(1, "A", vec![monitor("m1", 0, 0, 1000, 800)]),
            member(
                2,
                "B",
                vec![
                    monitor("m1", 0, 0, 1000, 800),
                    monitor("m2", 1000, 0, 2000, 800),
                ],
            ),
        ];
        let mut ed = editor_with(0, Layout::default(), members);
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));

        // Default: 1 exits Right, 2 enters Left — both free.
        let view = ed.view();
        let (left, right) = view.connectors[0].ends.clone().unwrap();
        assert!(left.warning.is_none());
        assert!(right.warning.is_none());
        assert!(!view.sync_blocked);

        // Pointing the right end at m1's Right edge warns (m2 covers it
        // entirely) and blocks Sync; the link is dropped from the draft.
        ed.set_end_side(0, PairEnd::Right, Side::Right);
        ed.set_end_monitor(0, PairEnd::Right, Some(MonitorId("m1".to_string())));
        let view = ed.view();
        let (left, right) = view.connectors[0].ends.clone().unwrap();
        assert!(left.warning.is_none());
        assert_eq!(right.warning.as_deref(), Some(WARN_COVERED_SIDE));
        assert!(view.sync_blocked);
        assert!(ed.to_layout().links.is_empty());
        assert!(ed.publish().is_empty());

        // Back to automatic: m2's right edge is free, so it resolves.
        ed.set_end_monitor(0, PairEnd::Right, None);
        let view = ed.view();
        let (_, right) = view.connectors[0].ends.clone().unwrap();
        assert!(right.warning.is_none());
        assert_eq!(right.resolved_monitor, Some(MonitorId("m2".to_string())));
        assert!(!view.sync_blocked);
    }

    #[test]
    fn auto_monitor_prefers_primary_then_falls_back() {
        // Primary's right edge is covered by a second monitor flush
        // against it; the secondary monitor's right edge is free, so
        // auto picks the secondary.
        let members = vec![
            member(1, "A", vec![monitor("m1", 0, 0, 1000, 800)]),
            member(
                2,
                "B",
                vec![
                    primary_monitor("m1", 0, 0, 1000, 800),
                    monitor("m2", 1000, 0, 2000, 800),
                ],
            ),
        ];
        let mut ed = editor_with(0, Layout::default(), members);
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));

        // Auto Right end on device 2: m1's right is covered by m2's
        // left edge; m2's right is free -> resolves to m2.
        ed.set_end_side(0, PairEnd::Right, Side::Right);
        let view = ed.view();
        let (_, right) = view.connectors[0].ends.clone().unwrap();
        assert!(right.warning.is_none());
        assert_eq!(right.resolved_monitor, Some(MonitorId("m2".to_string())));

        // An explicit choice of the covered monitor warns instead.
        ed.set_end_monitor(0, PairEnd::Right, Some(MonitorId("m1".to_string())));
        let view = ed.view();
        let (_, right) = view.connectors[0].ends.clone().unwrap();
        assert_eq!(right.warning.as_deref(), Some(WARN_COVERED_SIDE));
    }

    #[test]
    fn publish_emits_replace_layout_with_slots_and_links() {
        let mut ed = editor_with(7, Layout::default(), one_monitor_members(&[1, 2]));
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));
        assert!(ed.dirty());
        let outputs = ed.publish();
        let [
            EditorOutput::ApplyLayout {
                base_revision,
                layout,
            },
        ] = outputs.as_slice()
        else {
            panic!("expected one ApplyLayout, got {outputs:?}");
        };
        assert_eq!(*base_revision, 7);
        assert_eq!(layout.revision, 8);
        assert_eq!(layout.links.len(), 1);
        assert_eq!(
            layout.positions[&device(1)],
            DiagramPoint { x: 0.0, y: 0.0 }
        );
        assert_eq!(layout.positions[&device(2)].x, SLOT_X_STEP);
        // After publishing the draft is clean; the pending flag tracks
        // the engine's echo.
        assert!(!ed.dirty());
        assert!(ed.publish_pending());
    }

    #[test]
    fn discard_reverts_and_external_sync_keeps_draft() {
        let base = layout_placing(3, &[1, 2]);
        let mut ed = editor_with(3, base.clone(), one_monitor_members(&[1, 2]));
        assert!(!ed.dirty()); // the base loaded straight into slots
        ed.set_slot(0, SlotChoice::Empty);
        ed.set_slot(4, SlotChoice::Device(device(1)));
        assert!(ed.dirty());
        ed.discard();
        assert!(!ed.dirty());
        assert_eq!(ed.slots()[0], Some(device(1)));
        // An external layout change while dirty keeps the draft.
        ed.set_slot(0, SlotChoice::Empty);
        let newer = layout_placing(4, &[2, 1]);
        ed.sync(&state(4, newer, one_monitor_members(&[1, 2])));
        assert!(ed.dirty());
        assert_eq!(ed.slots()[0], None);
        // A clean draft tracks the new room layout: device 2 first by x.
        ed.discard();
        assert_eq!(ed.slots()[0], Some(device(2)));
        assert_eq!(ed.slots()[1], Some(device(1)));
    }

    #[test]
    fn from_layout_maps_nonlinear_layout_sanely() {
        // Positions 2,1,3 (by x) and a link between 1 and 3 — adjacent
        // slots 1 and 2 hold them, so the link is configured.
        let members = one_monitor_members(&[1, 2, 3]);
        let mut positions = BTreeMap::new();
        positions.insert(device(1), DiagramPoint { x: 50.0, y: 0.0 });
        positions.insert(device(2), DiagramPoint { x: 10.0, y: 5.0 });
        positions.insert(device(3), DiagramPoint { x: 90.0, y: -5.0 });
        let base = Layout {
            revision: 2,
            links: vec![Link {
                id: LinkId(9),
                a: EdgeRef {
                    device: device(3),
                    monitor: MonitorId("m1".to_string()),
                    side: Side::Top,
                    span: Span::FULL,
                },
                b: EdgeRef {
                    device: device(1),
                    monitor: MonitorId("m1".to_string()),
                    side: Side::Bottom,
                    span: Span::FULL,
                },
                direction: Direction::Both,
            }],
            positions,
        };
        let ed = editor_with(2, base, members);
        // Order by x: 2 (10), 1 (50), 3 (90).
        assert_eq!(
            ed.slots(),
            [
                Some(device(2)),
                Some(device(1)),
                Some(device(3)),
                None,
                None
            ]
        );
        let view = ed.view();
        let (_, right) = view.connectors[1].ends.clone().unwrap();
        // The 1-3 link lands on the adjacent slot pair (1,2).
        assert_eq!(right.side, Side::Top);
        assert_eq!(right.monitor_choice, Some(MonitorId("m1".to_string())));
        // Republishing keeps the link's id.
        let layout = ed.to_layout();
        let link = layout
            .links
            .iter()
            .find(|l| {
                [l.a.device, l.b.device].contains(&device(1))
                    && [l.a.device, l.b.device].contains(&device(3))
            })
            .unwrap();
        assert_eq!(link.id, LinkId(9));
        assert!(!ed.dirty());
    }

    #[test]
    fn read_only_model_refuses_edits() {
        let mut state = state(0, Layout::default(), one_monitor_members(&[1, 2]));
        state.editable = false;
        let mut ed = LinearEditor::new();
        ed.sync(&state);
        assert!(ed.set_slot(0, SlotChoice::Device(device(1))).is_empty());
        assert!(ed.publish().is_empty());
    }

    #[test]
    fn rejected_publish_keeps_the_draft_dirty() {
        let mut ed = editor_with(7, Layout::default(), one_monitor_members(&[1, 2]));
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));
        ed.publish();
        assert!(!ed.dirty());
        // The engine refused: the unsent work is unsent again.
        ed.note_publish_rejected();
        assert!(!ed.publish_pending());
        assert!(ed.dirty());
        // Discard then reverts to the (empty) room layout, not the
        // rejected draft.
        ed.discard();
        assert!(!ed.dirty());
        assert!(ed.slots().iter().all(|s| s.is_none()));
    }

    #[test]
    fn end_writes_survive_a_slot_swap() {
        let mut ed = editor_with(0, Layout::default(), one_monitor_members(&[1, 2, 3]));
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));
        // Configure ends for pair (1, 2), then swap slot 1: the pair is
        // now (1, 3) and a write must land on that pair's fresh ends.
        ed.set_end_side(0, PairEnd::Left, Side::Top);
        ed.set_slot(1, SlotChoice::Device(device(3)));
        ed.set_end_side(0, PairEnd::Right, Side::Bottom);
        let view = ed.view();
        let (left, right) = view.connectors[0].ends.clone().unwrap();
        assert_eq!(left.side, Side::Right); // fresh default, not Top
        assert_eq!(right.side, Side::Bottom);
        let layout = ed.to_layout();
        let (a, b) = link_ends(&layout, 1, 3);
        assert_eq!(a.side, Side::Right);
        assert_eq!(b.side, Side::Bottom);
    }

    #[test]
    fn drag_reorder_moves_and_flags_ends() {
        let mut ed = editor_with(0, Layout::default(), one_monitor_members(&[1, 2, 3, 4]));
        for (i, d) in [1, 2, 3, 4].iter().enumerate() {
            ed.set_slot(i, SlotChoice::Device(device(*d)));
        }
        ed.set_end_side(0, PairEnd::Left, Side::Top);
        ed.set_end_side(0, PairEnd::Right, Side::Bottom);
        assert!(!ed.sync_blocked());

        // Drop slot 0's card after slot 1 (gap 2): [2, 1, 3, 4, _].
        ed.move_slot(0, 2);
        assert_eq!(
            ed.slots(),
            [
                Some(device(2)),
                Some(device(1)),
                Some(device(3)),
                Some(device(4)),
                None,
            ]
        );
        let view = ed.view();
        // Pairs 0 and 1 re-paired: ends reset to defaults and flagged.
        let (left0, right0) = view.connectors[0].ends.clone().unwrap();
        assert_eq!(left0.side, Side::Right);
        assert_eq!(right0.side, Side::Left);
        assert!(left0.needs_pick);
        assert!(right0.needs_pick);
        let (left1, _right1) = view.connectors[1].ends.clone().unwrap();
        assert!(left1.needs_pick);
        // Pair 2 is still (3, 4): untouched.
        let (left2, right2) = view.connectors[2].ends.clone().unwrap();
        assert!(!left2.needs_pick);
        assert!(!right2.needs_pick);
        assert!(ed.sync_blocked());

        // Re-picking an end clears only that end's flag.
        ed.set_end_side(0, PairEnd::Left, Side::Right);
        let view = ed.view();
        assert!(!view.connectors[0].ends.clone().unwrap().0.needs_pick);
        assert!(view.connectors[0].ends.clone().unwrap().1.needs_pick);
        assert!(ed.sync_blocked());
        ed.set_end_side(0, PairEnd::Right, Side::Left);
        ed.set_end_side(1, PairEnd::Left, Side::Right);
        ed.set_end_side(1, PairEnd::Right, Side::Left);
        assert!(!ed.sync_blocked());
        // The reorder's links land in the emitted layout.
        let layout = ed.to_layout();
        assert_eq!(layout.links.len(), 3);
        link_ends(&layout, 2, 1);
        link_ends(&layout, 1, 3);
    }

    #[test]
    fn drag_back_to_same_gap_is_a_noop() {
        let mut ed = editor_with(0, Layout::default(), one_monitor_members(&[1, 2]));
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));
        let before = ed.slots();
        // Gap on the card's own left or right edge: no reorder.
        ed.move_slot(0, 0);
        ed.move_slot(0, 1);
        assert_eq!(ed.slots(), before);
        assert!(!ed.sync_blocked());
        // An empty slot can't be dragged; read-only can't either.
        ed.move_slot(3, 4);
        assert_eq!(ed.slots(), before);
    }

    #[test]
    fn discard_clears_reorder_flags() {
        let mut ed = editor_with(0, Layout::default(), one_monitor_members(&[1, 2]));
        ed.set_slot(0, SlotChoice::Device(device(1)));
        ed.set_slot(1, SlotChoice::Device(device(2)));
        ed.move_slot(0, 2);
        assert!(ed.sync_blocked());
        ed.discard();
        assert!(!ed.sync_blocked());
        assert!(!ed.dirty());
    }
}
