//! The screen layout editor's model: up to five PCs in a row, each slot
//! holding one room device or nothing. Neighbours are linked (a gap
//! breaks the chain); each end of a link sits on one side of one of the
//! device's monitors. Pure state, no GPUI dependency — the view renders
//! [`LinearView`] and feeds [`LinearEditor`] methods.
//!
//! The host's edits stay local until `publish` emits one
//! `EditorOutput::ApplyLayout` (the view's `Command::ReplaceLayout`);
//! `discard` reverts to the room's layout. Members see the same row
//! read-only.
//!
//! Every new pair starts with the defaults: out through the left PC's
//! right side, in through the right PC's left side. Nothing has to be
//! confirmed. Saving is refused only when an end cannot work: another
//! monitor of the same PC sits on that side, so the cursor would move
//! onto that monitor instead of leaving.

use std::collections::BTreeMap;

use yoink_layout::crossing::outer_edges;
use yoink_layout::{
    DeviceId, DiagramPoint, Direction, EdgeRef, Layout, Link, LinkId, Monitor, MonitorId, Side,
    Span,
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

/// Which end of an adjacent slot pair a change targets: the device in
/// the left slot or the one in the right slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PairEnd {
    /// The end on the left slot's device (the link's `a` end).
    Left,
    /// The end on the right slot's device (the link's `b` end).
    Right,
}

/// One link end as configured.
#[derive(Debug, Clone, PartialEq)]
struct EndChoice {
    /// Which edge the cursor crosses.
    side: Side,
    /// Explicit monitor, or `None` for the device's main one.
    monitor: Option<MonitorId>,
}

/// Both ends of the link between two neighbours.
#[derive(Debug, Clone, PartialEq)]
struct PairEnds {
    left: EndChoice,
    right: EndChoice,
}

impl Default for PairEnds {
    fn default() -> Self {
        let end = |side| EndChoice {
            side,
            monitor: None,
        };
        Self {
            left: end(Side::Right),
            right: end(Side::Left),
        }
    }
}

/// The editable state.
#[derive(Debug, Clone, Default)]
struct LinearDraft {
    /// The device each slot holds (`None` = empty).
    slots: [Option<DeviceId>; SLOT_COUNT],
    /// Ends that were configured, by (left, right) device: they belong
    /// to that pair and stay with it wherever the row moves it.
    ends: BTreeMap<(DeviceId, DeviceId), PairEnds>,
}

impl LinearDraft {
    /// The linked neighbours, left to right, with their ends.
    fn pairs(&self) -> Vec<(usize, DeviceId, DeviceId, PairEnds)> {
        (0..SLOT_COUNT - 1)
            .filter_map(|i| Some((i, self.slots[i]?, self.slots[i + 1]?)))
            .map(|(i, a, b)| {
                let ends = self.ends.get(&(a, b)).cloned().unwrap_or_default();
                (i, a, b, ends)
            })
            .collect()
    }
}

/// Ends remembered for pairs that are not neighbours make no difference.
impl PartialEq for LinearDraft {
    fn eq(&self, other: &Self) -> bool {
        self.slots == other.slots && self.pairs() == other.pairs()
    }
}

/// The picker's choices for a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotChoice {
    /// The slot stays empty.
    Empty,
    /// This device goes into the slot (moving it off any other slot).
    Device(DeviceId),
}

/// What the Save button does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveState {
    /// The room already has this arrangement.
    UpToDate,
    /// Saving applies it.
    Ready,
    /// It cannot work: why, for the snackbar a press shows.
    Blocked(String),
}

/// Read-only render data for the linear editor.
#[derive(Debug, Clone, PartialEq)]
pub struct LinearView {
    /// This device may edit (it hosts the room).
    pub editable: bool,
    /// The draft holds edits that `discard` would drop.
    pub edited: bool,
    /// What the Save button does.
    pub save: SaveState,
    /// The five slots, left to right.
    pub slots: Vec<SlotView>,
    /// The links between neighbours, left to right.
    pub pairs: Vec<PairView>,
    /// Every room device, for the slot picker.
    pub devices: Vec<DeviceRow>,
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
    /// Display name (`None` when empty).
    pub name: Option<String>,
    /// Whether the host currently reaches the device.
    pub online: bool,
    /// This node is the PC the app runs on.
    pub is_self: bool,
    /// This device hosts the room.
    pub is_host: bool,
    /// The device's monitors as they stand next to each other.
    pub monitors: Vec<MonitorView>,
    /// How large all of them are together, in pixels at 100 %.
    pub size: (f32, f32),
}

/// One monitor inside a slot, for drawing it to scale. Coordinates are
/// fractions of the box around all of the device's monitors.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorView {
    /// Its number in the monitor picker.
    pub number: usize,
    /// It is the main monitor.
    pub primary: bool,
    /// Left edge, 0 to 1.
    pub x: f32,
    /// Top edge, 0 to 1.
    pub y: f32,
    /// Width, 0 to 1.
    pub w: f32,
    /// Height, 0 to 1.
    pub h: f32,
    /// The whole box's size in pixels, for its aspect ratio.
    pub box_px: (i32, i32),
    /// The sides a link uses, and whether it can.
    pub used: Vec<(Side, bool)>,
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

/// The link between slots `pair` and `pair + 1`, both occupied.
#[derive(Debug, Clone, PartialEq)]
pub struct PairView {
    /// The pair's left slot index.
    pub pair: usize,
    /// The left slot's end.
    pub left: EndView,
    /// The right slot's end.
    pub right: EndView,
    /// The room has exactly this link: the cursor can cross here now.
    pub active: bool,
    /// The way of the cursor in words.
    pub about: String,
}

/// One link end for painting.
#[derive(Debug, Clone, PartialEq)]
pub struct EndView {
    /// The device's display name.
    pub name: String,
    /// The side the end uses.
    pub side: Side,
    /// The monitor the end is on, if the device has any.
    pub monitor: Option<MonitorId>,
    /// Monitor picker rows `(id, label)`, non-empty only when the
    /// device reports more than one monitor.
    pub monitors: Vec<(MonitorId, String)>,
    /// Why this end cannot be used (`None` = usable).
    pub warning: Option<String>,
}

/// Why a link end cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndProblem {
    /// The device reports no monitors.
    NoMonitors,
    /// The chosen monitor is not connected any more.
    MonitorGone,
    /// Another monitor of the device sits on that side: the cursor moves
    /// onto it instead of leaving. `of_main`: it does so to the device's
    /// main monitor.
    Covered { of_main: bool },
    /// The device's other link already uses that side.
    Taken,
}

impl EndProblem {
    /// The short form shown at the end itself.
    fn short(self) -> &'static str {
        match self {
            Self::NoMonitors => "This PC reports no monitors",
            Self::MonitorGone => "That monitor is not connected",
            Self::Covered { of_main: true } => "An external monitor is connected to this edge",
            Self::Covered { of_main: false } => "Another monitor is connected to this edge",
            Self::Taken => "This edge already leads to another PC",
        }
    }

    /// The snackbar's sentence: which PC, which way, why and what to do.
    fn explain(self, name: &str, end: PairEnd, side: Side) -> String {
        let place = match side {
            Side::Left => "left",
            Side::Right => "right",
            Side::Top => "top",
            Side::Bottom => "bottom",
        };
        let way = match end {
            PairEnd::Left => format!("The cursor can't leave {name} on the {place}"),
            PairEnd::Right => format!("The cursor can't enter {name} from the {place}"),
        };
        let (why, fix) = match self {
            Self::NoMonitors => ("that PC reports no monitors", "Check that it is online."),
            Self::MonitorGone => (
                "the chosen monitor is not connected",
                "Choose another monitor.",
            ),
            Self::Covered { of_main: true } => (
                "an external monitor is connected to that edge",
                "Choose another side, or the external monitor itself.",
            ),
            Self::Covered { of_main: false } => (
                "another of its monitors is connected to that edge",
                "Choose another side, or that monitor itself.",
            ),
            Self::Taken => (
                "that edge already leads to another PC",
                "Choose another side.",
            ),
        };
        format!("{way}: {why}. {fix}")
    }
}

/// The linear editor's mutable state: the layout last synced from the
/// engine, its linearisation and the working draft.
#[derive(Debug, Default)]
pub struct LinearEditor {
    editable: bool,
    /// `None` until the first sync.
    this_device: Option<DeviceId>,
    host_device: Option<DeviceId>,
    /// The engine's revision for `base`; bumped optimistically after
    /// each emitted `ApplyLayout` so consecutive publishes chain.
    revision: u64,
    /// The layout last synced from the engine (or optimistically
    /// committed).
    base: Layout,
    /// The working draft the view renders.
    draft: LinearDraft,
    /// `base` linearised; `draft != base_draft` means edits.
    base_draft: LinearDraft,
    /// While a publish is in flight: the (revision, layout) the draft
    /// was built on, so a pre-commit snapshot is not mistaken for an
    /// external change and an engine refusal can restore the base.
    pending_publish: Option<(u64, Layout, LinearDraft)>,
    members: Vec<EditorMember>,
}

impl LinearEditor {
    /// An empty, read-only model.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adopt the latest engine state. Edits survive external layout
    /// changes (they are the host's unsaved work until `publish` or
    /// `discard`), with PCs that joined meanwhile added at the end and
    /// those that left taken out. Without edits, and always for a
    /// member, the draft tracks the room's layout.
    pub fn sync(&mut self, state: &EditorState) {
        // The first room state always loads: nothing was edited yet.
        let fresh = self.this_device.is_none();
        self.this_device = Some(state.this_device);
        self.host_device = Some(state.host_device);
        self.editable = state.editable;
        let known = std::mem::replace(&mut self.members, state.members.clone());
        if let Some((_, old, _)) = &self.pending_publish {
            if same_layout(&state.layout, old) {
                // A snapshot built from pre-commit engine state: not an
                // external change.
                return;
            }
            self.pending_publish = None;
        }
        self.revision = state.revision;
        let edited = self.dirty();
        self.base = state.layout.clone();
        // Re-linearise even with edits, so Discard reverts to the room's
        // CURRENT layout, not the stale one.
        self.base_draft = linearize(&self.base, &self.members);
        if fresh || !edited || !self.editable {
            self.draft = self.base_draft.clone();
            return;
        }
        for slot in &mut self.draft.slots {
            slot.take_if(|d| !state.members.iter().any(|m| m.device == *d));
        }
        for joined in &state.members {
            if known.iter().any(|m| m.device == joined.device)
                || self.draft.slots.contains(&Some(joined.device))
            {
                continue;
            }
            let after_last = self.draft.slots.iter().rposition(Option::is_some);
            let after_last = after_last.map_or(0, |i| i + 1);
            let free = (after_last..SLOT_COUNT)
                .chain(0..after_last)
                .find(|i| self.draft.slots[*i].is_none());
            if let Some(free) = free {
                self.draft.slots[free] = Some(joined.device);
            }
        }
    }

    /// Whether a publish is waiting on the engine's echo (or refusal).
    pub fn publish_pending(&self) -> bool {
        self.pending_publish.is_some()
    }

    /// The engine refused the last publish (`LayoutUpdateRejected`):
    /// restore the pre-publish base — including the synced draft — so
    /// the draft is unsaved work again (`dirty`/`Discard` still work).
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
                slot.take_if(|other| *other == d);
            }
        }
        self.draft.slots[index] = device;
        vec![EditorOutput::NeedsRepaint]
    }

    /// Move the device in slot `from` to gap `gap` (0 = before slot 0,
    /// `SLOT_COUNT` = after the last slot): the dragged card's drop.
    /// Landing on its own gap does nothing — the card snaps back. Pairs
    /// that stay together keep their ends; new neighbours start with the
    /// defaults, ready to save.
    pub fn move_slot(&mut self, from: usize, gap: usize) -> Vec<EditorOutput> {
        if !self.editable || from >= SLOT_COUNT || gap > SLOT_COUNT {
            return Vec::new();
        }
        let to = if gap > from { gap - 1 } else { gap };
        if to == from || self.draft.slots[from].is_none() {
            return Vec::new();
        }
        if from < to {
            self.draft.slots[from..=to].rotate_left(1);
        } else {
            self.draft.slots[to..=from].rotate_right(1);
        }
        vec![EditorOutput::NeedsRepaint]
    }

    /// Set one end's side. Any side is allowed here; one that cannot
    /// work is flagged and refused on save.
    pub fn set_end_side(&mut self, pair: usize, end: PairEnd, side: Side) -> Vec<EditorOutput> {
        self.edit_end(pair, end, |choice| choice.side = side)
    }

    /// Set one end's monitor. The view only offers monitors the device
    /// reports.
    pub fn set_end_monitor(
        &mut self,
        pair: usize,
        end: PairEnd,
        monitor: MonitorId,
    ) -> Vec<EditorOutput> {
        self.edit_end(pair, end, |choice| choice.monitor = Some(monitor))
    }

    /// Changes one end of pair `(pair, pair + 1)`. Nothing happens when
    /// the model is read-only, out of range or on a gap.
    fn edit_end(
        &mut self,
        pair: usize,
        end: PairEnd,
        edit: impl FnOnce(&mut EndChoice),
    ) -> Vec<EditorOutput> {
        let slot = |i: usize| self.draft.slots.get(i).copied().flatten();
        let (Some(a), Some(b), true) = (slot(pair), slot(pair + 1), self.editable) else {
            return Vec::new();
        };
        let ends = self.draft.ends.entry((a, b)).or_default();
        edit(match end {
            PairEnd::Left => &mut ends.left,
            PairEnd::Right => &mut ends.right,
        });
        vec![EditorOutput::NeedsRepaint]
    }

    /// `Save`: publish the draft as one `ApplyLayout`. Nothing happens
    /// unless [`LinearView::save`] is [`SaveState::Ready`].
    pub fn publish(&mut self) -> Vec<EditorOutput> {
        if !self.editable || self.save_state() != SaveState::Ready {
            return Vec::new();
        }
        self.pending_publish = Some((self.revision, self.base.clone(), self.base_draft.clone()));
        let base_revision = self.revision;
        self.revision += 1;
        let mut layout = self.to_layout();
        layout.revision = self.revision;
        self.base = layout.clone();
        self.base_draft = self.draft.clone();
        vec![EditorOutput::ApplyLayout {
            base_revision,
            layout,
        }]
    }

    /// `Discard`: drop the edits, back to the room's layout.
    pub fn discard(&mut self) -> Vec<EditorOutput> {
        if !self.dirty() {
            return Vec::new();
        }
        self.draft = self.base_draft.clone();
        vec![EditorOutput::NeedsRepaint]
    }

    /// What saving would do. Without a single edit there may be
    /// something to save: a PC that just joined shows up beside its
    /// neighbour, but the room has no link for the two yet.
    fn save_state(&self) -> SaveState {
        let mut blocked = self.draft.pairs().into_iter().flat_map(|(_, a, b, ends)| {
            let problem = |device, end, choice: &EndChoice| {
                let problem = self.resolve_end(device, end, choice).err()?;
                Some(problem.explain(&self.name(device), end, choice.side))
            };
            [
                problem(a, PairEnd::Left, &ends.left),
                problem(b, PairEnd::Right, &ends.right),
            ]
        });
        let links = self.to_layout().links;
        // Links of PCs that left stay in the room's layout; they are not
        // the host's to save.
        let current = |link: &&Link| {
            self.member(link.a.device).is_some() && self.member(link.b.device).is_some()
        };
        let base: Vec<&Link> = self.base.links.iter().filter(current).collect();
        let linked = links.len() == base.len()
            && links
                .iter()
                .all(|link| base.iter().any(|other| same_ends(other, &link.a, &link.b)));
        match blocked.find_map(|problem| problem) {
            _ if linked && !self.dirty() => SaveState::UpToDate,
            Some(problem) => SaveState::Blocked(problem),
            None => SaveState::Ready,
        }
    }

    /// The draft as a [`Layout`]: slot positions left to right and one
    /// [`Direction::Both`] link per pair of neighbours. A pair with an
    /// unusable end contributes no link (the view warns and saving is
    /// refused). Link ids reuse the base layout's ids for the same
    /// device pair where possible.
    pub fn to_layout(&self) -> Layout {
        let mut layout = Layout {
            revision: self.base.revision,
            links: Vec::new(),
            positions: BTreeMap::new(),
        };
        for (i, slot) in self.draft.slots.iter().enumerate() {
            if let Some(d) = slot {
                let x = i as f32 * SLOT_X_STEP;
                layout.positions.insert(*d, DiagramPoint { x, y: 0.0 });
            }
        }
        let key = |a: DeviceId, b: DeviceId| (a.min(b), a.max(b));
        let mut ids: BTreeMap<(DeviceId, DeviceId), LinkId> = BTreeMap::new();
        for link in &self.base.links {
            ids.entry(key(link.a.device, link.b.device))
                .or_insert(link.id);
        }
        let mut next_id = self.base.next_link_id().0;
        for (_, a_dev, b_dev, ends) in self.draft.pairs() {
            let (Ok(a), Ok(b)) = (
                self.resolve_end(a_dev, PairEnd::Left, &ends.left),
                self.resolve_end(b_dev, PairEnd::Right, &ends.right),
            ) else {
                continue;
            };
            let id = ids.remove(&key(a_dev, b_dev)).unwrap_or_else(|| {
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
        let pairs: Vec<PairView> = self
            .draft
            .pairs()
            .into_iter()
            .map(|(pair, a, b, ends)| {
                let active = match (
                    self.resolve_end(a, PairEnd::Left, &ends.left),
                    self.resolve_end(b, PairEnd::Right, &ends.right),
                ) {
                    (Ok(a), Ok(b)) => self.base.links.iter().any(|l| same_ends(l, &a, &b)),
                    _ => false,
                };
                let left = self.end_view(a, PairEnd::Left, &ends.left);
                let right = self.end_view(b, PairEnd::Right, &ends.right);
                let about = format!(
                    "The cursor crosses between the {} edge of {} and the {} edge of {}.",
                    edge_name(left.side),
                    left.name,
                    edge_name(right.side),
                    right.name
                );
                PairView {
                    pair,
                    left,
                    right,
                    active,
                    about,
                }
            })
            .collect();
        let slots = self.draft.slots.iter().enumerate().map(|(index, slot)| {
            let member = slot.and_then(|d| self.member(d));
            let used: Vec<&EndView> = pairs
                .iter()
                .flat_map(|pair| {
                    [
                        (pair.pair == index).then_some(&pair.left),
                        (pair.pair + 1 == index).then_some(&pair.right),
                    ]
                })
                .flatten()
                .collect();
            SlotView {
                index,
                device: *slot,
                name: slot.map(|d| self.name(d)),
                online: member.is_some_and(|m| m.online),
                is_self: slot.is_some() && *slot == self.this_device,
                is_host: slot.is_some() && *slot == self.host_device,
                monitors: member.map_or_else(Vec::new, |m| monitor_views(&m.monitors, &used)),
                size: member.map_or((1920.0, 1080.0), |m| size_together(&m.monitors)),
            }
        });
        LinearView {
            editable: self.editable,
            edited: self.dirty(),
            save: self.save_state(),
            slots: slots.collect(),
            pairs,
            devices: self
                .members
                .iter()
                .map(|m| DeviceRow {
                    device: m.device,
                    name: display_name(&m.name, DEFAULT_DEVICE_NAME),
                    online: m.online,
                    is_self: Some(m.device) == self.this_device,
                    is_host: Some(m.device) == self.host_device,
                })
                .collect(),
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

    /// `device`'s display name.
    fn name(&self, device: DeviceId) -> String {
        let name = self.member(device).map_or("", |m| m.name.as_str());
        display_name(name, DEFAULT_DEVICE_NAME)
    }

    /// One end's [`EdgeRef`]: the whole side of the chosen or main
    /// monitor. Partly free is not good enough: next to an external
    /// monitor a strip a few centimetres high was linked and saved
    /// without a word, and the cursor could not leave (alpha build 21).
    fn resolve_end(
        &self,
        device: DeviceId,
        end: PairEnd,
        choice: &EndChoice,
    ) -> Result<EdgeRef, EndProblem> {
        let all = self.member(device).map_or(&[][..], |m| &m.monitors);
        let monitor = match &choice.monitor {
            Some(id) => all.iter().find(|m| m.id == *id),
            None => main_monitor(all),
        }
        .filter(|m| m.rect.is_valid())
        .ok_or(if main_monitor(all).is_none() {
            EndProblem::NoMonitors
        } else {
            EndProblem::MonitorGone
        })?;
        let length = match choice.side {
            Side::Left | Side::Right => monitor.rect.height(),
            Side::Top | Side::Bottom => monitor.rect.width(),
        };
        let free = outer_edges(device, all).iter().any(|s| {
            s.monitor == monitor.id && s.side == choice.side && (s.start, s.end) == (0, length)
        });
        if !free {
            let of_main = main_monitor(all).is_some_and(|m| m.id == monitor.id);
            return Err(EndProblem::Covered { of_main });
        }
        // The PC's other neighbour: one edge cannot lead to two PCs. The
        // later pair is the one flagged.
        let taken = end == PairEnd::Left
            && self.draft.pairs().iter().any(|(_, _, b, ends)| {
                let id = ends.right.monitor.as_ref();
                *b == device
                    && ends.right.side == choice.side
                    && id.or(main_monitor(all).map(|m| &m.id)) == Some(&monitor.id)
            });
        if taken {
            return Err(EndProblem::Taken);
        }
        Ok(EdgeRef {
            device,
            monitor: monitor.id.clone(),
            side: choice.side,
            span: Span::FULL,
        })
    }

    /// An [`EndView`] for `device`'s end.
    fn end_view(&self, device: DeviceId, end: PairEnd, choice: &EndChoice) -> EndView {
        let all = self.member(device).map_or(&[][..], |m| &m.monitors);
        let label = |(i, m): (usize, &Monitor)| {
            let main = if m.primary { " (main)" } else { "" };
            (m.id.clone(), format!("Monitor {}{main}", i + 1))
        };
        let problem = self.resolve_end(device, end, choice).err();
        EndView {
            name: self.name(device),
            side: choice.side,
            monitor: choice
                .monitor
                .clone()
                .or_else(|| main_monitor(all).map(|m| m.id.clone())),
            monitors: if all.len() > 1 {
                all.iter().enumerate().map(label).collect()
            } else {
                Vec::new()
            },
            warning: problem.map(|p| p.short().to_owned()),
        }
    }
}

/// The primary monitor, or the first when none is marked.
fn main_monitor(monitors: &[Monitor]) -> Option<&Monitor> {
    let mut valid = monitors.iter().filter(|m| m.rect.is_valid());
    valid.clone().find(|m| m.primary).or_else(|| valid.next())
}

/// `monitors` scaled into the box around them, with the sides `used` by
/// links marked.
fn monitor_views(monitors: &[Monitor], used: &[&EndView]) -> Vec<MonitorView> {
    let valid = || monitors.iter().filter(|m| m.rect.is_valid());
    let left = valid().map(|m| m.rect.left).min().unwrap_or(0);
    let top = valid().map(|m| m.rect.top).min().unwrap_or(0);
    let right = valid().map(|m| m.rect.right).max().unwrap_or(1);
    let bottom = valid().map(|m| m.rect.bottom).max().unwrap_or(1);
    let (w, h) = ((right - left).max(1), (bottom - top).max(1));
    monitors
        .iter()
        .enumerate()
        .filter(|(_, m)| m.rect.is_valid())
        .map(|(i, m)| MonitorView {
            number: i + 1,
            primary: m.primary,
            x: (m.rect.left - left) as f32 / w as f32,
            y: (m.rect.top - top) as f32 / h as f32,
            w: m.rect.width() as f32 / w as f32,
            h: m.rect.height() as f32 / h as f32,
            box_px: (w, h),
            used: used
                .iter()
                .filter(|end| end.monitor.as_ref() == Some(&m.id))
                .map(|end| (end.side, end.warning.is_none()))
                .collect(),
        })
        .collect()
}

/// Linearise `layout` for `members`: placed members order into slots by
/// `positions.x` (ties by `DeviceId`), and each link maps onto its
/// ends' slot pair when they sit adjacent. Links the row cannot
/// represent — non-adjacent ends or an unplaced device — drop out of
/// the draft; a save replaces them. Ends load as explicit monitor
/// choices so they round-trip unchanged.
fn linearize(layout: &Layout, members: &[EditorMember]) -> LinearDraft {
    let mut placed: Vec<(DeviceId, f32)> = members
        .iter()
        .filter_map(|m| Some((m.device, layout.positions.get(&m.device)?.x)))
        .collect();
    placed.sort_by(|(a, ax), (b, bx)| ax.total_cmp(bx).then_with(|| a.cmp(b)));
    let mut draft = LinearDraft::default();
    for (slot, (device, _)) in draft.slots.iter_mut().zip(placed) {
        *slot = Some(device);
    }
    let slot_of = |d: DeviceId| draft.slots.iter().position(|s| *s == Some(d));
    let choice = |end: &EdgeRef| EndChoice {
        side: end.side,
        monitor: Some(end.monitor.clone()),
    };
    for link in &layout.links {
        let (Some(a), Some(b)) = (slot_of(link.a.device), slot_of(link.b.device)) else {
            continue;
        };
        // The left end is whichever sits in the lower slot.
        let (left, right) = if a < b {
            (&link.a, &link.b)
        } else {
            (&link.b, &link.a)
        };
        if a.abs_diff(b) == 1 {
            draft
                .ends
                .entry((left.device, right.device))
                .or_insert_with(|| PairEnds {
                    left: choice(left),
                    right: choice(right),
                });
        }
    }
    draft
}

/// The edge of a screen, in words.
fn edge_name(side: Side) -> &'static str {
    match side {
        Side::Left => "left",
        Side::Right => "right",
        Side::Top => "upper",
        Side::Bottom => "lower",
    }
}

/// How large all monitors of a PC are together, in pixels at 100 %. That is what counts on
/// the desk: a small screen with many pixels is still a small one.
fn size_together(monitors: &[Monitor]) -> (f32, f32) {
    let views = monitor_views(monitors, &[]);
    let Some(first) = views.first() else {
        return (1_920.0, 1_080.0);
    };
    let scale = main_monitor(monitors).map_or(100, |m| m.scale_percent.max(50));
    let side = |px: i32| px as f32 * 100.0 / scale as f32;
    (side(first.box_px.0), side(first.box_px.1))
}

/// Whether two layouts carry the same links and positions, regardless
/// of their revision stamps.
fn same_layout(a: &Layout, b: &Layout) -> bool {
    a.links == b.links && a.positions == b.positions
}

/// Whether `link` joins exactly the edges `a` and `b`, in either order.
fn same_ends(link: &Link, a: &EdgeRef, b: &EdgeRef) -> bool {
    link.direction == Direction::Both
        && ((&link.a, &link.b) == (a, b) || (&link.a, &link.b) == (b, a))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use yoink_layout::PxRect;

    use super::*;

    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    fn id(name: &str) -> MonitorId {
        MonitorId(name.to_owned())
    }

    fn monitor(name: &str, left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
        Monitor {
            id: id(name),
            rect: PxRect {
                left,
                top,
                right,
                bottom,
            },
            scale_percent: 100,
            primary: left == 0 && top == 0,
        }
    }

    fn member(n: u8, name: &str, monitors: Vec<Monitor>) -> EditorMember {
        EditorMember {
            device: device(n),
            name: name.to_owned(),
            online: true,
            monitors,
        }
    }

    /// Members with one 1000x800 monitor `m1` each.
    fn plain_members(ids: &[u8]) -> Vec<EditorMember> {
        ids.iter()
            .map(|&n| member(n, &format!("PC {n}"), vec![monitor("m1", 0, 0, 1000, 800)]))
            .collect()
    }

    /// A room hosted by device 1, seen from the host.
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

    /// A layout placing `devices` left to right with no links, as a room
    /// has it when PCs have joined but nothing was arranged.
    fn placing(devices: &[u8]) -> Layout {
        Layout {
            revision: 3,
            links: Vec::new(),
            positions: devices
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let x = i as f32 * 40.0;
                    (device(*n), DiagramPoint { x, y: 0.0 })
                })
                .collect(),
        }
    }

    /// The host's editor for `members`, standing in the given order.
    fn editor(members: Vec<EditorMember>) -> LinearEditor {
        let order: Vec<u8> = members.iter().map(|m| m.device.0[0]).collect();
        let mut ed = LinearEditor::new();
        ed.sync(&state(3, placing(&order), members));
        ed
    }

    /// Presses Save and lets the engine's echo arrive.
    fn save(ed: &mut LinearEditor) -> Layout {
        let outputs = ed.publish();
        let [EditorOutput::ApplyLayout { layout, .. }] = outputs.as_slice() else {
            panic!("nothing was saved: {:?}", ed.view().save);
        };
        ed.sync(&state(layout.revision, layout.clone(), ed.members.clone()));
        layout.clone()
    }

    /// The slots as device numbers, 0 for an empty one.
    fn row(ed: &LinearEditor) -> Vec<u8> {
        ed.slots().iter().map(|s| s.map_or(0, |d| d.0[0])).collect()
    }

    /// The sides `a` and `b` are linked on, in that order.
    fn sides(layout: &Layout, a: u8, b: u8) -> (Side, Side) {
        let (a, b) = (device(a), device(b));
        layout
            .links
            .iter()
            .find_map(|l| {
                let ends = (l.a.device, l.b.device);
                if ends == (a, b) {
                    Some((l.a.side, l.b.side))
                } else {
                    (ends == (b, a)).then_some((l.b.side, l.a.side))
                }
            })
            .unwrap_or_else(|| panic!("no link"))
    }

    /// The way of the cursor in words, and how large the screens are to the eye.
    #[test]
    fn a_pair_and_its_screens_in_words_and_numbers() {
        let mut members = plain_members(&[1, 2]);
        members[0].monitors[0].scale_percent = 200;
        let view = editor(members).view();
        let about = "The cursor crosses between the right edge of PC 1 and the left edge of PC 2.";
        assert_eq!(view.pairs[0].about, about);
        let sizes: Vec<_> = view.slots.iter().map(|slot| slot.size).collect();
        assert_eq!(sizes[..2], [(500.0, 400.0), (1_000.0, 800.0)]);
    }

    /// The owner's desk: the host on the far right, its external monitor
    /// on the left, towards the others. However the external one stands,
    /// the host's left edge is no way out, and saving says so by name. (Up
    /// to alpha build 21 the strip above or below it was linked and saved
    /// without a word, and the host's cursor could not leave.)
    #[test]
    fn an_external_monitor_on_the_linked_side_blocks_saving_by_name() {
        for external in [
            monitor("ext", -1920, 0, 0, 1080),
            monitor("ext", -1920, 200, 0, 1400),
            monitor("ext", -2560, 160, 0, 1600),
            monitor("ext", -2560, 0, 0, 1600),
        ] {
            let mut ed = editor(vec![
                member(3, "Left", vec![monitor("l", 0, 0, 1920, 1080)]),
                member(2, "Middle", vec![monitor("m", 0, 0, 1920, 1200)]),
                member(
                    1,
                    "DELTAX",
                    vec![monitor("main", 0, 0, 2560, 1600), external.clone()],
                ),
            ]);
            let view = ed.view();
            let SaveState::Blocked(why) = &view.save else {
                panic!("{:?} with {:?}", view.save, external.rect);
            };
            assert_eq!(
                why,
                "The cursor can't enter DELTAX from the left: an external monitor is \
                 connected to that edge. Choose another side, or the external monitor itself."
            );
            assert_eq!(ed.publish(), []);
            assert!(view.pairs[1].right.warning.is_some());
            // The other three ends are fine and say nothing.
            assert_eq!(view.pairs[1].left.warning, None);
            assert_eq!(view.pairs[0].left.warning, None);
            assert_eq!(view.pairs[0].right.warning, None);

            // Either way out works: another side …
            let mut other_side = editor(ed.members.clone());
            other_side.set_end_side(1, PairEnd::Right, Side::Top);
            assert_eq!(
                sides(&save(&mut other_side), 2, 1),
                (Side::Right, Side::Top)
            );
            // … or the external monitor's own, free left edge.
            ed.set_end_monitor(1, PairEnd::Right, id("ext"));
            let layout = save(&mut ed);
            let end = &layout.links[1].b;
            assert_eq!((&end.monitor, end.side), (&id("ext"), Side::Left));
            assert_eq!(end.span, Span::FULL);
        }
    }

    /// An external monitor anywhere else is nobody's business.
    #[test]
    fn an_external_monitor_on_a_free_side_blocks_nothing() {
        for external in [
            monitor("ext", 2560, 0, 4480, 1080),
            monitor("ext", 0, -1080, 1920, 0),
            // Diagonal: it touches the corner, not the edge.
            monitor("ext", -1920, -1080, 0, 0),
        ] {
            let ed = editor(vec![
                member(2, "Middle", vec![monitor("m", 0, 0, 1920, 1200)]),
                member(1, "Host", vec![monitor("main", 0, 0, 2560, 1600), external]),
            ]);
            assert_eq!(ed.view().save, SaveState::Ready);
        }
    }

    /// A monitor connected after the layout was saved is reported too.
    #[test]
    fn a_monitor_connected_later_is_reported() {
        let mut ed = editor(plain_members(&[2, 1]));
        let layout = save(&mut ed);
        assert_eq!(ed.view().save, SaveState::UpToDate);
        let mut members = plain_members(&[2, 1]);
        members[1].monitors.push(monitor("ext", -900, 0, 0, 800));
        ed.sync(&state(layout.revision, layout.clone(), members));
        let view = ed.view();
        assert!(matches!(&view.save, SaveState::Blocked(why) if why.contains("PC 1")));
        assert!(!view.edited);
        assert!(!view.pairs[0].active);
        // Unplugging the chosen monitor says something else.
        let mut members = plain_members(&[2, 1]);
        members[1].monitors[0].id = id("other");
        ed.sync(&state(layout.revision, layout, members));
        assert!(
            matches!(&ed.view().save, SaveState::Blocked(why) if why.contains("not connected"))
        );
    }

    /// Dragging changes the order and nothing else: new neighbours get
    /// the defaults and saving works at once (the owner's request; every
    /// dropdown used to need a fresh pick first).
    #[test]
    fn dragging_keeps_the_defaults_and_can_be_saved_at_once() {
        let mut ed = editor(plain_members(&[1, 2, 3]));
        save(&mut ed);
        ed.move_slot(2, 0);
        assert_eq!(row(&ed), [3, 1, 2, 0, 0]);
        let view = ed.view();
        assert_eq!(view.save, SaveState::Ready);
        for pair in &view.pairs {
            assert_eq!((pair.left.side, pair.right.side), (Side::Right, Side::Left));
            assert_eq!((&pair.left.warning, &pair.right.warning), (&None, &None));
        }
        let layout = save(&mut ed);
        assert_eq!(sides(&layout, 3, 1), (Side::Right, Side::Left));
        assert_eq!(sides(&layout, 1, 2), (Side::Right, Side::Left));
        assert_eq!(ed.view().save, SaveState::UpToDate);
    }

    /// Two PCs that stay neighbours keep the sides picked for them, and
    /// moving a card away and back is no edit.
    #[test]
    fn pairs_that_stay_together_keep_their_sides() {
        let mut ed = editor(plain_members(&[1, 2, 3]));
        ed.set_end_side(0, PairEnd::Left, Side::Top);
        ed.set_end_side(0, PairEnd::Right, Side::Bottom);
        save(&mut ed);
        ed.move_slot(2, 0);
        assert_eq!(row(&ed), [3, 1, 2, 0, 0]);
        assert_eq!(sides(&ed.to_layout(), 1, 2), (Side::Top, Side::Bottom));
        assert_eq!(sides(&ed.to_layout(), 3, 1), (Side::Right, Side::Left));
        ed.move_slot(0, 3);
        assert_eq!(row(&ed), [1, 2, 3, 0, 0]);
        assert!(!ed.dirty());
        assert_eq!(ed.view().save, SaveState::UpToDate);
    }

    #[test]
    fn a_card_lands_in_the_gap_it_is_dropped_on() {
        for (from, gap, expected) in [
            (0, 2, [2, 1, 3, 4, 0]),
            (0, 4, [2, 3, 4, 1, 0]),
            (0, 5, [2, 3, 4, 0, 1]),
            (3, 0, [4, 1, 2, 3, 0]),
            (2, 1, [1, 3, 2, 4, 0]),
            // Its own two gaps, and an empty slot: nothing moves.
            (1, 1, [1, 2, 3, 4, 0]),
            (1, 2, [1, 2, 3, 4, 0]),
            (4, 0, [1, 2, 3, 4, 0]),
        ] {
            let mut ed = editor(plain_members(&[1, 2, 3, 4]));
            ed.move_slot(from, gap);
            assert_eq!(row(&ed), expected, "{from} to gap {gap}");
        }
    }

    /// A PC that joined stands next to its neighbour but has no link yet.
    /// The host can save that without touching anything first.
    #[test]
    fn a_pc_that_joined_is_linked_by_just_saving() {
        let mut ed = editor(plain_members(&[1, 2]));
        let mut layout = save(&mut ed);
        layout
            .positions
            .insert(device(3), DiagramPoint { x: 160.0, y: 0.0 });
        ed.sync(&state(9, layout, plain_members(&[1, 2, 3])));
        let view = ed.view();
        assert_eq!(row(&ed), [1, 2, 3, 0, 0]);
        assert_eq!((view.pairs[0].active, view.pairs[1].active), (true, false));
        assert_eq!((view.edited, &view.save), (false, &SaveState::Ready));
        assert_eq!(save(&mut ed).links.len(), 2);
        let view = ed.view();
        assert!(view.pairs.iter().all(|pair| pair.active));
        assert_eq!(view.save, SaveState::UpToDate);
    }

    /// PCs that come and go while the host is editing show up in the
    /// edited row instead of being left out of what is saved.
    #[test]
    fn edits_survive_pcs_joining_and_leaving() {
        let mut ed = editor(plain_members(&[1, 2, 3]));
        ed.move_slot(2, 0);
        ed.sync(&state(
            4,
            placing(&[1, 2, 3, 4]),
            plain_members(&[1, 2, 3, 4]),
        ));
        assert_eq!(row(&ed), [3, 1, 2, 4, 0]);
        ed.sync(&state(5, placing(&[2, 3, 4]), plain_members(&[2, 3, 4])));
        assert_eq!(row(&ed), [3, 0, 2, 4, 0]);
        // Discard goes to the room's layout of now, not of then.
        ed.discard();
        assert_eq!(row(&ed), [2, 3, 4, 0, 0]);
        // A PC the host took out of the row stays out.
        ed.set_slot(1, SlotChoice::Empty);
        ed.sync(&state(6, placing(&[2, 3, 4]), plain_members(&[2, 3, 4])));
        assert_eq!(row(&ed), [2, 0, 4, 0, 0]);
    }

    /// The link of a PC that left stays in the room's layout for its
    /// return. That alone gives the host nothing to save.
    #[test]
    fn links_of_pcs_that_left_are_not_unsaved_work() {
        let mut ed = editor(plain_members(&[1, 2, 3]));
        let layout = save(&mut ed);
        ed.sync(&state(8, layout, plain_members(&[1, 2])));
        assert_eq!(ed.view().save, SaveState::UpToDate);
    }

    #[test]
    fn one_edge_cannot_lead_to_two_pcs() {
        let mut ed = editor(plain_members(&[1, 2, 3]));
        ed.set_end_side(0, PairEnd::Right, Side::Right);
        let view = ed.view();
        assert!(matches!(&view.save, SaveState::Blocked(why) if why.contains("PC 2")));
        assert_eq!(view.pairs[0].right.warning, None);
        assert!(view.pairs[1].left.warning.is_some());
        ed.set_end_side(1, PairEnd::Left, Side::Top);
        assert_eq!(ed.view().save, SaveState::Ready);
        assert_eq!(ed.publish().len(), 1);
    }

    #[test]
    fn slots_place_and_dedupe() {
        let mut ed = editor(plain_members(&[1, 2]));
        // Device 2 moves to slot 3 and leaves only that one filled.
        ed.set_slot(3, SlotChoice::Device(device(2)));
        assert_eq!(row(&ed), [1, 0, 0, 2, 0]);
        assert!(ed.to_layout().links.is_empty(), "a gap breaks the chain");
        ed.set_slot(2, SlotChoice::Device(device(1)));
        assert_eq!(row(&ed), [0, 0, 1, 2, 0]);
        let layout = ed.to_layout();
        assert_eq!(layout.positions.len(), 2);
        assert_eq!(sides(&layout, 1, 2), (Side::Right, Side::Left));
        ed.set_slot(3, SlotChoice::Empty);
        assert_eq!(row(&ed), [0, 0, 1, 0, 0]);
        assert_eq!(ed.view().slots[3].name, None);
    }

    #[test]
    fn any_sides_and_monitors_roundtrip() {
        let mut ed = editor(vec![
            member(1, "A", vec![monitor("m1", 0, 0, 1000, 800)]),
            member(
                2,
                "B",
                vec![
                    monitor("m1", 0, 0, 1000, 800),
                    monitor("m2", 1000, 0, 2000, 800),
                ],
            ),
        ]);
        ed.set_end_side(0, PairEnd::Right, Side::Top);
        ed.set_end_monitor(0, PairEnd::Right, id("m2"));
        let layout = save(&mut ed);
        assert_eq!(sides(&layout, 1, 2), (Side::Right, Side::Top));
        assert_eq!(layout.links[0].b.monitor, id("m2"));

        let mut fresh = LinearEditor::new();
        fresh.sync(&state(4, layout.clone(), ed.members.clone()));
        assert!(!fresh.dirty());
        assert_eq!(fresh.view(), ed.view());
        assert_eq!(fresh.to_layout().links, layout.links);
    }

    #[test]
    fn publish_and_a_refusal() {
        let mut ed = editor(plain_members(&[1, 2]));
        let outputs = ed.publish();
        let [
            EditorOutput::ApplyLayout {
                base_revision: 3,
                layout,
            },
        ] = outputs.as_slice()
        else {
            panic!("{outputs:?}");
        };
        assert_eq!(layout.revision, 4);
        assert_eq!(layout.positions[&device(2)].x, SLOT_X_STEP);
        assert!(ed.publish_pending());
        assert_eq!(ed.view().save, SaveState::UpToDate);
        // A snapshot from before the commit changes nothing.
        ed.sync(&state(3, placing(&[1, 2]), plain_members(&[1, 2])));
        assert!(ed.publish_pending());
        // The engine refuses: there is something to save again.
        ed.note_publish_rejected();
        assert!(!ed.publish_pending());
        assert_eq!(ed.view().save, SaveState::Ready);
    }

    #[test]
    fn a_member_can_change_nothing_and_follows_the_room() {
        let mut as_member = state(3, placing(&[1, 2]), plain_members(&[1, 2]));
        as_member.editable = false;
        let mut ed = LinearEditor::new();
        ed.sync(&as_member);
        assert_eq!(ed.set_slot(0, SlotChoice::Empty), []);
        assert_eq!(ed.move_slot(0, 2), []);
        assert_eq!(ed.set_end_side(0, PairEnd::Left, Side::Top), []);
        assert_eq!(ed.publish(), []);
        as_member.layout = placing(&[2, 1]);
        ed.sync(&as_member);
        assert_eq!(row(&ed), [2, 1, 0, 0, 0]);
    }

    /// Layouts from the old free-form editor: links between PCs that are
    /// not neighbours cannot be shown and go with the next save; the
    /// others keep their id.
    #[test]
    fn links_the_row_cannot_show_are_replaced_on_save() {
        let end = |n: u8, side| EdgeRef {
            device: device(n),
            monitor: id("m1"),
            side,
            span: Span::FULL,
        };
        let link = |n, a, b| Link {
            id: LinkId(n),
            a,
            b,
            direction: Direction::Both,
        };
        let mut layout = placing(&[2, 1, 3]);
        layout.links = vec![
            link(9, end(3, Side::Top), end(1, Side::Bottom)),
            link(5, end(3, Side::Left), end(2, Side::Right)),
        ];
        let mut ed = LinearEditor::new();
        ed.sync(&state(3, layout, plain_members(&[1, 2, 3])));
        assert_eq!(row(&ed), [2, 1, 3, 0, 0]);
        assert_eq!(ed.view().save, SaveState::Ready);
        let saved = save(&mut ed);
        assert_eq!(saved.links.len(), 2);
        assert_eq!(sides(&saved, 1, 3), (Side::Bottom, Side::Top));
        assert!(saved.links.iter().any(|l| l.id == LinkId(9)));
    }

    /// The card draws a PC's monitors as they stand, with the edges links
    /// use marked and the unusable one told apart.
    #[test]
    fn cards_show_monitors_to_scale_and_the_edges_in_use() {
        let ed = editor(vec![
            member(1, "A", vec![monitor("m1", 0, 0, 1000, 800)]),
            member(
                2,
                "B",
                vec![
                    monitor("m1", 0, 0, 1000, 800),
                    monitor("ext", -1000, 200, 0, 1000),
                ],
            ),
        ]);
        let slots = ed.view().slots;
        assert_eq!(slots[0].monitors[0].used, [(Side::Right, true)]);
        let [main, ext] = slots[1].monitors.as_slice() else {
            panic!("{:?}", slots[1].monitors);
        };
        assert_eq!((main.x, main.y, main.w, main.h), (0.5, 0.0, 0.5, 0.8));
        assert_eq!((ext.x, ext.y, ext.w, ext.h), (0.0, 0.2, 0.5, 0.8));
        assert_eq!(
            (main.number, main.primary, main.box_px),
            (1, true, (2000, 1000))
        );
        assert_eq!(main.used, [(Side::Left, false)]);
        assert!(ext.used.is_empty());
    }
}
