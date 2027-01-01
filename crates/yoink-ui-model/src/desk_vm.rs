//! The desk: the PCs in a row, as they really stand. Where two of them touch, the cursor
//! crosses. Pure state, without GPUI.
//!
//! Whatever is changed here counts at once: [`Desk::send`] gives what the room does not
//! have yet. On the PC that keeps the layout that can also be something when nobody has
//! touched the desk. A PC that has just come is joined to its neighbour, and when a screen
//! is plugged in or pulled out, the cursor crosses at the outermost one there is now. So
//! there is always a way (ADR 0027).

use std::collections::BTreeMap;

use yoink_core::Snapshot;
use yoink_layout::crossing::outer_edges;
use yoink_layout::{
    DeviceId, DiagramPoint, Direction, EdgeRef, Layout, Link, LinkId, Monitor, MonitorId, Side,
    Span,
};
use yoink_proto::MAX_ROOM_DEVICES;

use crate::roster_vm::member_display_name;

/// The distance between two PCs in [`Layout::positions`]. Only their order counts.
const STEP: f32 = 120.0;
/// So often the same is sent when the room does not take it.
const TRIES: u8 = 5;
/// Where a PC is left when nothing else is said, the best first.
const SIDES: [Side; 4] = [Side::Right, Side::Left, Side::Top, Side::Bottom];

/// What the desk has to know of the room.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskState {
    /// The PC this runs on.
    pub this_device: DeviceId,
    /// The one that keeps the layout.
    pub host: DeviceId,
    /// It can be changed here.
    pub editable: bool,
    /// The layout as the room has it.
    pub layout: Layout,
    /// The PCs in the room.
    pub members: Vec<DeskMember>,
}

/// One of them.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskMember {
    /// Which one.
    pub device: DeviceId,
    /// Its name.
    pub name: String,
    /// It can be reached.
    pub online: bool,
    /// Its screens. They stay known while it cannot be reached.
    pub monitors: Vec<Monitor>,
}

impl DeskState {
    /// Reads it from a snapshot. Both kinds of ids have the same bytes.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let this_device = DeviceId(s.this_device.id.0);
        let host = s.roster.iter().find(|m| m.is_host);
        let members = s.roster.iter().map(|m| DeskMember {
            device: DeviceId(m.device_id.0),
            name: member_display_name(m),
            online: m.online,
            monitors: m.monitors.clone(),
        });
        Self {
            this_device,
            host: host.map_or(this_device, |m| DeviceId(m.device_id.0)),
            editable: s.can_arrange,
            layout: s.layout.clone(),
            members: members.collect(),
        }
    }
}

/// Which of two neighbours is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairEnd {
    /// The left one.
    Left,
    /// The right one.
    Right,
}

/// The edge that somebody has chosen, or that the room has.
#[derive(Debug, Clone, PartialEq)]
struct Choice {
    side: Side,
    monitor: Option<MonitorId>,
}

/// The edges of two neighbours that touch.
fn usual() -> [Choice; 2] {
    [Side::Right, Side::Left].map(|side| Choice {
        side,
        monitor: None,
    })
}

/// For `Command::ReplaceLayout`.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutChange {
    /// The revision that it changes.
    pub base_revision: u64,
    /// The new layout.
    pub layout: Layout,
}

/// The desk to look at.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskView {
    /// The PCs can be moved here.
    pub editable: bool,
    /// The PC where they can, if not here.
    pub host: Option<String>,
    /// From left to right.
    pub pcs: Vec<DeskPc>,
    /// Between two that stand next to each other.
    pub crossings: Vec<Crossing>,
}

/// One PC on it.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskPc {
    /// Which one.
    pub device: DeviceId,
    /// Its name.
    pub name: String,
    /// It can be reached.
    pub online: bool,
    /// It is this one.
    pub is_self: bool,
    /// Its screens as they stand.
    pub monitors: Vec<MonitorView>,
    /// How large all of them are together, in pixels at 100 %.
    pub size: (f32, f32),
    /// The screens' resolutions, `"2560 × 1600"` or several with " + ". Empty until known.
    pub resolutions: String,
}

/// One screen, in parts of the box around all of them.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorView {
    /// Its number, for people.
    pub number: usize,
    /// It is the main one.
    pub is_main: bool,
    /// From the left, 0 to 1.
    pub x: f32,
    /// From the top, 0 to 1.
    pub y: f32,
    /// Its width, 0 to 1.
    pub w: f32,
    /// Its height, 0 to 1.
    pub h: f32,
    /// The edges that the cursor crosses.
    pub used: Vec<Side>,
}

/// Where the cursor gets from one PC to the next.
#[derive(Debug, Clone, PartialEq)]
pub struct Crossing {
    /// Between this one of the row and the next.
    pub pair: usize,
    /// The edge of the left one.
    pub left: EndView,
    /// The edge of the right one.
    pub right: EndView,
    /// The room has it already.
    pub active: bool,
    /// The same in words.
    pub about: String,
}

/// One edge of it.
#[derive(Debug, Clone, PartialEq)]
pub struct EndView {
    /// The PC's name.
    pub name: String,
    /// The side.
    pub side: Side,
    /// The screen.
    pub monitor: MonitorId,
    /// The screens that are free on this side, by name. Empty if there is only one.
    pub monitors: Vec<(MonitorId, String)>,
    /// Why it cannot be changed here. `None` where it can: the PC's own edge
    /// always answers to its owner, and every one of them to the host.
    pub why_not: Option<String>,
}

/// The desk.
#[derive(Debug, Default)]
pub struct Desk {
    this_device: Option<DeviceId>,
    host: Option<DeviceId>,
    editable: bool,
    members: Vec<DeskMember>,
    /// The layout that the room has, or that was just sent there.
    base: Layout,
    /// The PCs from left to right.
    order: Vec<DeviceId>,
    /// The edges of two neighbours, by the left and the right one. They keep them wherever
    /// they stand.
    ends: BTreeMap<(DeviceId, DeviceId), [Choice; 2]>,
    /// The user has changed something that the room does not have yet.
    edited: bool,
    /// The revision that the last change makes. Older ones are answers from before.
    awaited: u64,
    /// How often in a row something was sent.
    tries: u8,
}

impl Desk {
    /// Takes over how it is in the room now. Call [`Self::send`] after that.
    pub fn sync(&mut self, state: &DeskState) {
        if self.members != state.members {
            self.tries = 0;
        }
        self.this_device = Some(state.this_device);
        // Another one counts on from what it has.
        if self.host.replace(state.host) != Some(state.host) {
            self.awaited = 0;
        }
        self.editable = state.editable;
        self.members.clone_from(&state.members);
        if state.editable && state.layout.revision < self.awaited {
            return;
        }
        // Only what was refused still has to be sent.
        self.edited &= state.editable && self.awaited == 0;
        self.awaited = 0;
        self.base = state.layout.clone();
        let old = std::mem::take(&mut self.order);
        self.follow(if self.edited { old } else { Vec::new() });
    }

    /// Everybody who is here gets a place: in the order `first`, then as in the room, and at
    /// the end those that have none there yet.
    fn follow(&mut self, first: Vec<DeviceId>) {
        let (order, ends) = read(&self.base);
        if first.is_empty() {
            self.ends = ends;
        }
        let here: Vec<DeviceId> = self.members.iter().map(|m| m.device).collect();
        for device in first.into_iter().chain(order).chain(here.iter().copied()) {
            if here.contains(&device) && !self.order.contains(&device) {
                self.order.push(device);
            }
        }
    }

    /// The room has not taken what was sent last, because it had just changed itself.
    pub fn refused(&mut self) {
        self.awaited = 0;
    }

    /// What the room does not have yet.
    pub fn send(&mut self) -> Option<LayoutChange> {
        // Only one looks after what comes and goes. The others send what was done here.
        let keeps = self.host == self.this_device;
        if !self.editable || !(keeps || self.edited) {
            self.tries = 0;
            return None;
        }
        if self.is_done() {
            // The room has all of it: nothing is left to be edited.
            self.edited = false;
            self.tries = 0;
            return None;
        }
        if self.tries == TRIES {
            self.order.clear();
            self.follow(Vec::new());
            return None;
        }
        self.tries += 1;
        let base_revision = self.base.revision;
        let mut layout = self.layout();
        layout.revision = base_revision.saturating_add(1);
        self.awaited = layout.revision;
        self.base = layout.clone();
        Some(LayoutChange {
            base_revision,
            layout,
        })
    }

    /// Whether the room has all of it: the order of those who are here, and the ways
    /// between them.
    fn is_done(&self) -> bool {
        let here = |device: &DeviceId| self.member(*device).is_some();
        let order = read(&self.base).0.into_iter().filter(here);
        let placed = |device: &&DeviceId| self.base.positions.contains_key(*device);
        let links = self.layout().links;
        let known = |link: &&Link| here(&link.a.device) && here(&link.b.device);
        let base = || self.base.links.iter().filter(known);
        self.order.iter().filter(placed).copied().eq(order)
            && links.len() == base().count()
            && links
                .iter()
                .all(|link| base().any(|other| joins(other, &link.a, &link.b)))
    }

    /// Puts the PC at place `from` of the row to place `to`.
    pub fn move_to(&mut self, from: usize, to: usize) {
        if !self.editable || from >= self.order.len() {
            return;
        }
        // Dropped where it stands, nothing has changed.
        if from == to {
            return;
        }
        let device = self.order.remove(from);
        self.order.insert(to.min(self.order.len()), device);
        self.changed();
    }

    /// The cursor is to cross on this side. The other end of the way turns with
    /// it, so that the cursor always goes on in the direction it has: it would
    /// be lost at the far edge at once if both ends faced the same way. If the
    /// side leads to the other neighbour, they exchange their sides. Only the
    /// PC's owner changes its edges — or the host, who can change them all.
    pub fn set_side(&mut self, pair: usize, end: PairEnd, side: Side) {
        if !self.may_change(pair, end) {
            return;
        }
        self.turn(pair, end, side);
        let other = if end == PairEnd::Left {
            PairEnd::Right
        } else {
            PairEnd::Left
        };
        self.turn(pair, other, side.opposite());
    }

    /// One end, with the exchange of a side that is in use. The end that is
    /// exchanged away turns its own neighbour with it as well.
    fn turn(&mut self, pair: usize, end: PairEnd, side: Side) {
        let ways = self.ways();
        let edge = |pair: usize, end: PairEnd| {
            let [left, right] = ways.get(pair)?.as_ref()?;
            Some(if end == PairEnd::Left { left } else { right })
        };
        let other = match end {
            PairEnd::Left => pair.checked_sub(1).map(|pair| (pair, PairEnd::Right)),
            PairEnd::Right => Some((pair + 1, PairEnd::Left)),
        };
        if let (Some(now), Some((beside, its))) = (edge(pair, end), other)
            && edge(beside, its).is_some_and(|edge| edge.side == side)
        {
            self.choose(beside, its, now.side, Some(now.monitor.clone()));
            let faced = if its == PairEnd::Left {
                PairEnd::Right
            } else {
                PairEnd::Left
            };
            self.choose(beside, faced, now.side.opposite(), None);
        }
        self.choose(pair, end, side, None);
    }

    /// Whether this PC may decide that end: its own PC's always, and every one
    /// of them for the host.
    fn may_change(&self, pair: usize, end: PairEnd) -> bool {
        let place = pair + usize::from(end == PairEnd::Right);
        let Some(device) = self.order.get(place) else {
            return false;
        };
        self.editable && (Some(*device) == self.this_device || self.this_device == self.host)
    }

    /// The cursor is to cross at this screen, on the side it does now.
    pub fn set_monitor(&mut self, pair: usize, end: PairEnd, monitor: MonitorId) {
        if !self.may_change(pair, end) {
            return;
        }
        let ways = self.ways();
        if let Some(Some([left, right])) = ways.get(pair) {
            let now = if end == PairEnd::Left { left } else { right };
            self.choose(pair, end, now.side, Some(monitor));
        }
    }

    fn choose(&mut self, pair: usize, end: PairEnd, side: Side, monitor: Option<MonitorId>) {
        let place = |i: usize| self.order.get(i).copied();
        let (Some(a), Some(b), true) = (place(pair), place(pair + 1), self.editable) else {
            return;
        };
        let ends = self.ends.entry((a, b)).or_insert_with(usual);
        // The screen is kept for another side, so that choosing first the one and then
        // the other does not lose it. What is already chosen is not a change: else the
        // desk would look edited for ever, without anything ever sent or answered.
        let chosen = Choice {
            side,
            monitor: monitor.or_else(|| ends[end as usize].monitor.clone()),
        };
        if ends[end as usize] == chosen {
            return;
        }
        ends[end as usize] = chosen;
        self.changed();
    }

    fn changed(&mut self) {
        (self.edited, self.tries) = (true, 0);
    }

    fn member(&self, device: DeviceId) -> Option<&DeskMember> {
        self.members.iter().find(|m| m.device == device)
    }

    /// The edges where the cursor crosses between each two neighbours. No edge leads to two
    /// PCs. `None` while one of them has said nothing about its screens.
    fn ways(&self) -> Vec<Option<[EdgeRef; 2]>> {
        let mut taken: Vec<EdgeRef> = Vec::new();
        let pairs = self.order.windows(2).map(|pair| {
            let &[a, b] = pair else {
                return None;
            };
            let [left, right] = self.ends.get(&(a, b)).cloned().unwrap_or_else(usual);
            let way = [self.edge(a, &left, &taken)?, self.edge(b, &right, &taken)?];
            taken.extend(way.clone());
            Some(way)
        });
        pairs.collect()
    }

    /// The edge that comes closest to what was chosen: on that screen, or on the same side
    /// at another one, the main one first; or on another side.
    fn edge(&self, device: DeviceId, choice: &Choice, taken: &[EdgeRef]) -> Option<EdgeRef> {
        let monitors = &self.member(device)?.monitors;
        let edges = free_edges(monitors).into_iter().map(|(side, monitor)| {
            let edge = EdgeRef {
                device,
                monitor: monitor.id.clone(),
                side,
                span: Span::FULL,
            };
            let rank = (
                side != choice.side,
                choice.monitor.as_ref() != Some(&monitor.id),
                SIDES.iter().position(|other| *other == side),
                !is_main(monitors, monitor),
                -length(monitor, side),
            );
            (rank, edge)
        });
        let edges = edges.filter(|(_, edge)| !taken.contains(edge));
        edges.min_by_key(|(rank, _)| *rank).map(|(_, edge)| edge)
    }

    /// The desk as a layout. PCs that are not here keep their places as long as there is
    /// room for them, and ways between the same two their numbers.
    fn layout(&self) -> Layout {
        let mut places = self.order.clone();
        let old = read(&self.base).0;
        for (i, device) in old.iter().enumerate() {
            if places.len() == MAX_ROOM_DEVICES || places.contains(device) {
                continue;
            }
            let before = old[..i].iter().rev();
            let before = before.filter_map(|one| places.iter().position(|other| other == one));
            let at = before.map(|i| i + 1).next().unwrap_or(0);
            places.insert(at, *device);
        }
        let point = |(i, device): (usize, DeviceId)| {
            let x = i as f32 * STEP;
            (device, DiagramPoint { x, y: 0.0 })
        };
        let mut layout = Layout {
            revision: self.base.revision,
            links: Vec::new(),
            positions: places.into_iter().enumerate().map(point).collect(),
        };
        let mut next = self.base.next_link_id().0;
        for (pair, way) in self.order.windows(2).zip(self.ways()) {
            let joined = |link: &&Link| {
                let ends = [link.a.device, link.b.device];
                pair.iter().all(|device| ends.contains(device))
            };
            let old = self.base.links.iter().find(joined);
            let Some([a, b]) = way else {
                layout.links.extend(old.cloned());
                continue;
            };
            let id = old.map_or(LinkId(next), |link| link.id);
            next = next.saturating_add(u32::from(old.is_none()).into());
            let direction = Direction::Both;
            layout.links.push(Link {
                id,
                a,
                b,
                direction,
            });
        }
        layout
    }

    /// All of it, to look at.
    pub fn view(&self) -> DeskView {
        let ways = self.ways();
        let used: Vec<&EdgeRef> = ways.iter().flatten().flatten().collect();
        let members = self.order.iter().filter_map(|device| self.member(*device));
        let pcs = members.map(|member| DeskPc {
            device: member.device,
            name: member.name.clone(),
            online: member.online,
            is_self: Some(member.device) == self.this_device,
            monitors: monitor_views(member, &used),
            size: size_together(&member.monitors),
            resolutions: resolutions(&member.monitors),
        });
        let ways = ways.iter().enumerate();
        let crossings = ways.filter_map(|(pair, way)| {
            let [left, right] = way.as_ref()?;
            let active = self.base.links.iter().any(|link| joins(link, left, right));
            let (left, right) = (self.end_view(left)?, self.end_view(right)?);
            let about = format!(
                "Between the {} edge of {} and the {} edge of {}",
                side_name(left.side),
                left.name,
                side_name(right.side),
                right.name
            );
            Some(Crossing {
                pair,
                left,
                right,
                active,
                about,
            })
        });
        let host = self.host.filter(|_| !self.editable);
        DeskView {
            editable: self.editable,
            host: host.and_then(|host| Some(self.member(host)?.name.clone())),
            pcs: pcs.collect(),
            crossings: crossings.collect(),
        }
    }

    fn end_view(&self, edge: &EdgeRef) -> Option<EndView> {
        let member = self.member(edge.device)?;
        let monitors = member.monitors.iter().enumerate();
        let free = free_edges(&member.monitors);
        let monitors = monitors.filter(|(_, monitor)| {
            free.iter()
                .any(|(side, other)| (*side, &other.id) == (edge.side, &monitor.id))
        });
        let name =
            |(i, monitor): (usize, &Monitor)| (monitor.id.clone(), format!("Screen {}", i + 1));
        let monitors: Vec<_> = monitors.map(name).collect();
        let own = Some(edge.device) == self.this_device;
        let hosts = self.this_device == self.host;
        let why_not = if self.editable && (own || hosts) {
            None
        } else if self.editable {
            Some(format!(
                "Only {} itself changes this edge — or the host",
                member.name
            ))
        } else {
            Some("The layout can be changed on the host".to_owned())
        };
        Some(EndView {
            name: member.name.clone(),
            side: edge.side,
            monitor: edge.monitor.clone(),
            monitors: if monitors.len() > 1 {
                monitors
            } else {
                Vec::new()
            },
            why_not,
        })
    }
}

/// The PCs of a layout from left to right, and the edges between each two neighbours.
#[allow(clippy::type_complexity)]
fn read(layout: &Layout) -> (Vec<DeviceId>, BTreeMap<(DeviceId, DeviceId), [Choice; 2]>) {
    let mut placed: Vec<_> = layout.positions.iter().collect();
    placed.sort_by(|(a, at), (b, bt)| at.x.total_cmp(&bt.x).then_with(|| a.cmp(b)));
    let order: Vec<DeviceId> = placed.into_iter().map(|(device, _)| *device).collect();
    let place = |device: DeviceId| order.iter().position(|other| *other == device);
    let choice = |end: &EdgeRef| Choice {
        side: end.side,
        monitor: Some(end.monitor.clone()),
    };
    let mut ends = BTreeMap::new();
    for link in &layout.links {
        let (left, right) = if place(link.a.device) < place(link.b.device) {
            (&link.a, &link.b)
        } else {
            (&link.b, &link.a)
        };
        // What an older room chose can face both ends the same way or across
        // one another, where the cursor is lost at once. It is mended as it is
        // read, the same everywhere, and is sent when next something changes.
        let mut sides = [choice(left), choice(right)];
        if sides[0].side.opposite() != sides[1].side {
            sides[1].side = sides[0].side.opposite();
        }
        ends.entry((left.device, right.device)).or_insert(sides);
    }
    (order, ends)
}

/// The edges at which no other screen begins, not even at a part of them: there the cursor
/// would go on to that one. The outermost screen on each side always has one.
fn free_edges(monitors: &[Monitor]) -> Vec<(Side, &Monitor)> {
    let edges = outer_edges(DeviceId([0; 32]), monitors).into_iter();
    let whole = edges.filter_map(|edge| {
        let monitor = monitors.iter().find(|m| m.id == edge.monitor)?;
        let all = (0, length(monitor, edge.side));
        ((edge.start, edge.end) == all).then_some((edge.side, monitor))
    });
    whole.collect()
}

fn length(monitor: &Monitor, side: Side) -> i32 {
    match side {
        Side::Left | Side::Right => monitor.rect.height(),
        Side::Top | Side::Bottom => monitor.rect.width(),
    }
}

/// Whether it is the main one, or the first when none is.
fn is_main(monitors: &[Monitor], monitor: &Monitor) -> bool {
    let mut valid = monitors.iter().filter(|m| m.rect.is_valid());
    let main = valid.clone().find(|m| m.primary).or_else(|| valid.next());
    main.is_some_and(|main| main.id == monitor.id)
}

/// The edge of a screen, in words.
fn side_name(side: Side) -> &'static str {
    match side {
        Side::Left => "left",
        Side::Right => "right",
        Side::Top => "upper",
        Side::Bottom => "lower",
    }
}

/// The box around all screens: left, top, width and height in pixels.
fn frame(monitors: &[Monitor]) -> Option<(i32, i32, i32, i32)> {
    let valid = || monitors.iter().map(|m| &m.rect).filter(|r| r.is_valid());
    let (left, top) = (
        valid().map(|r| r.left).min()?,
        valid().map(|r| r.top).min()?,
    );
    let (right, bottom) = (
        valid().map(|r| r.right).max()?,
        valid().map(|r| r.bottom).max()?,
    );
    Some((left, top, right - left, bottom - top))
}

fn monitor_views(member: &DeskMember, used: &[&EdgeRef]) -> Vec<MonitorView> {
    let Some((left, top, w, h)) = frame(&member.monitors) else {
        return Vec::new();
    };
    let part = |px: i32, of: i32| px as f32 / of as f32;
    let valid = member.monitors.iter().enumerate();
    let valid = valid.filter(|(_, m)| m.rect.is_valid());
    let views = valid.map(|(i, m)| {
        let used = used.iter();
        let used = used.filter(|edge| edge.device == member.device && edge.monitor == m.id);
        MonitorView {
            number: i + 1,
            is_main: is_main(&member.monitors, m),
            x: part(m.rect.left - left, w),
            y: part(m.rect.top - top, h),
            w: part(m.rect.width(), w),
            h: part(m.rect.height(), h),
            used: used.map(|edge| edge.side).collect(),
        }
    });
    views.collect()
}

/// How large all screens of a PC are together, in pixels at 100 %. That is what counts on
/// the desk: a small screen with many pixels is still a small one.
fn size_together(monitors: &[Monitor]) -> (f32, f32) {
    let main = monitors.iter().find(|m| is_main(monitors, m));
    let scale = main.map_or(100, |m| m.scale_percent.max(50));
    let (_, _, w, h) = frame(monitors).unwrap_or((0, 0, 1_920, 1_080));
    let side = |px: i32| px as f32 * 100.0 / f32::from(scale);
    (side(w), side(h))
}

/// The screens' resolutions for people: `"2560 × 1600"`, several joined with " + ".
/// Empty until a PC has said what screens it has.
fn resolutions(monitors: &[Monitor]) -> String {
    let each = monitors.iter().map(|m| {
        let (w, h) = (m.rect.right - m.rect.left, m.rect.bottom - m.rect.top);
        format!("{w} × {h}")
    });
    let each: Vec<String> = each.collect();
    each.join(" + ")
}

/// Whether `link` joins exactly these two edges, in either order.
fn joins(link: &Link, a: &EdgeRef, b: &EdgeRef) -> bool {
    link.direction == Direction::Both
        && ((&link.a, &link.b) == (a, b) || (&link.a, &link.b) == (b, a))
}

#[cfg(test)]
mod tests;
