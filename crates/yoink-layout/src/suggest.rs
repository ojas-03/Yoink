//! Placement helpers for the layout editor: automatic placement of a
//! newly joined device ([`suggest_position`]) and the "suggest links"
//! action ([`suggest_links`]).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::types::{
    DeviceId, DiagramPoint, DiagramRect, Direction, DisplayMap, EdgeRef, Layout, Link, LinkId,
    Monitor, MonitorId, PxRect, Side, Span,
};

/// Horizontal distance placed between the rightmost positioned node and
/// a newly suggested position, in diagram units.
pub const AUTO_PLACE_GAP: f32 = 40.0;

/// Where a newly joined device is placed in the diagram: `AUTO_PLACE_GAP`
/// to the right of the rightmost positioned node, at that node's `y`.
///
/// Node extents are not known here — the editor owns sizes, this crate
/// only sees positions — so "right of" means the maximum `x` of any
/// positioned node plus the gap. A wide rightmost node may visually
/// overlap the suggestion; the editor adjusts. An empty map yields the
/// origin `(0, 0)`. Deterministic: on equal `x`, the first node in
/// `BTreeMap` order (the lowest `DeviceId`) wins, and `NaN` coordinates
/// compare by `f32::total_cmp`.
pub fn suggest_position(positions: &BTreeMap<DeviceId, DiagramPoint>) -> DiagramPoint {
    // The first node in BTreeMap order (lowest DeviceId) wins x ties:
    // the fold only replaces the best point on a strictly larger x.
    let mut best: Option<DiagramPoint> = None;
    for point in positions.values() {
        let better = match best {
            Some(b) => point.x.total_cmp(&b.x).is_gt(),
            None => true,
        };
        if better {
            best = Some(*point);
        }
    }
    match best {
        Some(p) => DiagramPoint {
            x: p.x + AUTO_PLACE_GAP,
            y: p.y,
        },
        None => DiagramPoint { x: 0.0, y: 0.0 },
    }
}

/// Outgoing spans already taken on each edge, keyed the same way
/// `validate` groups them: `(device, monitor, side)`. A `Both` link
/// makes both ends outgoing; an `AToB` link only its `a` end.
type UsedEdges = BTreeMap<(DeviceId, MonitorId, Side), Vec<Span>>;

/// A node rect with `f64` edges, so distance and direction comparisons
/// are stable under `f64::total_cmp`.
#[derive(Debug, Clone, Copy)]
struct RectF {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl RectF {
    fn from_diagram(rect: &DiagramRect) -> Self {
        let left = f64::from(rect.origin.x);
        let top = f64::from(rect.origin.y);
        RectF {
            left,
            top,
            right: left + f64::from(rect.size.w),
            bottom: top + f64::from(rect.size.h),
        }
    }

    /// Separation along x: 0 when the rects overlap horizontally.
    fn gap_x(&self, other: &Self) -> f64 {
        (other.left - self.right)
            .max(self.left - other.right)
            .max(0.0)
    }

    /// Separation along y: 0 when the rects overlap vertically.
    fn gap_y(&self, other: &Self) -> f64 {
        (other.top - self.bottom)
            .max(self.top - other.bottom)
            .max(0.0)
    }

    /// Distance between the closest points of the two rects; 0 when
    /// they touch or overlap.
    fn gap(&self, other: &Self) -> f64 {
        self.gap_x(other).hypot(self.gap_y(other))
    }

    fn center_x(&self) -> f64 {
        (self.left + self.right) * 0.5
    }

    fn center_y(&self) -> f64 {
        (self.top + self.bottom) * 0.5
    }
}

/// A node's diagram-space geometry plus the scale that maps the
/// device's monitor pixels onto diagram units, one factor per axis.
/// The node rect is assumed to be the monitor union scaled uniformly,
/// which is how the editor builds it.
#[derive(Debug, Clone, Copy)]
struct NodeGeom {
    rect: RectF,
    /// Diagram units per pixel along x.
    sx: f64,
    /// Diagram units per pixel along y.
    sy: f64,
    /// Left edge of the monitor union, physical pixels.
    union_left: i64,
    /// Top edge of the monitor union, physical pixels.
    union_top: i64,
}

impl NodeGeom {
    /// `None` when the device has no monitors with positive area, so
    /// there is no union to scale into the node.
    fn new(rect: &DiagramRect, monitors: &[Monitor]) -> Option<Self> {
        let mut l = i64::MAX;
        let mut t = i64::MAX;
        let mut r = i64::MIN;
        let mut b = i64::MIN;
        for m in monitors {
            l = l.min(i64::from(m.rect.left));
            t = t.min(i64::from(m.rect.top));
            r = r.max(i64::from(m.rect.right));
            b = b.max(i64::from(m.rect.bottom));
        }
        if r <= l || b <= t {
            return None;
        }
        Some(NodeGeom {
            rect: RectF::from_diagram(rect),
            sx: f64::from(rect.size.w) / (r - l) as f64,
            sy: f64::from(rect.size.h) / (b - t) as f64,
            union_left: l,
            union_top: t,
        })
    }
}

/// One outer run of a monitor edge: the part no sibling monitor is
/// adjacent to, projected into diagram space.
#[derive(Debug, Clone, Copy)]
struct Seg {
    /// Index into the device's monitor list.
    monitor: usize,
    /// Start offset along the edge, physical pixels (0 = top for
    /// left/right edges, left for top/bottom edges).
    start_px: i64,
    /// End offset along the edge, exclusive.
    end_px: i64,
    /// Full edge length in physical pixels (monitor height or width).
    edge_len: i64,
    /// Diagram-space interval of the run along the edge axis.
    axis_lo: f64,
    axis_hi: f64,
    /// Diagram-space coordinate of the edge, perpendicular to it.
    perp: f64,
    /// Diagram units per pixel along the edge axis (`sy` for left/right
    /// edges, `sx` for top/bottom).
    axis_scale: f64,
}

/// One device's candidacy for one side: its monitors, geometry and the
/// side facing the other device.
struct EdgeSide<'a> {
    device: DeviceId,
    monitors: &'a [Monitor],
    geom: &'a NodeGeom,
    side: Side,
}

/// The edge's pixel range along its own axis.
fn edge_range(rect: &PxRect, side: Side) -> (i64, i64) {
    match side {
        Side::Left | Side::Right => (i64::from(rect.top), i64::from(rect.bottom)),
        Side::Top | Side::Bottom => (i64::from(rect.left), i64::from(rect.right)),
    }
}

/// Pixel ranges of `monitors[idx]`'s `side` edge that are *outer*: no
/// other monitor of the same device is adjacent there. This is the same
/// adjacency rule `validate` applies to link spans — the sibling's
/// opposing edge coincides exactly and the ranges overlap; touching at
/// a single point does not count. Returned as offsets from the edge
/// start (top for left/right, left for top/bottom), sorted, disjoint
/// and non-empty.
fn outer_segments(monitors: &[Monitor], idx: usize, side: Side) -> Vec<(i64, i64)> {
    let rect = monitors[idx].rect;
    let (edge_lo, edge_hi) = edge_range(&rect, side);
    if edge_hi <= edge_lo {
        return Vec::new();
    }
    let mut free = vec![(0i64, edge_hi - edge_lo)];
    for (j, other) in monitors.iter().enumerate() {
        if j == idx {
            continue;
        }
        let o = other.rect;
        let coincides = match side {
            Side::Left => o.right == rect.left,
            Side::Right => o.left == rect.right,
            Side::Top => o.bottom == rect.top,
            Side::Bottom => o.top == rect.bottom,
        };
        if !coincides {
            continue;
        }
        let (o_lo, o_hi) = edge_range(&o, side);
        // The sibling's range in edge-offset coordinates.
        let (o_lo, o_hi) = (o_lo - edge_lo, o_hi - edge_lo);
        let mut next = Vec::with_capacity(free.len());
        for (a, b) in free {
            if o_hi <= a || o_lo >= b {
                next.push((a, b));
                continue;
            }
            if a < o_lo {
                next.push((a, o_lo.min(b)));
            }
            if o_hi < b {
                next.push((o_hi.max(a), b));
            }
        }
        free = next;
    }
    free
}

/// Every outer segment of `side` across `monitors`, in monitor order
/// then pixel order — the deterministic iteration `choose_edges` needs.
fn side_segments(monitors: &[Monitor], geom: &NodeGeom, side: Side) -> Vec<Seg> {
    let mut segs = Vec::new();
    for (i, m) in monitors.iter().enumerate() {
        let edge_len = edge_range(&m.rect, side).1 - edge_range(&m.rect, side).0;
        for (start, end) in outer_segments(monitors, i, side) {
            let (lo, hi, perp, axis_scale) = match side {
                Side::Left | Side::Right => {
                    let edge_x = if side == Side::Left {
                        m.rect.left
                    } else {
                        m.rect.right
                    };
                    let lo = geom.rect.top
                        + (i64::from(m.rect.top) - geom.union_top + start) as f64 * geom.sy;
                    let hi = geom.rect.top
                        + (i64::from(m.rect.top) - geom.union_top + end) as f64 * geom.sy;
                    let perp =
                        geom.rect.left + (i64::from(edge_x) - geom.union_left) as f64 * geom.sx;
                    (lo, hi, perp, geom.sy)
                }
                Side::Top | Side::Bottom => {
                    let edge_y = if side == Side::Top {
                        m.rect.top
                    } else {
                        m.rect.bottom
                    };
                    let lo = geom.rect.left
                        + (i64::from(m.rect.left) - geom.union_left + start) as f64 * geom.sx;
                    let hi = geom.rect.left
                        + (i64::from(m.rect.left) - geom.union_left + end) as f64 * geom.sx;
                    let perp =
                        geom.rect.top + (i64::from(edge_y) - geom.union_top) as f64 * geom.sy;
                    (lo, hi, perp, geom.sx)
                }
            };
            segs.push(Seg {
                monitor: i,
                start_px: start,
                end_px: end,
                edge_len,
                axis_lo: lo.min(hi),
                axis_hi: lo.max(hi),
                perp,
                axis_scale,
            });
        }
    }
    segs
}

/// Converts the pixel range `[start, end)` along an edge of `edge_len`
/// pixels into a [`Span`], rounding inward (start up, end down) so the
/// span's own pixel range — the same round-half-up mapping
/// `Span::to_px` applies — stays inside the range. `None` when the
/// range cannot be represented (empty, out of bounds, or collapsing to
/// a single fraction on a very long edge).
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

/// The start pixel on `long`'s edge for a window of `len` pixels,
/// placed so the window's diagram-space interval is centred on
/// `short`'s diagram-space interval and clamped inside `long`. When the
/// node geometry gives no usable scale (zero-size or non-finite node
/// rect), the window is centred inside `long` in pixels instead.
fn window_start(short: &Seg, long: &Seg, len: i64) -> i64 {
    let px_hi = long.end_px - len;
    let scale = long.axis_scale;
    let mid = (short.axis_lo + short.axis_hi) * 0.5;
    let win = len as f64 * scale;
    let d_lo = long.axis_lo;
    let d_hi = long.axis_hi - win;
    if scale.is_finite()
        && scale > 0.0
        && mid.is_finite()
        && d_lo.is_finite()
        && d_hi.is_finite()
        && d_lo <= d_hi
    {
        let start_d = (mid - win * 0.5).clamp(d_lo, d_hi);
        let off = ((start_d - d_lo) / scale).round() as i64;
        (long.start_px + off).clamp(long.start_px, px_hi)
    } else {
        long.start_px + (long.end_px - long.start_px - len) / 2
    }
}

/// The span pair for a facing segment pair. The shorter segment maps
/// its full length onto its edge; the longer segment contributes a
/// window of the same pixel length positioned by [`window_start`], so
/// both spans stay on outer parts and remain valid however the edge
/// lengths differ.
fn pair_spans(u: &Seg, v: &Seg) -> Option<(Span, Span)> {
    let lu = u.end_px - u.start_px;
    let lv = v.end_px - v.start_px;
    if lu <= lv {
        let su = px_to_span(u.start_px, u.end_px, u.edge_len)?;
        let w0 = window_start(u, v, lu);
        let sv = px_to_span(w0, w0 + lu, v.edge_len)?;
        Some((su, sv))
    } else {
        let sv = px_to_span(v.start_px, v.end_px, v.edge_len)?;
        let w0 = window_start(v, u, lv);
        let su = px_to_span(w0, w0 + lv, u.edge_len)?;
        Some((su, sv))
    }
}

/// Ordering of a facing segment pair: more diagram-space overlap along
/// the edge axis is better, then a smaller perpendicular gap, then a
/// smaller midpoint distance.
fn score_cmp(a: &(f64, f64, f64), b: &(f64, f64, f64)) -> Ordering {
    b.0.total_cmp(&a.0)
        .then_with(|| a.1.total_cmp(&b.1))
        .then_with(|| a.2.total_cmp(&b.2))
}

/// (diagram-space overlap, perpendicular gap, midpoint gap) of two
/// facing segments on opposite sides.
fn pair_score(u: &Seg, v: &Seg) -> (f64, f64, f64) {
    let overlap = (u.axis_hi.min(v.axis_hi) - u.axis_lo.max(v.axis_lo)).max(0.0);
    let perp = (v.perp - u.perp).abs();
    let mid = ((u.axis_lo + u.axis_hi) - (v.axis_lo + v.axis_hi)).abs() * 0.5;
    (overlap, perp, mid)
}

/// Whether `span` would overlap a span already taken as outgoing on the
/// same `(device, monitor, side)` edge — the `OverlappingSpans` rule.
fn edge_taken(
    used: &UsedEdges,
    device: DeviceId,
    monitor: &MonitorId,
    side: Side,
    span: Span,
) -> bool {
    used.get(&(device, monitor.clone(), side))
        .is_some_and(|spans| spans.iter().any(|s| s.overlaps(&span)))
}

/// The best facing pair of outer segments for `u`'s and `v`'s opposing
/// sides, or `None` when no segment pair yields valid, non-overlapping
/// spans. A pair is skipped when its span cannot be represented or
/// would overlap an existing outgoing span on the same edge. Strict
/// improvement plus the fixed iteration order (monitor list order, then
/// pixel order) keeps the pick deterministic.
fn choose_edges(
    u: &EdgeSide<'_>,
    v: &EdgeSide<'_>,
    used: &UsedEdges,
) -> Option<(EdgeRef, EdgeRef)> {
    let u_segs = side_segments(u.monitors, u.geom, u.side);
    let v_segs = side_segments(v.monitors, v.geom, v.side);
    let mut best: Option<(EdgeRef, EdgeRef)> = None;
    let mut best_score: Option<(f64, f64, f64)> = None;
    for su in &u_segs {
        for sv in &v_segs {
            let score = pair_score(su, sv);
            if best_score.is_some_and(|b| !score_cmp(&score, &b).is_lt()) {
                continue;
            }
            let Some((su_span, sv_span)) = pair_spans(su, sv) else {
                continue;
            };
            let u_mon = &u.monitors[su.monitor];
            let v_mon = &v.monitors[sv.monitor];
            if edge_taken(used, u.device, &u_mon.id, u.side, su_span)
                || edge_taken(used, v.device, &v_mon.id, v.side, sv_span)
            {
                continue;
            }
            best_score = Some(score);
            best = Some((
                EdgeRef {
                    device: u.device,
                    monitor: u_mon.id.clone(),
                    side: u.side,
                    span: su_span,
                },
                EdgeRef {
                    device: v.device,
                    monitor: v_mon.id.clone(),
                    side: v.side,
                    span: sv_span,
                },
            ));
        }
    }
    best
}

/// The opposing side pair matching `v`'s placement relative to `u`: the
/// axis with the larger rect separation wins (right of → right↔left,
/// below → bottom↔top), with the horizontal axis chosen on ties —
/// including fully overlapping rects. The direction within the axis
/// comes from the node centres, so an exactly level pair defaults to
/// `v` being right of `u`.
fn facing_sides(u: &RectF, v: &RectF) -> (Side, Side) {
    if u.gap_x(v).total_cmp(&u.gap_y(v)) != Ordering::Less {
        if v.center_x() >= u.center_x() {
            (Side::Right, Side::Left)
        } else {
            (Side::Left, Side::Right)
        }
    } else if v.center_y() >= u.center_y() {
        (Side::Bottom, Side::Top)
    } else {
        (Side::Top, Side::Bottom)
    }
}

/// The unordered pair key for deduplicating link suggestions.
fn pair_key(a: DeviceId, b: DeviceId) -> (DeviceId, DeviceId) {
    if a <= b { (a, b) } else { (b, a) }
}

/// The lowest link id at or above `start` not present in `used`.
/// `None` when the id space is exhausted at `u64::MAX` — allocation can
/// never panic or wrap.
fn free_link_id(used: &BTreeSet<u64>, start: u64) -> Option<LinkId> {
    let mut id = start;
    while used.contains(&id) {
        id = id.checked_add(1)?;
    }
    Some(LinkId(id))
}

/// Proposes full-span [`Direction::Both`] links between each unlinked
/// device and the device nearest to it by diagram position, pairing the
/// closest opposing *outer* edges (the parts of a monitor edge no
/// sibling monitor is adjacent to — the same rule `validate` uses).
///
/// A device counts as unlinked when no existing link names it on either
/// end. For each unlinked device, in [`DeviceId`] order:
///
/// - it must have an entry in `layout.positions` and a `node_rect` —
///   devices that cannot be placed get no suggestion;
/// - its nearest other device is found by the gap between node rects
///   (Euclidean distance between closest points); that device may be
///   linked or unlinked, and only the unlinked device receives a
///   suggestion;
/// - if the pair is already linked — by an existing link or an earlier
///   suggestion — it is skipped, so an existing link is never
///   duplicated and each unlinked device yields at most one link;
/// - the side pair matches the relative placement (device to the right
///   → right↔left, below → bottom↔top; a diagonal placement picks the
///   axis with the larger separation, ties favouring horizontal);
/// - among the facing outer segments, the pair with the largest
///   diagram-space overlap along the edge axis wins, then the smallest
///   perpendicular gap, then the smallest midpoint distance;
/// - the shorter segment maps its full length onto its edge; the longer
///   edge contributes a window of the same pixel length centred on the
///   shorter segment's diagram-space interval (centred inside the
///   segment itself when the node scale is unusable);
/// - a segment pair whose span would overlap an existing outgoing span
///   on the same edge is skipped, so suggestions never introduce an
///   `OverlappingSpans` violation.
///
/// New link ids continue `layout.next_link_id()` upward, skipping ids
/// already taken. Deterministic: all ties break by `DeviceId` order,
/// monitor order, then pixel order, and `f64::total_cmp` makes float
/// comparisons total. The result is sorted by [`LinkId`].
///
/// Node extents in diagram space come from monitor rects × the editor's
/// node scale; `node_rect` is supplied by the caller so `yoink-layout`
/// stays UI-free.
pub fn suggest_links(
    displays: &DisplayMap,
    layout: &Layout,
    node_rect: impl Fn(&DeviceId) -> Option<DiagramRect>,
) -> Vec<Link> {
    // Devices and unordered pairs already covered by a link; emitted
    // suggestions are added so two unlinked devices can never be
    // suggested the same pair twice.
    let mut linked: BTreeSet<DeviceId> = BTreeSet::new();
    let mut covered: BTreeSet<(DeviceId, DeviceId)> = BTreeSet::new();
    let mut used: UsedEdges = BTreeMap::new();
    for link in &layout.links {
        linked.insert(link.a.device);
        linked.insert(link.b.device);
        covered.insert(pair_key(link.a.device, link.b.device));
        used.entry((link.a.device, link.a.monitor.clone(), link.a.side))
            .or_default()
            .push(link.a.span);
        if link.direction == Direction::Both {
            used.entry((link.b.device, link.b.monitor.clone(), link.b.side))
                .or_default()
                .push(link.b.span);
        }
    }

    let mut used_ids: BTreeSet<u64> = layout.links.iter().map(|l| l.id.0).collect();
    let mut next_id = layout.next_link_id().0;
    let mut out = Vec::new();

    for (u, _) in displays.iter() {
        if linked.contains(u) || !layout.positions.contains_key(u) {
            continue;
        }
        let Some(u_rect) = node_rect(u) else {
            continue;
        };
        let u_bounds = RectF::from_diagram(&u_rect);

        // Nearest other device by node-rect gap; distance ties take the
        // lower DeviceId.
        let mut nearest: Option<(f64, DeviceId, DiagramRect)> = None;
        for (v, _) in displays.iter() {
            if v == u || !layout.positions.contains_key(v) {
                continue;
            }
            let Some(v_rect) = node_rect(v) else {
                continue;
            };
            let gap = u_bounds.gap(&RectF::from_diagram(&v_rect));
            let better = match &nearest {
                None => true,
                Some((best_gap, best_id, _)) => {
                    gap.total_cmp(best_gap).is_lt()
                        || (gap.total_cmp(best_gap).is_eq() && *v < *best_id)
                }
            };
            if better {
                nearest = Some((gap, *v, v_rect));
            }
        }
        let Some((_, v, v_rect)) = nearest else {
            continue;
        };
        if covered.contains(&pair_key(*u, v)) {
            continue;
        }

        let (Some(u_monitors), Some(v_monitors)) = (displays.get(u), displays.get(&v)) else {
            continue;
        };
        let (Some(u_geom), Some(v_geom)) = (
            NodeGeom::new(&u_rect, u_monitors),
            NodeGeom::new(&v_rect, v_monitors),
        ) else {
            continue;
        };

        let (side_u, side_v) = facing_sides(&u_bounds, &RectF::from_diagram(&v_rect));
        let u_side = EdgeSide {
            device: *u,
            monitors: u_monitors,
            geom: &u_geom,
            side: side_u,
        };
        let v_side = EdgeSide {
            device: v,
            monitors: v_monitors,
            geom: &v_geom,
            side: side_v,
        };
        let Some((a, b)) = choose_edges(&u_side, &v_side, &used) else {
            continue;
        };
        let Some(id) = free_link_id(&used_ids, next_id) else {
            // The id space is exhausted at u64::MAX; no more can be
            // allocated without duplicating.
            break;
        };
        used_ids.insert(id.0);
        next_id = id.0.saturating_add(1);
        covered.insert(pair_key(*u, v));
        used.entry((a.device, a.monitor.clone(), a.side))
            .or_default()
            .push(a.span);
        used.entry((b.device, b.monitor.clone(), b.side))
            .or_default()
            .push(b.span);
        out.push(Link {
            id,
            a,
            b,
            direction: Direction::Both,
        });
    }
    out.sort_by_key(|l| l.id);
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::types::{
        DiagramRect, DiagramSize, Direction, DisplayMap, EdgeRef, Layout, Link, LinkId, Monitor,
        MonitorId, PxRect, Side, Span,
    };
    use crate::validate::{is_valid, validate};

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

    fn display_map(entries: &[(u8, Vec<Monitor>)]) -> DisplayMap {
        let mut map = DisplayMap::new();
        for (dev, mons) in entries {
            map.set(device(*dev), mons.clone());
        }
        map
    }

    fn positioned(entries: &[(u8, f32, f32)]) -> BTreeMap<DeviceId, DiagramPoint> {
        entries
            .iter()
            .map(|&(dev, x, y)| (device(dev), DiagramPoint { x, y }))
            .collect()
    }

    /// Node rects at the layout positions, fixed 100×80 diagram units.
    fn node_rects(layout: &Layout) -> impl Fn(&DeviceId) -> Option<DiagramRect> + '_ {
        |d| {
            layout.positions.get(d).map(|origin| DiagramRect {
                origin: *origin,
                size: DiagramSize { w: 100.0, h: 80.0 },
            })
        }
    }

    /// The suggestions, merged into `layout`, must introduce no fatal
    /// validation errors.
    fn assert_merges_cleanly(layout: &Layout, displays: &DisplayMap, links: &[Link]) {
        let mut merged = layout.clone();
        merged.links.extend(links.iter().cloned());
        let issues = validate(&merged, displays);
        assert!(is_valid(&issues), "fatal issues: {issues:?}");
    }

    #[test]
    fn suggest_position_rightmost_with_gap_empty_map_zero() {
        let mut positions = BTreeMap::new();
        assert_eq!(
            suggest_position(&positions),
            DiagramPoint { x: 0.0, y: 0.0 }
        );

        positions.insert(device(1), DiagramPoint { x: 100.0, y: 10.0 });
        positions.insert(device(2), DiagramPoint { x: 300.0, y: -50.0 });
        positions.insert(device(3), DiagramPoint { x: -20.0, y: 999.0 });

        // Right of the rightmost node (x = 300), keeping that node's y.
        assert_eq!(
            suggest_position(&positions),
            DiagramPoint {
                x: 300.0 + AUTO_PLACE_GAP,
                y: -50.0,
            }
        );

        // Deterministic on ties: same answer however the tie is stored.
        let mut tied = BTreeMap::new();
        tied.insert(device(7), DiagramPoint { x: 300.0, y: 1.0 });
        tied.insert(device(5), DiagramPoint { x: 300.0, y: 2.0 });
        assert_eq!(suggest_position(&tied), suggest_position(&tied));
        assert_eq!(suggest_position(&tied).x, 300.0 + AUTO_PLACE_GAP);
    }

    #[test]
    fn suggest_links_pairs_nearest_opposing_edges() {
        // Two unlinked single-monitor devices side by side.
        let displays = display_map(&[
            (1, vec![monitor("m1", 0, 0, 1920, 1080)]),
            (2, vec![monitor("m1", 0, 0, 1920, 1080)]),
        ]);
        let layout = Layout {
            revision: 1,
            links: vec![],
            positions: positioned(&[(1, 0.0, 0.0), (2, 200.0, 0.0)]),
        };
        let links = suggest_links(&displays, &layout, node_rects(&layout));
        // Exactly one suggestion: device 1's right edge to device 2's
        // left edge (device 2's own pick duplicates the same pair).
        assert_eq!(links.len(), 1);
        let l = &links[0];
        assert_eq!(l.a.device, device(1));
        assert_eq!(l.b.device, device(2));
        assert_eq!(l.a.side, Side::Right);
        assert_eq!(l.b.side, Side::Left);
        assert_eq!(l.direction, Direction::Both);
        // Equal edge lengths: both ends take the full edge.
        assert_eq!(l.a.span, Span::FULL);
        assert_eq!(l.b.span, Span::FULL);
        assert_merges_cleanly(&layout, &displays, &links);

        // Stacked instead: device 2 sits below device 1 → bottom↔top.
        let layout = Layout {
            revision: 1,
            links: vec![],
            positions: positioned(&[(1, 0.0, 0.0), (2, 0.0, 200.0)]),
        };
        let links = suggest_links(&displays, &layout, node_rects(&layout));
        assert_eq!(links.len(), 1);
        let l = &links[0];
        assert_eq!(l.a.device, device(1));
        assert_eq!(l.b.device, device(2));
        assert_eq!(l.a.side, Side::Bottom);
        assert_eq!(l.b.side, Side::Top);
        assert_merges_cleanly(&layout, &displays, &links);

        // Unequal monitor heights: the shorter edge maps fully, the
        // longer edge gets a window of the same pixel length.
        let displays = display_map(&[
            (1, vec![monitor("m1", 0, 0, 1000, 500)]),
            (2, vec![monitor("m1", 0, 0, 2000, 1000)]),
        ]);
        let layout = Layout {
            revision: 1,
            links: vec![],
            positions: positioned(&[(1, 0.0, 0.0), (2, 200.0, 0.0)]),
        };
        let links = suggest_links(&displays, &layout, node_rects(&layout));
        assert_eq!(links.len(), 1);
        let l = &links[0];
        assert_eq!(l.a.side, Side::Right);
        assert_eq!(l.b.side, Side::Left);
        assert_eq!(l.a.span, Span::FULL);
        assert!(l.b.span.is_valid());
        assert!(l.b.span != Span::FULL);
        let (s, e) = l.b.span.to_px(1000);
        assert_eq!(e - s, 500, "window keeps the shorter edge's length");
        assert_merges_cleanly(&layout, &displays, &links);
    }

    #[test]
    fn suggest_links_never_duplicates_and_skips_linked() {
        // Devices 1 and 2 are already linked; device 3 is unlinked.
        let displays = display_map(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 0, 0, 1000, 800)]),
            (3, vec![monitor("m1", 0, 0, 1000, 800)]),
        ]);
        let layout = Layout {
            revision: 4,
            links: vec![Link {
                id: LinkId(5),
                a: EdgeRef {
                    device: device(1),
                    monitor: MonitorId("m1".to_string()),
                    side: Side::Right,
                    span: Span::FULL,
                },
                b: EdgeRef {
                    device: device(2),
                    monitor: MonitorId("m1".to_string()),
                    side: Side::Left,
                    span: Span::FULL,
                },
                direction: Direction::Both,
            }],
            positions: positioned(&[(1, 0.0, 0.0), (2, 200.0, 0.0), (3, 40.0, 200.0)]),
        };
        let links = suggest_links(&displays, &layout, node_rects(&layout));
        // Only the unlinked device 3 gets a suggestion, toward device 1
        // (gap 120 below it; device 2 is ~134 away). The link continues
        // the id sequence from the existing layout.
        assert_eq!(links.len(), 1);
        let l = &links[0];
        assert_eq!(l.id, LinkId(6));
        assert_eq!(l.a.device, device(3));
        assert_eq!(l.b.device, device(1));
        assert_eq!(l.a.side, Side::Top);
        assert_eq!(l.b.side, Side::Bottom);
        assert_eq!(l.direction, Direction::Both);
        assert_merges_cleanly(&layout, &displays, &links);
    }

    #[test]
    fn suggest_links_deterministic_and_bounded() {
        // Four unlinked single-monitor devices in a row; device 5 has no
        // position and device 6 has no node rect, so neither can be
        // suggested or targeted.
        let displays = display_map(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 0, 0, 1000, 800)]),
            (3, vec![monitor("m1", 0, 0, 1000, 800)]),
            (4, vec![monitor("m1", 0, 0, 1000, 800)]),
            (5, vec![monitor("m1", 0, 0, 1000, 800)]),
            (6, vec![monitor("m1", 0, 0, 1000, 800)]),
        ]);
        let layout = Layout {
            revision: 2,
            links: vec![],
            positions: positioned(&[
                (1, 0.0, 0.0),
                (2, 200.0, 0.0),
                (3, 400.0, 0.0),
                (4, 600.0, 0.0),
                (6, 700.0, 0.0),
            ]),
        };
        let rects = |d: &DeviceId| {
            if *d == device(6) {
                return None;
            }
            layout.positions.get(d).map(|origin| DiagramRect {
                origin: *origin,
                size: DiagramSize { w: 100.0, h: 80.0 },
            })
        };
        let first = suggest_links(&displays, &layout, rects);
        let second = suggest_links(&displays, &layout, rects);
        assert_eq!(first, second, "same input must give the same output");

        // At most one suggestion per unlinked device: `a` is always the
        // unlinked device, so all `a` ends are distinct.
        let a_devices: std::collections::BTreeSet<DeviceId> =
            first.iter().map(|l| l.a.device).collect();
        assert_eq!(a_devices.len(), first.len());

        // Ids are unique, sorted, and continue from next_link_id.
        let ids: Vec<LinkId> = first.iter().map(|l| l.id).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "links are returned sorted by LinkId");
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len(), "link ids are unique");
        assert_eq!(ids.first(), Some(&layout.next_link_id()));

        // No suggestion touches devices that cannot be placed (5) or
        // measured (6).
        for l in &first {
            assert!(l.a.device != device(5) && l.b.device != device(5));
            assert!(l.a.device != device(6) && l.b.device != device(6));
        }
        assert_merges_cleanly(&layout, &displays, &first);
    }
}
