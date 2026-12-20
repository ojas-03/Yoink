//! Layout validation (spec 3.5, signature per ADR 0007).
//!
//! `validate` returns every rule violation it finds, one error per
//! broken rule per link. Fatal kinds make a `ReplaceLayout` rejectable;
//! `MissingDevice` and `MissingMonitor` mark the link broken but keep it,
//! so it works again when the device or monitor returns.

use std::collections::{BTreeMap, BTreeSet};

use crate::types::{
    DeviceId, Direction, DisplayMap, Layout, LinkId, Monitor, MonitorId, Side, Span,
};

/// Which validation rule a [`LayoutError`] reports.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum ErrorKind {
    /// A link joins a device to itself (fatal).
    SameDevice,
    /// The two ends are not on opposite sides. Reserved: never produced
    /// since the linear editor allowed any pair of sides (ADR-approved);
    /// kept so existing wire values still decode.
    WrongSides,
    /// `start >= end`, or the span does not lie on an outer edge of the
    /// monitor: another monitor of the same device is adjacent to part
    /// of the segment (fatal).
    InvalidSpan,
    /// Two links share part of the same device's edge as an outgoing
    /// span (fatal). A span must not be the *source* of two links, so
    /// the `a` end of every link counts, plus the `b` end of
    /// [`Direction::Both`] links.
    OverlappingSpans,
    /// Two links share an id (fatal). Reported once per link that
    /// reuses an id seen earlier in `Layout::links` order.
    DuplicateLinkId,
    /// The link names a device absent from the display map. Recoverable:
    /// the link is broken, kept, and reported — not fatal.
    MissingDevice,
    /// The link names a monitor absent from its (present) device.
    /// Recoverable: broken and kept, not fatal.
    MissingMonitor,
}

/// One validation failure. `link` is the offending link's id; it is
/// `None` only for layout-level issues not attributable to one link
/// (none today — every rule names a link).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LayoutError {
    /// The link that broke the rule.
    pub link: Option<LinkId>,
    /// Which rule broke.
    pub kind: ErrorKind,
}

impl LayoutError {
    /// Whether this is a recoverable "broken link" issue
    /// ([`ErrorKind::MissingDevice`] or [`ErrorKind::MissingMonitor`])
    /// rather than a fatal violation.
    pub fn is_broken(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::MissingDevice | ErrorKind::MissingMonitor
        )
    }
}

/// All rule violations in `layout`, one per broken rule per link, in
/// `links` order. A link can produce several errors of different kinds;
/// each kind is reported at most once per link even when both ends break
/// the same rule. Within one link, kinds are reported in a fixed order:
/// missing ends, then `SameDevice`, `InvalidSpan`, `OverlappingSpans`,
/// `DuplicateLinkId`. Any pair of sides is allowed (ADR-approved), so
/// `WrongSides` is never emitted.
pub fn validate(layout: &Layout, displays: &DisplayMap) -> Vec<LayoutError> {
    let mut issues = Vec::new();
    let overlap_offenders = overlapping_outgoing(layout);
    let mut seen_ids = BTreeSet::new();

    for (index, link) in layout.links.iter().enumerate() {
        let err = |kind: ErrorKind| LayoutError {
            link: Some(link.id),
            kind,
        };

        let a_missing = displays.get(&link.a.device).is_none();
        let b_missing = displays.get(&link.b.device).is_none();
        if a_missing || b_missing {
            issues.push(err(ErrorKind::MissingDevice));
        }

        // Monitor and outer-edge checks only apply to ends whose device
        // is present; a missing device already produced MissingDevice.
        let mut missing_monitor = false;
        let mut span_not_outer = false;
        for end in [&link.a, &link.b] {
            let Some(monitors) = displays.get(&end.device) else {
                continue;
            };
            match monitors.iter().position(|m| m.id == end.monitor) {
                Some(idx) => {
                    if !span_on_outer_edge(monitors, idx, end.side, end.span) {
                        span_not_outer = true;
                    }
                }
                None => missing_monitor = true,
            }
        }
        if missing_monitor {
            issues.push(err(ErrorKind::MissingMonitor));
        }
        if link.a.device == link.b.device {
            issues.push(err(ErrorKind::SameDevice));
        }
        if !link.a.span.is_valid() || !link.b.span.is_valid() || span_not_outer {
            issues.push(err(ErrorKind::InvalidSpan));
        }
        if overlap_offenders.contains(&index) {
            issues.push(err(ErrorKind::OverlappingSpans));
        }
        if !seen_ids.insert(link.id) {
            issues.push(err(ErrorKind::DuplicateLinkId));
        }
    }
    issues
}

/// The links currently unusable because an end names a missing device or
/// monitor. Equal to the broken-kind errors of [`validate`].
pub fn broken_links(layout: &Layout, displays: &DisplayMap) -> BTreeSet<LinkId> {
    validate(layout, displays)
        .iter()
        .filter(|e| e.is_broken())
        .filter_map(|e| e.link)
        .collect()
}

/// Whether `issues` contains no fatal errors. `MissingDevice` and
/// `MissingMonitor` do not make a layout invalid — the broken links are
/// kept and skipped until their ends return.
pub fn is_valid(issues: &[LayoutError]) -> bool {
    issues.iter().all(LayoutError::is_broken)
}

/// Whether `span` sits on a part of `monitors[idx]`'s `side` edge that no
/// other monitor of the same device touches (spec 3.5: "no other monitor
/// of the same device is adjacent there"). Another monitor is adjacent
/// on a left edge when its `right` equals this rect's `left` and its
/// vertical range overlaps the span's pixel range; analogously for the
/// other sides. Touching at a single point does not count as overlap.
fn span_on_outer_edge(monitors: &[Monitor], idx: usize, side: Side, span: Span) -> bool {
    let rect = monitors[idx].rect;
    // The span's pixel range along the edge axis, in virtual-desktop
    // coordinates. i64 math keeps extreme rects exact.
    let (lo, hi) = match side {
        Side::Left | Side::Right => {
            let (s, e) = span.to_px(rect.height());
            (
                i64::from(rect.top) + i64::from(s),
                i64::from(rect.top) + i64::from(e),
            )
        }
        Side::Top | Side::Bottom => {
            let (s, e) = span.to_px(rect.width());
            (
                i64::from(rect.left) + i64::from(s),
                i64::from(rect.left) + i64::from(e),
            )
        }
    };
    monitors.iter().enumerate().all(|(i, other)| {
        if i == idx {
            return true;
        }
        let o = other.rect;
        let adjacent = match side {
            Side::Left => o.right == rect.left,
            Side::Right => o.left == rect.right,
            Side::Top => o.bottom == rect.top,
            Side::Bottom => o.top == rect.bottom,
        };
        if !adjacent {
            return true;
        }
        let (o_lo, o_hi) = match side {
            Side::Left | Side::Right => (i64::from(o.top), i64::from(o.bottom)),
            Side::Top | Side::Bottom => (i64::from(o.left), i64::from(o.right)),
        };
        !(lo < o_hi && o_lo < hi)
    })
}

/// Indices of links whose outgoing spans overlap another link's outgoing
/// span on the same `(device, monitor, side)` edge. A span must not be
/// the *source* of two links, so the `a` end of every link counts, plus
/// the `b` end of [`Direction::Both`] links; the `b` end of a
/// [`Direction::AToB`] link is never an outgoing span.
fn overlapping_outgoing(layout: &Layout) -> BTreeSet<usize> {
    // Outgoing ends grouped by the edge they sit on.
    type EdgeUses<'a> = BTreeMap<(&'a DeviceId, &'a MonitorId, Side), Vec<(usize, Span)>>;
    let mut edges: EdgeUses<'_> = BTreeMap::new();
    for (i, link) in layout.links.iter().enumerate() {
        edges
            .entry((&link.a.device, &link.a.monitor, link.a.side))
            .or_default()
            .push((i, link.a.span));
        if link.direction == Direction::Both {
            edges
                .entry((&link.b.device, &link.b.monitor, link.b.side))
                .or_default()
                .push((i, link.b.span));
        }
    }
    let mut offenders = BTreeSet::new();
    for ends in edges.values() {
        for i in 0..ends.len() {
            for j in (i + 1)..ends.len() {
                // The rule is about two links: a link never overlaps
                // itself even if both of its ends share an edge.
                if ends[i].0 != ends[j].0 && ends[i].1.overlaps(&ends[j].1) {
                    offenders.insert(ends[i].0);
                    offenders.insert(ends[j].0);
                }
            }
        }
    }
    offenders
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::types::{DeviceId, DiagramPoint, EdgeRef, Link, PxRect};
    use proptest::prelude::*;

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

    fn displays(entries: &[(u8, Vec<Monitor>)]) -> DisplayMap {
        let mut map = DisplayMap::new();
        for (dev, mons) in entries {
            map.set(device(*dev), mons.clone());
        }
        map
    }

    fn edge(dev: u8, monitor: &str, side: Side, span: Span) -> EdgeRef {
        EdgeRef {
            device: device(dev),
            monitor: MonitorId(monitor.to_string()),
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

    /// Two devices, one monitor each, far apart.
    fn two_device_displays() -> DisplayMap {
        displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 5000, 0, 6000, 800)]),
        ])
    }

    #[test]
    fn layout_with_no_links_is_valid() {
        let layout = Layout::default();
        let displays = DisplayMap::new();
        let issues = validate(&layout, &displays);
        assert!(issues.is_empty());
        assert!(is_valid(&issues));
        assert!(broken_links(&layout, &displays).is_empty());
        // Positions never affect validation.
        let mut positions = BTreeMap::new();
        positions.insert(device(9), DiagramPoint { x: 1.0, y: 2.0 });
        let layout = Layout {
            revision: 3,
            links: vec![],
            positions,
        };
        assert!(validate(&layout, &displays).is_empty());
    }

    #[test]
    fn same_device() {
        // Device 1's two monitors are far enough apart that both edges
        // are outer; the only violation is the self-link.
        let displays = displays(&[(
            1,
            vec![
                monitor("m1", 0, 0, 1000, 800),
                monitor("m2", 3000, 0, 4000, 800),
            ],
        )]);
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(1, "m2", Side::Left, Span::FULL),
            Direction::Both,
        )]);
        let issues = validate(&layout, &displays);
        assert_eq!(
            issues,
            vec![LayoutError {
                link: Some(LinkId(1)),
                kind: ErrorKind::SameDevice,
            }]
        );
        assert!(!is_valid(&issues));
    }

    #[test]
    fn non_opposite_and_same_side_links_validate() {
        // Any pair of sides is allowed (ADR-approved for the linear
        // editor): `WrongSides` is never produced.
        let displays = two_device_displays();
        for (a_side, b_side) in [
            (Side::Right, Side::Top),
            (Side::Right, Side::Right),
            (Side::Bottom, Side::Bottom),
            (Side::Left, Side::Left),
        ] {
            let layout = layout_with(vec![link(
                1,
                edge(1, "m1", a_side, Span::FULL),
                edge(2, "m1", b_side, Span::FULL),
                Direction::Both,
            )]);
            assert_eq!(
                validate(&layout, &displays),
                vec![],
                "{a_side:?} -> {b_side:?}"
            );
        }
        // The variant stays in the enum for wire compat but nothing
        // emits it.
        assert!(!is_valid(&[LayoutError {
            link: Some(LinkId(1)),
            kind: ErrorKind::WrongSides,
        }]));
    }

    #[test]
    fn invalid_span() {
        let displays = two_device_displays();
        // start >= end.
        let layout = layout_with(vec![link(
            1,
            edge(
                1,
                "m1",
                Side::Right,
                Span {
                    start: 100,
                    end: 50,
                },
            ),
            edge(2, "m1", Side::Left, Span::FULL),
            Direction::Both,
        )]);
        let issues = validate(&layout, &displays);
        assert_eq!(
            issues,
            vec![LayoutError {
                link: Some(LinkId(1)),
                kind: ErrorKind::InvalidSpan,
            }]
        );
        assert!(!is_valid(&issues));
    }

    #[test]
    fn duplicate_link_id() {
        let displays = two_device_displays();
        // Two otherwise-valid links on different edges share id 7.
        let layout = layout_with(vec![
            link(
                7,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(2, "m1", Side::Left, Span::FULL),
                Direction::Both,
            ),
            link(
                7,
                edge(1, "m1", Side::Left, Span::FULL),
                edge(2, "m1", Side::Right, Span::FULL),
                Direction::Both,
            ),
        ]);
        let issues = validate(&layout, &displays);
        assert_eq!(
            issues,
            vec![LayoutError {
                link: Some(LinkId(7)),
                kind: ErrorKind::DuplicateLinkId,
            }]
        );
        assert!(!is_valid(&issues));
    }

    #[test]
    fn missing_device() {
        let displays = two_device_displays();
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(9, "m1", Side::Left, Span::FULL),
            Direction::Both,
        )]);
        let issues = validate(&layout, &displays);
        assert_eq!(
            issues,
            vec![LayoutError {
                link: Some(LinkId(1)),
                kind: ErrorKind::MissingDevice,
            }]
        );
        // Missing ends are broken, not fatal.
        assert!(issues[0].is_broken());
        assert!(is_valid(&issues));
    }

    #[test]
    fn missing_monitor() {
        let displays = two_device_displays();
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            edge(2, "ghost", Side::Left, Span::FULL),
            Direction::Both,
        )]);
        let issues = validate(&layout, &displays);
        assert_eq!(
            issues,
            vec![LayoutError {
                link: Some(LinkId(1)),
                kind: ErrorKind::MissingMonitor,
            }]
        );
        assert!(issues[0].is_broken());
        assert!(is_valid(&issues));
    }

    #[test]
    fn span_on_adjacent_monitor_edge_is_not_outer() {
        // m2's left edge touches m1's right edge over y 400..=800 only.
        // m4's top edge touches m3's bottom edge over x 600..=1600.
        let displays = displays(&[
            (
                1,
                vec![
                    monitor("m1", 0, 0, 1000, 800),
                    monitor("m2", 1000, 400, 2000, 800),
                    monitor("m3", 0, 1000, 1000, 1400),
                    monitor("m4", 600, 1400, 1600, 2200),
                ],
            ),
            (2, vec![monitor("m1", 9000, 0, 10000, 800)]),
        ]);
        let ok = || edge(2, "m1", Side::Left, Span::FULL);

        // FULL on m1's right covers the shared segment: not outer.
        let layout = layout_with(vec![link(
            1,
            edge(1, "m1", Side::Right, Span::FULL),
            ok(),
            Direction::Both,
        )]);
        assert_eq!(
            validate(&layout, &displays),
            vec![LayoutError {
                link: Some(LinkId(1)),
                kind: ErrorKind::InvalidSpan,
            }]
        );

        // The top half of the same edge (y 0..=400) is genuinely outer:
        // m2 only touches the bottom half.
        let layout = layout_with(vec![link(
            1,
            edge(
                1,
                "m1",
                Side::Right,
                Span {
                    start: 0,
                    end: 32768,
                },
            ),
            ok(),
            Direction::Both,
        )]);
        assert_eq!(validate(&layout, &displays), vec![]);

        // Same for a stacked pair: FULL on m3's bottom is adjacent to
        // m4, but the left part of that edge (x 0..=500) is outer.
        let layout = layout_with(vec![link(
            1,
            edge(1, "m3", Side::Bottom, Span::FULL),
            edge(2, "m1", Side::Top, Span::FULL),
            Direction::Both,
        )]);
        assert_eq!(
            validate(&layout, &displays),
            vec![LayoutError {
                link: Some(LinkId(1)),
                kind: ErrorKind::InvalidSpan,
            }]
        );
        let layout = layout_with(vec![link(
            1,
            edge(
                1,
                "m3",
                Side::Bottom,
                Span {
                    start: 0,
                    end: 32768,
                },
            ),
            edge(2, "m1", Side::Top, Span::FULL),
            Direction::Both,
        )]);
        assert_eq!(validate(&layout, &displays), vec![]);
    }

    #[test]
    fn overlapping_outgoing_spans_flagged_once_each() {
        let displays = displays(&[
            (1, vec![monitor("m1", 0, 0, 1000, 800)]),
            (2, vec![monitor("m1", 5000, 0, 6000, 800)]),
            (3, vec![monitor("m1", 9000, 0, 10000, 800)]),
        ]);
        let layout = layout_with(vec![
            // Link 1 leaves A's right edge over 0..40000 (Both, so B's
            // left edge over 0..40000 is an outgoing span too).
            link(
                1,
                edge(
                    1,
                    "m1",
                    Side::Right,
                    Span {
                        start: 0,
                        end: 40000,
                    },
                ),
                edge(
                    2,
                    "m1",
                    Side::Left,
                    Span {
                        start: 0,
                        end: 40000,
                    },
                ),
                Direction::Both,
            ),
            // Link 2 also sources from A's right edge, overlapping
            // link 1's span. Its b end is incoming (AToB): the FULL span
            // on B's left edge may overlap link 1's outgoing span there
            // without being flagged.
            link(
                2,
                edge(
                    1,
                    "m1",
                    Side::Right,
                    Span {
                        start: 20000,
                        end: 60000,
                    },
                ),
                edge(2, "m1", Side::Left, Span::FULL),
                Direction::AToB,
            ),
            // Link 3 is clean on both ends.
            link(
                3,
                edge(
                    3,
                    "m1",
                    Side::Right,
                    Span {
                        start: 0,
                        end: 40000,
                    },
                ),
                edge(
                    2,
                    "m1",
                    Side::Left,
                    Span {
                        start: 50000,
                        end: 60000,
                    },
                ),
                Direction::Both,
            ),
        ]);
        let issues = validate(&layout, &displays);
        // Both links taking part in the overlap are flagged, once each.
        assert_eq!(
            issues,
            vec![
                LayoutError {
                    link: Some(LinkId(1)),
                    kind: ErrorKind::OverlappingSpans,
                },
                LayoutError {
                    link: Some(LinkId(2)),
                    kind: ErrorKind::OverlappingSpans,
                },
            ]
        );
        assert!(!is_valid(&issues));
    }

    #[test]
    fn broken_links_returns_missing_ends_and_is_valid_still_true() {
        let displays = two_device_displays();
        let layout = layout_with(vec![
            link(
                1,
                edge(1, "m1", Side::Right, Span::FULL),
                edge(9, "m1", Side::Left, Span::FULL),
                Direction::Both,
            ),
            link(
                2,
                edge(1, "m1", Side::Left, Span::FULL),
                edge(2, "ghost", Side::Right, Span::FULL),
                Direction::AToB,
            ),
            link(
                3,
                edge(1, "m1", Side::Top, Span::FULL),
                edge(2, "m1", Side::Bottom, Span::FULL),
                Direction::Both,
            ),
        ]);
        let issues = validate(&layout, &displays);
        // Only Missing* errors: broken links are kept, not fatal.
        assert!(is_valid(&issues));
        assert!(issues.iter().all(LayoutError::is_broken));
        assert_eq!(
            broken_links(&layout, &displays),
            BTreeSet::from([LinkId(1), LinkId(2)])
        );
    }

    // -- proptest: a generator that only builds valid layouts --

    /// Half of an edge: two disjoint spans per edge guarantee the
    /// outgoing-span rule can never be broken.
    fn half_span(slot: u8) -> Span {
        match slot {
            0 => Span {
                start: 0,
                end: 32767,
            },
            _ => Span {
                start: 32768,
                end: u16::MAX,
            },
        }
    }

    /// Builds a layout that satisfies every validation rule:
    /// - monitors of one device are spaced so no edges touch
    ///   (every span lies on an outer edge),
    /// - links join distinct devices on opposite sides with valid spans,
    /// - each edge serves at most two outgoing ends, on disjoint halves,
    /// - link ids are unique and all devices are in the display map.
    fn valid_layout(
        monitor_counts: Vec<u8>,
        link_specs: Vec<(usize, usize, u8, bool)>,
    ) -> (Layout, DisplayMap) {
        let n_dev = monitor_counts.len().max(2);
        let mut map = DisplayMap::new();
        let mut monitors_by_dev: Vec<Vec<Monitor>> = Vec::new();
        for d in 0..n_dev {
            let count = usize::from(monitor_counts.get(d).copied().unwrap_or(1) % 3) + 1;
            let mut mons = Vec::new();
            let mut left = d as i32 * 20_000;
            for m in 0..count {
                let w = 1000 + (m as i32) * 300;
                mons.push(monitor(&format!("d{d}m{m}"), left, 0, left + w, 800));
                // A gap of at least one pixel keeps every edge outer.
                left += w + 500;
            }
            map.set(device(d as u8), mons.clone());
            monitors_by_dev.push(mons);
        }

        const SIDES: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];
        // Outgoing uses per (device, monitor, side): 0..=2.
        let mut used: BTreeMap<(usize, usize, Side), u8> = BTreeMap::new();
        let mut links = Vec::new();
        let mut next_id = 1u64;
        for &(ia, ib, side_a, both) in &link_specs {
            let ia = ia % n_dev;
            let mut ib = ib % n_dev;
            if ib == ia {
                ib = (ib + 1) % n_dev;
            }
            let side_a = SIDES[usize::from(side_a) % 4];
            let side_b = side_a.opposite();
            let direction = if both {
                Direction::Both
            } else {
                Direction::AToB
            };

            // Find a monitor on each device whose chosen edge still has a
            // free outgoing half (the a end always needs one; the b end
            // only when the link is bidirectional).
            let Some(ma) = (0..monitors_by_dev[ia].len())
                .find(|&m| used.get(&(ia, m, side_a)).copied().unwrap_or(0) < 2)
            else {
                continue;
            };
            let sa = {
                let key = (ia, ma, side_a);
                let slot = used.entry(key).or_insert(0);
                let span = half_span(*slot);
                *slot += 1;
                span
            };
            let (mb, sb) = if direction == Direction::Both {
                let Some(mb) = (0..monitors_by_dev[ib].len())
                    .find(|&m| used.get(&(ib, m, side_b)).copied().unwrap_or(0) < 2)
                else {
                    continue;
                };
                let key = (ib, mb, side_b);
                let slot = used.entry(key).or_insert(0);
                let span = half_span(*slot);
                *slot += 1;
                (mb, span)
            } else {
                // The b end is incoming: any valid span on any monitor.
                (0, Span::FULL)
            };
            links.push(link(
                next_id,
                EdgeRef {
                    device: device(ia as u8),
                    monitor: monitors_by_dev[ia][ma].id.clone(),
                    side: side_a,
                    span: sa,
                },
                EdgeRef {
                    device: device(ib as u8),
                    monitor: monitors_by_dev[ib][mb].id.clone(),
                    side: side_b,
                    span: sb,
                },
                direction,
            ));
            next_id += 1;
        }

        let positions = (0..n_dev)
            .map(|d| {
                (
                    device(d as u8),
                    DiagramPoint {
                        x: d as f32 * 300.0,
                        y: 0.0,
                    },
                )
            })
            .collect();
        (
            Layout {
                revision: 1,
                links,
                positions,
            },
            map,
        )
    }

    proptest! {
        #[test]
        fn valid_only_generator_produces_no_fatal_errors(
            monitor_counts in proptest::collection::vec(0u8..=4u8, 2..=4),
            link_specs in proptest::collection::vec(
                (0usize..8, 0usize..8, 0u8..8, any::<bool>()),
                0..=6,
            ),
        ) {
            let (layout, displays) = valid_layout(monitor_counts, link_specs);
            let issues = validate(&layout, &displays);
            // The generator includes every device it references, so not
            // even broken (Missing*) links may appear.
            prop_assert!(issues.is_empty(), "unexpected issues: {issues:?}");
            prop_assert!(is_valid(&issues));
            prop_assert!(broken_links(&layout, &displays).is_empty());
        }
    }
}
