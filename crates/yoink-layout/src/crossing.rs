//! Edge-crossing resolution (spec 3.5): which pixels of a monitor's
//! perimeter face open space, which link a pushing cursor crosses, and
//! where the cursor lands on the other device.
//!
//! All geometry is physical pixels in each device's virtual-desktop
//! space and may be negative. Internals compute in `i64` so every device
//! derives identical entry points for the same layout, even for extreme
//! monitor rectangles.

use crate::types::{
    DeviceId, Direction, DisplayMap, EdgeRef, Layout, Link, LinkId, Monitor, MonitorId, PxPoint,
    PxRect, PxVector, Side,
};

/// Pixels placed between the destination edge line and the entry point
/// (spec 3.5): the cursor reappears this far inside the next monitor so
/// it never starts exactly on a boundary.
const ENTRY_INSET_PX: i64 = 2;

/// Half-width, in pixels, of the band in which the cursor counts as
/// sitting on an edge line. The OS reports the last in-bounds pixel
/// while the user keeps pushing, and some pipelines report a pixel just
/// past the line; a few px on either side keeps the trigger stable
/// without letting a mid-monitor cursor cross.
const EDGE_HIT_TOLERANCE_PX: i64 = 4;

/// A run of pixels on one side of one monitor that is "outer": no other
/// monitor of the same device is adjacent to that part of the edge
/// (spec 3.5).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeSegment {
    /// The device that owns the monitor.
    pub device: DeviceId,
    /// The monitor whose edge this is.
    pub monitor: MonitorId,
    /// Which edge of the monitor.
    pub side: Side,
    /// First pixel of the run, measured along the edge: top→bottom for
    /// `Left`/`Right`, left→right for `Top`/`Bottom`. `0` is the edge's
    /// first pixel.
    pub start: i32,
    /// End of the run in the same units as `start`, exclusive.
    pub end: i32,
}

/// A resolved crossing: which link fires and where the cursor ends up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Crossing {
    /// The link the cursor crosses.
    pub link: LinkId,
    /// The device the cursor moves to.
    pub to: DeviceId,
    /// The entry point in `to`'s virtual-desktop space: 2 px inside the
    /// destination edge, clamped to the destination monitor.
    pub entry: PxPoint,
}

/// The outer-edge segments of one device, merged and sorted by
/// `(monitor, side, start)`.
///
/// `monitors` must be the complete monitor list of `device`; `device`
/// only tags the returned segments, because a bare monitor list cannot
/// identify its owner. (Deviation note: spec 3.5 sketches
/// `outer_edges(monitors)` without the `device` parameter, but then
/// [`EdgeSegment::device`] could never carry a truthful value — the
/// monitors alone do not name their device.)
///
/// `start`/`end` are edge offsets: `0` is the top of a vertical edge or
/// the left of a horizontal one; `end` is exclusive, so a full 800 px
/// edge reports `0..800`. Two monitors sharing an edge line are adjacent
/// only where their ranges truly overlap — touching at a point or with a
/// 1 px gap leaves both edges outer.
pub fn outer_edges(device: DeviceId, monitors: &[Monitor]) -> Vec<EdgeSegment> {
    const SIDES: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];
    let mut out = Vec::new();
    for (idx, monitor) in monitors.iter().enumerate() {
        // A degenerate rect has no real perimeter at all.
        if !monitor.rect.is_valid() {
            continue;
        }
        for side in SIDES {
            let (_, origin, len) = edge_frame(&monitor.rect, side);
            if len <= 0 {
                continue;
            }
            // Runs along this edge where another monitor of the same
            // device sits flush against it, in edge-offset units.
            let mut covered: Vec<(i64, i64)> = monitors
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != idx)
                .filter_map(|(_, other)| {
                    let (lo, hi) = covered_range(&monitor.rect, &other.rect, side)?;
                    let lo = (lo - origin).clamp(0, len);
                    let hi = (hi - origin).clamp(0, len);
                    (lo < hi).then_some((lo, hi))
                })
                .collect();
            covered.sort_unstable();
            // The gaps between covered runs are the outer segments;
            // overlapping covers merge as `next` sweeps past them.
            let mut next = 0i64;
            for (lo, hi) in covered {
                if lo > next {
                    out.push(EdgeSegment {
                        device,
                        monitor: monitor.id.clone(),
                        side,
                        start: next as i32,
                        end: lo as i32,
                    });
                }
                next = next.max(hi);
            }
            if next < len {
                out.push(EdgeSegment {
                    device,
                    monitor: monitor.id.clone(),
                    side,
                    start: next as i32,
                    end: len as i32,
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.monitor, a.side, a.start).cmp(&(&b.monitor, b.side, b.start)));
    out
}

/// The outer edge a pointer at `cursor` is being pushed out through by
/// `push`: no other monitor continues there. `None` anywhere else.
pub fn pressed_edge(monitors: &[Monitor], cursor: PxPoint, push: PxVector) -> Option<Side> {
    let sides = [
        (Side::Left, push.dx < 0),
        (Side::Right, push.dx > 0),
        (Side::Top, push.dy < 0),
        (Side::Bottom, push.dy > 0),
    ];
    let mut pushed = sides.into_iter().filter(|(_, out)| *out);
    pushed.find_map(|(side, _)| {
        let at = |rect: &PxRect| {
            let (line, origin, len) = edge_frame(rect, side);
            let (across, along) = match side {
                Side::Left | Side::Right => (cursor.x, cursor.y),
                Side::Top | Side::Bottom => (cursor.y, cursor.x),
            };
            ((i64::from(across) - line).abs() <= EDGE_HIT_TOLERANCE_PX
                && (0..len).contains(&(i64::from(along) - origin)))
            .then_some(i64::from(along))
        };
        let pressed = monitors.iter().any(|m| {
            at(&m.rect).is_some_and(|along| {
                !monitors.iter().any(|other| {
                    covered_range(&m.rect, &other.rect, side)
                        .is_some_and(|(lo, hi)| (lo..hi).contains(&along))
                })
            })
        });
        pressed.then_some(side)
    })
}

/// The links whose end on `device` another of its monitors stands in
/// front of, if only in part: there the cursor moves onto that monitor
/// instead of crossing. Each with its side and the device it leads to.
pub fn obstructed_links(
    layout: &Layout,
    displays: &DisplayMap,
    device: &DeviceId,
) -> Vec<(LinkId, Side, DeviceId)> {
    let monitors = displays.get(device).unwrap_or_default();
    let obstructed = |end: &EdgeRef| {
        monitors.iter().any(|m| {
            m.id == end.monitor
                && monitors.iter().any(|other| {
                    covered_range(&m.rect, &other.rect, end.side).is_some_and(|(lo, hi)| {
                        let (_, origin, len) = edge_frame(&m.rect, end.side);
                        lo.max(origin) < hi.min(origin + len)
                    })
                })
        })
    };
    let ends = |link: &Link| {
        [
            (link.a.clone(), link.b.device),
            (link.b.clone(), link.a.device),
        ]
    };
    layout
        .links
        .iter()
        .flat_map(|link| ends(link).map(|(end, to)| (link.id, end, to)))
        .filter(|(_, end, _)| end.device == *device && obstructed(end))
        .map(|(id, end, to)| (id, end.side, to))
        .collect()
}

/// The fixed coordinate of `rect`'s edge line on `side`, the axis
/// coordinate where edge offset zero sits, and the edge length in
/// pixels. Offsets run top→bottom for `Left`/`Right` and left→right for
/// `Top`/`Bottom`. `i64` throughout so extreme rects cannot overflow.
fn edge_frame(rect: &PxRect, side: Side) -> (i64, i64, i64) {
    match side {
        Side::Left => (rect.left.into(), rect.top.into(), rect.height().into()),
        Side::Right => (rect.right.into(), rect.top.into(), rect.height().into()),
        Side::Top => (rect.top.into(), rect.left.into(), rect.width().into()),
        Side::Bottom => (rect.bottom.into(), rect.left.into(), rect.width().into()),
    }
}

/// The axis range of `this`'s edge on `side` that `other` covers by
/// sitting flush against it: `Some((lo, hi))` in absolute axis
/// coordinates when `other` shares the edge line, else `None`. Ranges
/// are half-open, so monitors touching the edge at a single point cover
/// nothing — the same adjacency rule `validate` uses.
fn covered_range(this: &PxRect, other: &PxRect, side: Side) -> Option<(i64, i64)> {
    let (shares_line, lo, hi) = match side {
        Side::Left => (other.right == this.left, other.top, other.bottom),
        Side::Right => (other.left == this.right, other.top, other.bottom),
        Side::Top => (other.bottom == this.top, other.left, other.right),
        Side::Bottom => (other.top == this.bottom, other.left, other.right),
    };
    shares_line.then_some((lo.into(), hi.into()))
}

/// Where the cursor lands if it pushes `push` out of `cursor` on device
/// `from`.
///
/// The cursor must sit on a linked outer span: within
/// [`EDGE_HIT_TOLERANCE_PX`] of the edge line and inside the span's
/// pixel range, at a point no other monitor of `from` covers. `push`
/// must have a non-zero component through that edge's outward normal.
/// Entry maps the cursor's fraction inside the source span to the same
/// fraction of the destination span, then lands 2 px inside the
/// destination monitor's edge and is clamped to that monitor (spec 3.5).
/// One-way links resolve only a→b. Broken links — an end naming a device
/// or monitor absent from `displays`, the same check [`validate`]
/// reports — never resolve, nor do links joining a device to itself. At
/// a corner shared by two linked edges, the side whose outward normal
/// best matches `push` wins; equal scores keep the earlier link in
/// `layout.links` order so every device resolves identically.
///
/// [`validate`]: crate::validate::validate
pub fn resolve_crossing(
    layout: &Layout,
    displays: &DisplayMap,
    from: &DeviceId,
    cursor: PxPoint,
    push: PxVector,
) -> Option<Crossing> {
    let monitors = displays.get(from)?;
    // (outward score, link, to, entry) of the best candidate so far.
    let mut best: Option<(i64, LinkId, DeviceId, PxPoint)> = None;

    for link in &layout.links {
        // The end the cursor leaves from. One-way links may only source
        // a crossing at their `a` end (spec 3.5).
        let (src, dst) = match link.direction {
            Direction::AToB | Direction::Both if link.a.device == *from => (&link.a, &link.b),
            Direction::Both if link.b.device == *from => (&link.b, &link.a),
            _ => continue,
        };
        // A link joining `from` to itself is no crossing (validation
        // rejects it anyway).
        if dst.device == *from {
            continue;
        }
        // Broken links never resolve: the same missing-end check
        // `validate` makes — both ends must name a present device and a
        // present monitor on it.
        let Some(src_idx) = monitors.iter().position(|m| m.id == src.monitor) else {
            continue;
        };
        let Some(dst_monitors) = displays.get(&dst.device) else {
            continue;
        };
        let Some(dst_monitor) = dst_monitors.iter().find(|m| m.id == dst.monitor) else {
            continue;
        };
        let src_monitor = &monitors[src_idx];
        // Degenerate monitors have no edge to cross or land on (and
        // would make the clamp below panic).
        if !src_monitor.rect.is_valid() || !dst_monitor.rect.is_valid() {
            continue;
        }

        // The push must have a non-zero component through the edge's
        // outward normal; that component doubles as the score that
        // picks a side at a shared corner.
        let outward = match src.side {
            Side::Left => -i64::from(push.dx),
            Side::Right => i64::from(push.dx),
            Side::Top => -i64::from(push.dy),
            Side::Bottom => i64::from(push.dy),
        };
        if outward <= 0 {
            continue;
        }

        // The cursor must sit within the tolerance band of the edge
        // line and inside the source span's pixel range along it.
        let (line, origin, edge_len) = edge_frame(&src_monitor.rect, src.side);
        if edge_len <= 0 {
            continue;
        }
        let perpendicular = match src.side {
            Side::Left | Side::Right => i64::from(cursor.x),
            Side::Top | Side::Bottom => i64::from(cursor.y),
        } - line;
        if perpendicular.abs() > EDGE_HIT_TOLERANCE_PX {
            continue;
        }
        let along = match src.side {
            Side::Left | Side::Right => i64::from(cursor.y),
            Side::Top | Side::Bottom => i64::from(cursor.x),
        } - origin;
        // `edge_len` came from an `i32` extent, so the cast is exact.
        let (s0, s1) = src.span.to_px(edge_len as i32);
        let (s0, s1) = (i64::from(s0), i64::from(s1));
        // The span covers half-open [s0, s1), like the `end`-exclusive
        // segments `outer_edges` emits: offset `len` is past the last
        // physical row/column, so the far corner belongs to neither
        // edge. `PxRect::contains` is inclusive, so the corner can still
        // read as "inside" the rect — the edge ranges here decide.
        if s1 <= s0 || along < s0 || along >= s1 {
            continue;
        }
        // The cursor's spot must be outer: no other monitor of `from`
        // may cover it. Coverage is half-open, so the far corner pixel
        // stays reachable.
        let at = origin + along;
        let covered = monitors.iter().enumerate().any(|(i, m)| {
            i != src_idx
                && covered_range(&src_monitor.rect, &m.rect, src.side)
                    .is_some_and(|(lo, hi)| lo <= at && at < hi)
        });
        if covered {
            continue;
        }

        // Entry: the cursor's fraction inside the source span maps to
        // the same fraction of the destination span (spec 3.5), rounded
        // half-up in `i64` like `Span::to_px` so every device computes
        // the same pixel.
        let (_, dst_origin, dst_edge_len) = edge_frame(&dst_monitor.rect, dst.side);
        let (d0, d1) = dst.span.to_px(dst_edge_len as i32);
        let (d0, d1) = (i64::from(d0), i64::from(d1));
        let dst_len = d1 - d0;
        if dst_len <= 0 {
            continue;
        }
        let src_len = s1 - s0;
        let offset = d0 + ((along - s0) * dst_len + src_len / 2) / src_len;
        let rect = &dst_monitor.rect;
        let (x, y) = match dst.side {
            Side::Left => (i64::from(rect.left) + ENTRY_INSET_PX, dst_origin + offset),
            Side::Right => (i64::from(rect.right) - ENTRY_INSET_PX, dst_origin + offset),
            Side::Top => (dst_origin + offset, i64::from(rect.top) + ENTRY_INSET_PX),
            Side::Bottom => (dst_origin + offset, i64::from(rect.bottom) - ENTRY_INSET_PX),
        };
        // Clamped to the destination monitor: the inset alone can exceed
        // a monitor narrower than 2 px.
        let entry = PxPoint {
            x: x.clamp(i64::from(rect.left), i64::from(rect.right)) as i32,
            y: y.clamp(i64::from(rect.top), i64::from(rect.bottom)) as i32,
        };

        // At a corner shared by two linked edges the side whose outward
        // normal best matches `push` wins; equal scores keep the earlier
        // link in `links` order so every device resolves identically.
        if best.is_none_or(|(score, ..)| outward > score) {
            best = Some((outward, link.id, dst.device, entry));
        }
    }
    best.map(|(_, link, to, entry)| Crossing { link, to, entry })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::BTreeMap;
    use std::fmt;

    use proptest::prelude::*;
    use serde::{Serialize, de::DeserializeOwned};

    use super::*;
    use crate::types::Span;

    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    fn monitor(id: &str, left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
        scaled_monitor(id, left, top, right, bottom, 100)
    }

    fn scaled_monitor(
        id: &str,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        scale_percent: u16,
    ) -> Monitor {
        Monitor {
            id: MonitorId(id.to_string()),
            rect: PxRect {
                left,
                top,
                right,
                bottom,
            },
            scale_percent,
            primary: false,
        }
    }

    fn displays(entries: &[(u8, Vec<Monitor>)]) -> DisplayMap {
        let mut map = DisplayMap::new();
        for (dev, mons) in entries {
            map.set(device(*dev), mons.clone());
        }
        map
    }

    /// Two single-monitor devices, far apart, both 1000x800.
    fn two_devices() -> DisplayMap {
        displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 5000, 0, 6000, 800)]),
        ])
    }

    fn edge(dev: u8, mon: &str, side: Side, span: Span) -> EdgeRef {
        EdgeRef {
            device: device(dev),
            monitor: MonitorId(mon.to_string()),
            side,
            span,
        }
    }

    fn link(id: u64, a: EdgeRef, b: EdgeRef, direction: Direction) -> Link {
        Link {
            id: LinkId(id),
            a,
            b,
            direction,
        }
    }

    fn layout_with(links: Vec<Link>) -> Layout {
        Layout {
            revision: 1,
            links,
            positions: BTreeMap::new(),
        }
    }

    fn seg(dev: u8, mon: &str, side: Side, start: i32, end: i32) -> EdgeSegment {
        EdgeSegment {
            device: device(dev),
            monitor: MonitorId(mon.to_string()),
            side,
            start,
            end,
        }
    }

    /// Resolve on device `dev` from `cursor` with `push`.
    fn cross(
        layout: &Layout,
        displays: &DisplayMap,
        dev: u8,
        cursor: (i32, i32),
        push: (i32, i32),
    ) -> Option<Crossing> {
        resolve_crossing(
            layout,
            displays,
            &device(dev),
            PxPoint {
                x: cursor.0,
                y: cursor.1,
            },
            PxVector {
                dx: push.0,
                dy: push.1,
            },
        )
    }

    /// Postcard and JSON round-trips must both reproduce `v` exactly.
    fn roundtrip<T>(v: &T)
    where
        T: Serialize + DeserializeOwned + fmt::Debug + PartialEq,
    {
        let bytes = postcard::to_allocvec(v).unwrap();
        assert_eq!(&postcard::from_bytes::<T>(&bytes).unwrap(), v, "postcard");
        let json = serde_json::to_string(v).unwrap();
        assert_eq!(
            &serde_json::from_str::<T>(&json).unwrap(),
            v,
            "json: {json}"
        );
    }

    /// Pressed means: at the outside of the desktop, moving out.
    #[test]
    fn pressed_edge_knows_the_outside_of_the_desktop() {
        // An external monitor left of the main one, but shorter.
        let mons = vec![
            monitor("main", 0, 0, 2560, 1600),
            monitor("ext", -1920, 0, 0, 1080),
        ];
        let at = |x, y, dx, dy| pressed_edge(&mons, PxPoint { x, y }, PxVector { dx, dy });
        assert_eq!(at(2559, 800, 5, 0), Some(Side::Right));
        assert_eq!(at(2559, 800, -5, 0), None, "moving away");
        assert_eq!(at(1200, 800, 5, 0), None, "mid-screen");
        assert_eq!(
            at(0, 500, -5, 0),
            None,
            "the external monitor goes on there"
        );
        assert_eq!(at(0, 1300, -5, 0), Some(Side::Left), "but not down here");
        assert_eq!(at(-1920, 500, -5, 0), Some(Side::Left));
        assert_eq!(at(-900, 1079, 1, 4), Some(Side::Bottom));
        assert_eq!(
            pressed_edge(&[], PxPoint { x: 0, y: 0 }, PxVector { dx: 1, dy: 0 }),
            None
        );
    }

    #[test]
    fn obstructed_links_names_covered_ends_of_one_device() {
        let two = |ext| {
            displays(&[
                (1, vec![monitor("main", 0, 0, 2560, 1600), ext]),
                (2, vec![monitor("m", 0, 0, 1920, 1080)]),
            ])
        };
        let link = link(
            7,
            edge(2, "m", Side::Right, Span::FULL),
            edge(1, "main", Side::Left, Span::FULL),
            Direction::Both,
        );
        let layout = layout_with(vec![link]);
        let covered = two(monitor("ext", -1920, 1500, 0, 2580));
        assert_eq!(
            obstructed_links(&layout, &covered, &device(1)),
            [(LinkId(7), Side::Left, device(2))]
        );
        assert!(obstructed_links(&layout, &covered, &device(2)).is_empty());
        for elsewhere in [
            monitor("ext", 2560, 0, 4480, 1080),
            monitor("ext", -1920, -1080, 0, 0),
        ] {
            assert!(obstructed_links(&layout, &two(elsewhere), &device(1)).is_empty());
        }
    }

    #[test]
    fn outer_edges_full_perimeter_single_monitor() {
        let mons = vec![monitor("m1", 0, 0, 1000, 800)];
        assert_eq!(
            outer_edges(device(1), &mons),
            vec![
                seg(1, "m1", Side::Left, 0, 800),
                seg(1, "m1", Side::Right, 0, 800),
                seg(1, "m1", Side::Top, 0, 1000),
                seg(1, "m1", Side::Bottom, 0, 1000),
            ]
        );
        // A device with no monitors has no edges at all.
        assert!(outer_edges(device(1), &[]).is_empty());
        // A degenerate (zero-area) rect contributes no segments.
        assert!(
            outer_edges(device(1), &[monitor("flat", 0, 0, 100, 0)]).is_empty(),
            "zero-height monitor"
        );
    }

    #[test]
    fn outer_edges_excludes_adjacent_edges() {
        // Side-by-side: m2 covers the bottom half of m1's right edge and
        // m1 covers m2's left edge completely.
        let side_by_side = vec![
            monitor("m1", 0, 0, 1000, 800),
            monitor("m2", 1000, 400, 2000, 800),
        ];
        assert_eq!(
            outer_edges(device(1), &side_by_side),
            vec![
                seg(1, "m1", Side::Left, 0, 800),
                seg(1, "m1", Side::Right, 0, 400),
                seg(1, "m1", Side::Top, 0, 1000),
                seg(1, "m1", Side::Bottom, 0, 1000),
                // m2's left edge is fully covered: no segment.
                seg(1, "m2", Side::Right, 0, 400),
                seg(1, "m2", Side::Top, 0, 1000),
                seg(1, "m2", Side::Bottom, 0, 1000),
            ]
        );

        // Stacked: m4 covers the right part of m3's bottom edge; m3
        // covers the left part of m4's top edge (in m4's offsets).
        let stacked = vec![
            monitor("m3", 0, 1000, 1000, 1400),
            monitor("m4", 600, 1400, 1600, 2200),
        ];
        assert_eq!(
            outer_edges(device(1), &stacked),
            vec![
                seg(1, "m3", Side::Left, 0, 400),
                seg(1, "m3", Side::Right, 0, 400),
                seg(1, "m3", Side::Top, 0, 1000),
                seg(1, "m3", Side::Bottom, 0, 600),
                seg(1, "m4", Side::Left, 0, 800),
                seg(1, "m4", Side::Right, 0, 800),
                seg(1, "m4", Side::Top, 400, 1000),
                seg(1, "m4", Side::Bottom, 0, 1000),
            ]
        );

        // A 1 px gap between the same monitors makes every edge outer
        // again: nothing shares an edge line.
        let gapped = vec![
            monitor("m1", 0, 0, 1000, 800),
            monitor("m2", 1001, 400, 2001, 800),
        ];
        assert_eq!(outer_edges(device(1), &gapped).len(), 8);

        // Meeting at a single corner point is not adjacency: coverage is
        // empty, so all edges stay outer.
        let corner_touch = vec![
            monitor("m1", 0, 0, 1000, 800),
            monitor("m2", 1000, 800, 2000, 1600),
        ];
        assert_eq!(outer_edges(device(1), &corner_touch).len(), 8);

        // A partially covered edge splits into runs on both sides of the
        // covered part.
        let split = vec![
            monitor("m1", 0, 0, 1000, 800),
            monitor("m2", 1000, 200, 2000, 500),
        ];
        assert_eq!(
            outer_edges(device(1), &split),
            vec![
                seg(1, "m1", Side::Left, 0, 800),
                seg(1, "m1", Side::Right, 0, 200),
                seg(1, "m1", Side::Right, 500, 800),
                seg(1, "m1", Side::Top, 0, 1000),
                seg(1, "m1", Side::Bottom, 0, 1000),
                seg(1, "m2", Side::Right, 0, 300),
                seg(1, "m2", Side::Top, 0, 1000),
                seg(1, "m2", Side::Bottom, 0, 1000),
            ]
        );
    }

    #[test]
    fn resolves_left_to_right_with_fraction_mapping() {
        let displays = two_devices();
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
            Direction::Both,
        )]);

        // The cursor's fraction inside the source span maps to the same
        // fraction of the destination span; the entry lands 2 px inside.
        // Offset 800 is the far end of the half-open span range — the
        // bottom-right corner pixel resolves via neither edge.
        for (y, entry_y) in [(0, 0), (200, 200), (400, 400), (799, 799)] {
            let c = cross(&layout, &displays, 1, (1000, y), (10, 0)).unwrap();
            assert_eq!(c.link, LinkId(1));
            assert_eq!(c.to, device(2));
            assert_eq!(
                c.entry,
                PxPoint {
                    x: 5002,
                    y: entry_y
                },
                "y={y}"
            );
        }

        // A cursor 2 px inside the edge line still sits on the edge; 3 px
        // is too far to cross.
        assert!(
            cross(&layout, &displays, 1, (998, 400), (10, 0)).is_some(),
            "2 px inside"
        );
        assert!(
            cross(&layout, &displays, 1, (1002, 400), (10, 0)).is_some(),
            "2 px past the line"
        );
        assert!(cross(&layout, &displays, 1, (995, 400), (10, 0)).is_none());
    }

    #[test]
    fn resolves_top_to_bottom_and_right_to_left() {
        let displays = displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 5000, 0, 6000, 800)]),
            (3, vec![monitor("m1", 9000, 0, 11000, 800)]),
        ]);
        let layout = layout_with(vec![
            link(
                1,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(2, "m1", Side::Left, Span::FULL),
                Direction::Both,
            ),
            link(
                2,
                edge(1, "m1", Side::Bottom, Span::FULL),
                edge(3, "m1", Side::Top, Span::FULL),
                Direction::Both,
            ),
        ]);

        // Bottom -> Top: fraction 0.5 of a 1000 px edge lands at offset
        // 1000 of the 2000 px destination edge, 2 px below its top.
        let c = cross(&layout, &displays, 1, (500, 800), (0, 10)).unwrap();
        assert_eq!(c.link, LinkId(2));
        assert_eq!(c.to, device(3));
        assert_eq!(c.entry, PxPoint { x: 10000, y: 2 });
        // Fraction 0 lands at the very start of the destination span.
        let c = cross(&layout, &displays, 1, (0, 800), (0, 10)).unwrap();
        assert_eq!(c.entry, PxPoint { x: 9000, y: 2 });

        // A `Both` link resolves b -> a: leaving dev2's left edge lands
        // on dev1's right edge, 2 px inside it.
        let c = cross(&layout, &displays, 2, (5000, 400), (-10, 0)).unwrap();
        assert_eq!(c.link, LinkId(1));
        assert_eq!(c.to, device(1));
        assert_eq!(c.entry, PxPoint { x: 998, y: 400 });
    }

    #[test]
    fn negative_coordinates_and_mixed_scaling() {
        // dev2's monitor sits at a negative origin with a different
        // physical size (150% scale): fractions still map in physical
        // pixels, scale_percent never enters the math.
        let displays = displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![scaled_monitor("m1", -1500, -300, 0, 600, 150)]),
        ]);
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
            Direction::Both,
        )]);

        // Fraction 0.5 of 800 px maps to 450 of 900 px: -300 + 450 = 150.
        let c = cross(&layout, &displays, 1, (1000, 400), (10, 0)).unwrap();
        assert_eq!(c.entry, PxPoint { x: -1498, y: 150 });
        // Fraction 0 lands at the destination's negative top.
        let c = cross(&layout, &displays, 1, (1000, 0), (10, 0)).unwrap();
        assert_eq!(c.entry, PxPoint { x: -1498, y: -300 });
        // And back the other way out of the negative space.
        let c = cross(&layout, &displays, 2, (-1500, 150), (-10, 0)).unwrap();
        assert_eq!(c.to, device(1));
        assert_eq!(c.entry, PxPoint { x: 998, y: 400 });
    }

    #[test]
    fn partial_spans_map_within_span_only() {
        // Source span {16384, 49152} is pixels 200..600 of the 800 px
        // edge; destination span {0, 32768} is pixels 0..400.
        let displays = two_devices();
        let layout = layout_with(vec![link(
            1,
            edge(
                1,
                "m1",
                Side::Right,
                Span {
                    start: 16384,
                    end: 49152,
                },
            ),
            edge(
                2,
                "m1",
                Side::Left,
                Span {
                    start: 0,
                    end: 32768,
                },
            ),
            Direction::Both,
        )]);

        // Fractions are measured inside the spans, not inside the edges:
        // span start -> span start, midpoint -> midpoint, and the last
        // covered pixel (599) maps to just inside the destination end —
        // the span range is half-open, so offset 600 itself never crosses.
        for (y, entry_y) in [(200, 0), (400, 200), (599, 399)] {
            let c = cross(&layout, &displays, 1, (1000, y), (10, 0)).unwrap();
            assert_eq!(
                c.entry,
                PxPoint {
                    x: 5002,
                    y: entry_y
                },
                "y={y}"
            );
        }

        // On the edge but outside the linked span: no crossing, however
        // hard the cursor pushes. 600 is the span's exclusive end.
        for y in [0, 199, 600, 601, 800] {
            assert!(
                cross(&layout, &displays, 1, (1000, y), (10, 0)).is_none(),
                "y={y}"
            );
        }
    }

    #[test]
    fn link_into_secondary_monitor_lands_in_that_monitor() {
        // dev2 has two side-by-side monitors; the link's b end names m2,
        // so entry lands inside m2's rect, not m1's.
        // dev2's monitors: m2 sits below and half under m1, so m2's left
        // edge is fully outer (m1 only touches part of m2's top edge).
        let displays = displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (
                2,
                vec![
                    monitor("m1", 5000, 0, 6000, 800),
                    monitor("m2", 4500, 800, 5500, 1600),
                ],
            ),
        ]);
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m2", Side::Left, Span::FULL),
            Direction::Both,
        )]);

        let c = cross(&layout, &displays, 1, (1000, 400), (10, 0)).unwrap();
        assert_eq!(c.link, LinkId(1));
        assert_eq!(c.to, device(2));
        assert_eq!(c.entry, PxPoint { x: 4502, y: 1200 });
        assert!(
            c.entry.x >= 4500 && c.entry.x <= 5500 && c.entry.y >= 800 && c.entry.y <= 1600,
            "inside m2's rect"
        );

        // And back out of m2's left edge onto dev1's right edge.
        let c = cross(&layout, &displays, 2, (4500, 1200), (-10, 0)).unwrap();
        assert_eq!(c.to, device(1));
        assert_eq!(c.entry, PxPoint { x: 998, y: 400 });
    }

    #[test]
    fn one_way_link_resolves_only_a_to_b() {
        let displays = two_devices();
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
            Direction::AToB,
        )]);

        // a -> b resolves.
        let c = cross(&layout, &displays, 1, (1000, 400), (10, 0)).unwrap();
        assert_eq!(c.to, device(2));
        // b -> a never does, however hard the push.
        assert!(cross(&layout, &displays, 2, (5000, 400), (-10, 0)).is_none());
        assert!(cross(&layout, &displays, 2, (5000, 400), (-100, 0)).is_none());
    }

    #[test]
    fn push_along_edge_or_inward_never_crosses() {
        let displays = two_devices();
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
            Direction::Both,
        )]);

        // Pushing along the edge or back into the monitor never crosses;
        // only a non-zero outward component does.
        for push in [(0, 10), (0, -10), (-10, 0), (0, 0)] {
            assert!(
                cross(&layout, &displays, 1, (1000, 400), push).is_none(),
                "push={push:?}"
            );
        }
        // Even a mostly-vertical push crosses while it has any outward
        // component.
        assert!(cross(&layout, &displays, 1, (1000, 400), (1, 50)).is_some());
        // A cursor mid-monitor never crosses, whatever the push.
        for x in [0, 500, 995] {
            assert!(
                cross(&layout, &displays, 1, (x, 400), (10, 0)).is_none(),
                "x={x}"
            );
        }
    }

    #[test]
    fn corner_prefers_side_matching_push() {
        // dev1 has two linked edges sharing the bottom-right corner.
        let displays = displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 5000, 0, 6000, 800)]),
            (3, vec![monitor("m1", 9000, 0, 11000, 800)]),
        ]);
        let layout = layout_with(vec![
            link(
                1,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(2, "m1", Side::Left, Span::FULL),
                Direction::Both,
            ),
            link(
                2,
                edge(1, "m1", Side::Bottom, Span::FULL),
                edge(3, "m1", Side::Top, Span::FULL),
                Direction::Both,
            ),
        ]);

        // The exact corner (1000, 800) is the far end of both edges'
        // half-open span ranges, so it resolves via neither edge —
        // consistent with `outer_edges`, which never reports offset
        // `len` as part of a segment.
        assert!(cross(&layout, &displays, 1, (1000, 800), (10, 0)).is_none());
        assert!(cross(&layout, &displays, 1, (1000, 800), (0, 10)).is_none());

        // One pixel back, (999, 799), sits inside the ±2 px tolerance
        // band of BOTH edge lines with `along` in range on each; the
        // side whose outward normal best matches the push wins.
        let c = cross(&layout, &displays, 1, (999, 799), (10, 3)).unwrap();
        assert_eq!(c.link, LinkId(1));
        assert_eq!(c.entry, PxPoint { x: 5002, y: 799 });
        let c = cross(&layout, &displays, 1, (999, 799), (3, 10)).unwrap();
        assert_eq!(c.link, LinkId(2));
        assert_eq!(c.entry, PxPoint { x: 10998, y: 2 });
        // A diagonal push with a dominant component still picks that side.
        let c = cross(&layout, &displays, 1, (999, 799), (-3, 10)).unwrap();
        assert_eq!(c.link, LinkId(2));
        // Equal components resolve deterministically to the earlier link.
        let c = cross(&layout, &displays, 1, (999, 799), (7, 7)).unwrap();
        assert_eq!(c.link, LinkId(1));
        // A push inward on both normals never crosses.
        assert!(cross(&layout, &displays, 1, (999, 799), (-5, -5)).is_none());
    }

    #[test]
    fn covered_point_inside_linked_span_never_crosses() {
        // dev1: two monitors side by side; m2 is flush against m1's
        // right edge covering its lower half. The link spans m1's whole
        // right edge, but the covered part can never fire a crossing.
        let displays = displays(&[
            (
                1,
                vec![
                    monitor("m1", 0, 0, 1000, 800),
                    monitor("m2", 1000, 400, 2000, 800),
                ],
            ),
            (2, vec![monitor("m1", 5000, 0, 6000, 800)]),
        ]);
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "m1", Side::Left, Span::FULL),
            Direction::Both,
        )]);
        // y=600 is inside the linked span but covered by m2.
        assert!(cross(&layout, &displays, 1, (1000, 600), (10, 0)).is_none());
        // y=200 is on the genuinely outer part and still resolves.
        assert!(cross(&layout, &displays, 1, (1000, 200), (10, 0)).is_some());
    }

    #[test]
    fn broken_link_never_resolves() {
        let displays = two_devices();
        let layout = layout_with(vec![
            // Link 1's `b` device is absent from the display map.
            link(
                1,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(9, "m1", Side::Left, Span::FULL),
                Direction::Both,
            ),
            // Link 2's `b` monitor is absent from its present device.
            link(
                2,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(2, "ghost", Side::Left, Span::FULL),
                Direction::Both,
            ),
            // Link 3 is healthy and still resolves on the same edge.
            link(
                3,
                edge(1, "m1", Side::Left, Span::FULL),
                edge(2, "m1", Side::Right, Span::FULL),
                Direction::Both,
            ),
        ]);

        assert!(cross(&layout, &displays, 1, (1000, 400), (10, 0)).is_none());
        // The healthy link on the left edge still works.
        let c = cross(&layout, &displays, 1, (0, 400), (-10, 0)).unwrap();
        assert_eq!(c.link, LinkId(3));
        // A `from` device absent from the display map resolves nothing.
        assert!(cross(&layout, &displays, 9, (1000, 400), (10, 0)).is_none());
    }

    #[test]
    fn entry_lands_two_px_inside_and_clamps() {
        // Three destinations reachable over three different edges of
        // dev1: a right-edge link (already covered elsewhere), a left
        // link to a right edge, and a top link to a bottom edge.
        let displays = displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 5000, 0, 5001, 800)]), // 1 px wide
            (3, vec![monitor("m1", 20000, 0, 21000, 800)]),
            (4, vec![monitor("m1", 30000, 0, 31000, 800)]),
        ]);
        let layout = layout_with(vec![
            link(
                1,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(2, "m1", Side::Left, Span::FULL),
                Direction::Both,
            ),
            link(
                2,
                edge(1, "m1", Side::Left, Span::FULL),
                edge(3, "m1", Side::Right, Span::FULL),
                Direction::Both,
            ),
            link(
                3,
                edge(1, "m1", Side::Top, Span::FULL),
                edge(4, "m1", Side::Bottom, Span::FULL),
                Direction::Both,
            ),
        ]);

        // Left-edge entry on a monitor narrower than the inset: x lands
        // at left+2 then clamps to the 1 px rect.
        let c = cross(&layout, &displays, 1, (1000, 400), (10, 0)).unwrap();
        assert_eq!(c.entry, PxPoint { x: 5001, y: 400 });
        // Right-edge entry lands 2 px left of the destination's right.
        let c = cross(&layout, &displays, 1, (0, 400), (-10, 0)).unwrap();
        assert_eq!(c.entry, PxPoint { x: 20998, y: 400 });
        // Bottom-edge entry lands 2 px above the destination's bottom.
        let c = cross(&layout, &displays, 1, (500, 0), (0, -10)).unwrap();
        assert_eq!(c.entry, PxPoint { x: 30500, y: 798 });
    }

    #[test]
    fn edge_segment_and_crossing_serde_roundtrip() {
        roundtrip(&seg(7, "m1", Side::Right, 10, 400));
        roundtrip(&Crossing {
            link: LinkId(3),
            to: device(9),
            entry: PxPoint { x: -42, y: 7 },
        });
    }

    proptest! {
        /// For every cursor position on the source span the crossing
        /// resolves, the entry lands inside the destination monitor at
        /// the same span fraction (within 1 px of rounding), and entry
        /// offsets never decrease as the cursor moves down the edge.
        #[test]
        fn proptest_fraction_mapping_is_monotonic(
            src_h in 100i32..=2000,
            dst_top in -3000i32..=3000,
            dst_h in 4i32..=2000,
            push_dx in 1i32..=1000,
            push_dy in -1000i32..=1000,
        ) {
            let displays = displays(&[
                (1, vec![monitor("m1", 0, 0, 1000, src_h)]),
                (2, vec![monitor("m1", 5000, dst_top, 7000, dst_top + dst_h)]),
            ]);
            let layout = layout_with(vec![link(
                1,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(2, "m1", Side::Left, Span::FULL),
                Direction::Both,
            )]);
            let drect = PxRect {
                left: 5000,
                top: dst_top,
                right: 7000,
                bottom: dst_top + dst_h,
            };
            let mut prev_off = -1i64;
            for y in 0..src_h {
                let c = resolve_crossing(
                    &layout,
                    &displays,
                    &device(1),
                    PxPoint { x: 1000, y },
                    PxVector { dx: push_dx, dy: push_dy },
                );
                let Some(c) = c else {
                    panic!("no crossing at y={y} (src_h={src_h})");
                };
                prop_assert_eq!(c.link, LinkId(1));
                prop_assert_eq!(c.to, device(2));
                prop_assert!(drect.contains(c.entry), "{:?} not in {drect:?}", c.entry);
                prop_assert_eq!(c.entry.x, 5002);
                // Entry fraction equals the source fraction to within
                // the round-half-up pixel.
                let actual = i64::from(c.entry.y) - i64::from(dst_top);
                let expected = f64::from(y) / f64::from(src_h) * f64::from(dst_h);
                prop_assert!(
                    (actual as f64 - expected).abs() <= 1.0,
                    "y={y}: offset {actual} vs expected {expected:.2}"
                );
                prop_assert!(actual >= prev_off, "entry moved backwards at y={y}");
                prev_off = actual;
            }
        }
    }
}
