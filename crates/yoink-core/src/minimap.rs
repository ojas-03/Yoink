//! The mini-map's scene builders (phase-3b §P3b-B). Pure, like the
//! layout machine. [`StripScene`] is what the overlay now paints: a row
//! of circles, one per room member device, the cursor-holding one lit.
//! [`MinimapScene`] — the box-diagram map the strip replaced — stays
//! for its tests; nothing in the engine still draws it.
//!
//! Coordinates mirror the topology editor's: a device node is its real
//! monitor arrangement scaled by [`NODE_SCALE`] world units per pixel at
//! its diagram position, and the scene is the union of every node plus
//! the link endpoints, normalised to `0..1` with the aspect ratio kept
//! (uniform scale, shorter axis centred).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use yoink_layout::{DeviceId, DiagramPoint, DisplayMap, EdgeRef, Layout, Monitor, PxPoint, Side};
use yoink_platform::{MapDevice, MapLink, MapRect, MapScene, StripDot, guest_color};

/// World units per physical pixel — the same scale the topology editor
/// draws nodes at (`editor_vm::NODE_SCALE` in `yoink-ui-model`; kept in
/// sync by hand because `yoink-core` must not depend on the UI model).
const NODE_SCALE: f32 = 0.04;

/// Node size for a device that reported no usable monitors, in world
/// units — mirrors the editor's empty-node placeholder.
const EMPTY_NODE_W: f32 = 64.0;
const EMPTY_NODE_H: f32 = 36.0;

/// A device's node geometry in world (diagram) units: the monitor union
/// scaled at its diagram position.
#[derive(Debug, Clone, Copy)]
struct NodeGeom {
    /// Node top-left in world units.
    origin: DiagramPoint,
    /// Scaled node size.
    w: f32,
    /// Scaled node size.
    h: f32,
    /// Left edge of the monitor bounding box, device pixels.
    bbox_left: i32,
    /// Top edge of the monitor bounding box, device pixels.
    bbox_top: i32,
}

impl NodeGeom {
    /// The geometry of a node holding `monitors` placed at `origin`.
    /// No valid monitor gives the fixed placeholder box — like the
    /// editor, which keeps a device visible until it reports.
    fn of(origin: DiagramPoint, monitors: &[Monitor]) -> Self {
        let mut bbox: Option<(i32, i32, i32, i32)> = None;
        for m in monitors {
            if !m.rect.is_valid() {
                continue;
            }
            bbox = Some(match bbox {
                None => (m.rect.left, m.rect.top, m.rect.right, m.rect.bottom),
                Some((l, t, r, b)) => (
                    l.min(m.rect.left),
                    t.min(m.rect.top),
                    r.max(m.rect.right),
                    b.max(m.rect.bottom),
                ),
            });
        }
        match bbox {
            Some((l, t, r, b)) => Self {
                origin,
                // i64: a monitor union spanning the i32 edge would
                // overflow a plain subtraction.
                w: (i64::from(r) - i64::from(l)) as f32 * NODE_SCALE,
                h: (i64::from(b) - i64::from(t)) as f32 * NODE_SCALE,
                bbox_left: l,
                bbox_top: t,
            },
            None => Self {
                origin,
                w: EMPTY_NODE_W,
                h: EMPTY_NODE_H,
                bbox_left: 0,
                bbox_top: 0,
            },
        }
    }

    /// A monitor's rect in world units inside the node.
    fn monitor_rect(&self, m: &Monitor) -> (DiagramPoint, f32, f32) {
        (
            DiagramPoint {
                x: self.origin.x
                    + (i64::from(m.rect.left) - i64::from(self.bbox_left)) as f32 * NODE_SCALE,
                y: self.origin.y
                    + (i64::from(m.rect.top) - i64::from(self.bbox_top)) as f32 * NODE_SCALE,
            },
            (i64::from(m.rect.right) - i64::from(m.rect.left)) as f32 * NODE_SCALE,
            (i64::from(m.rect.bottom) - i64::from(m.rect.top)) as f32 * NODE_SCALE,
        )
    }
}

/// A [`MapScene`] plus the projection that maps a point in this
/// device's pixel space into it. The engine builds one per layout
/// revision while the overlay is up and keeps it for cursor mapping.
pub struct MinimapScene {
    /// What the overlay draws.
    pub scene: MapScene,
    /// World-space left edge of the scene bounding box.
    world_min_x: f32,
    /// World-space top edge of the scene bounding box.
    world_min_y: f32,
    /// Scene units per world unit — uniform on both axes, so monitor
    /// proportions survive the normalisation.
    scale: f32,
    /// Centering offset in scene units on the shorter axis.
    pad_x: f32,
    /// Centering offset in scene units on the shorter axis.
    pad_y: f32,
    /// This device's own node geometry, for [`MinimapScene::cursor_at`].
    /// `None` when the device has no drawable box — then there is no
    /// dot to place either.
    self_node: Option<NodeGeom>,
}

impl MinimapScene {
    /// Builds the scene for the room, highlighting `held` as the device
    /// holding the cursor (this device, while it is `ControlledBy`).
    /// Devices are drawn in device-id order so the result is
    /// deterministic. `None` when the room has no device to draw.
    pub fn build(layout: &Layout, displays: &DisplayMap, held: &DeviceId) -> Option<Self> {
        // Every device the room knows of: a diagram position or a
        // display report makes a box (the editor's rule — a device stays
        // visible while it appears in either).
        let devices: BTreeSet<DeviceId> = layout
            .positions
            .keys()
            .copied()
            .chain(displays.iter().map(|(device, _)| *device))
            .collect();
        if devices.is_empty() {
            return None;
        }
        let geoms: BTreeMap<DeviceId, NodeGeom> = devices
            .iter()
            .map(|&device| {
                let origin = layout
                    .positions
                    .get(&device)
                    .copied()
                    .unwrap_or(DiagramPoint { x: 0.0, y: 0.0 });
                let monitors = displays.get(&device).unwrap_or(&[]);
                (device, NodeGeom::of(origin, monitors))
            })
            .collect();

        // Link endpoints sit on monitor edges, inside node boxes, but
        // they still feed the bounding box so a linked edge never clips.
        let mut world_links = Vec::with_capacity(layout.links.len());
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut grow = |x: f32, y: f32| {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        };
        for geom in geoms.values() {
            grow(geom.origin.x, geom.origin.y);
            grow(geom.origin.x + geom.w, geom.origin.y + geom.h);
        }
        for link in &layout.links {
            let Some(a) = edge_midpoint(&link.a, &geoms, displays) else {
                continue;
            };
            let Some(b) = edge_midpoint(&link.b, &geoms, displays) else {
                continue;
            };
            grow(a.0, a.1);
            grow(b.0, b.1);
            world_links.push((a, b));
        }

        let w = max_x - min_x;
        let h = max_y - min_y;
        if !(w > 0.0 && h > 0.0) {
            return None;
        }
        let scale = 1.0 / w.max(h);
        let scene = MinimapScene {
            scene: MapScene::default(),
            world_min_x: min_x,
            world_min_y: min_y,
            scale,
            pad_x: (1.0 - w * scale) / 2.0,
            pad_y: (1.0 - h * scale) / 2.0,
            self_node: geoms.get(held).copied(),
        };
        let mut out = scene;
        out.scene.devices = devices
            .iter()
            .map(|&device| {
                let geom = geoms[&device];
                let monitors = displays
                    .get(&device)
                    .unwrap_or(&[])
                    .iter()
                    .filter(|m| m.rect.is_valid())
                    .map(|m| {
                        let (origin, w, h) = geom.monitor_rect(m);
                        out.world_rect(origin, w, h)
                    })
                    .collect();
                MapDevice {
                    device,
                    rect: out.world_rect(geom.origin, geom.w, geom.h),
                    monitors,
                    held: device == *held,
                }
            })
            .collect();
        out.scene.links = world_links
            .iter()
            .map(|&(a, b)| {
                let (x0, y0) = out.to_scene(a.0, a.1);
                let (x1, y1) = out.to_scene(b.0, b.1);
                MapLink { x0, y0, x1, y1 }
            })
            .collect();
        Some(out)
    }

    /// `point` in this device's virtual-desktop pixels mapped into the
    /// `0..1` scene space — the dot the overlay draws. `None` when this
    /// device has no box in the scene.
    pub fn cursor_at(&self, point: PxPoint) -> Option<(f32, f32)> {
        let node = self.self_node?;
        Some(self.to_scene(
            node.origin.x + (i64::from(point.x) - i64::from(node.bbox_left)) as f32 * NODE_SCALE,
            node.origin.y + (i64::from(point.y) - i64::from(node.bbox_top)) as f32 * NODE_SCALE,
        ))
    }

    /// A world-space point in scene space. Clamped: float rounding can
    /// put an edge exactly at the bounding box an epsilon past 1.0,
    /// and the overlay takes `0..=1` literally.
    fn to_scene(&self, x: f32, y: f32) -> (f32, f32) {
        (
            ((x - self.world_min_x) * self.scale + self.pad_x).clamp(0.0, 1.0),
            ((y - self.world_min_y) * self.scale + self.pad_y).clamp(0.0, 1.0),
        )
    }

    /// A world-space rect as a scene-space [`MapRect`], clamped to the
    /// unit square like [`MinimapScene::to_scene`].
    fn world_rect(&self, origin: DiagramPoint, w: f32, h: f32) -> MapRect {
        let (x, y) = self.to_scene(origin.x, origin.y);
        MapRect {
            x,
            y,
            w: (w * self.scale).clamp(0.0, 1.0 - x),
            h: (h * self.scale).clamp(0.0, 1.0 - y),
        }
    }
}

/// The strip mini-map's builder: one [`StripDot`] per room member
/// device in a row, ordered left to right by the devices' diagram
/// positions, the dot whose screen holds the real cursor lit. The
/// strip carries no cursor dot of its own — the lit circle is the
/// whole story.
pub struct StripScene;

impl StripScene {
    /// One dot per device the room knows of — a diagram position or a
    /// display report, the same set [`MinimapScene::build`] draws.
    /// Positioned devices order by diagram `x`, ties and unpositioned
    /// devices by id; unpositioned devices trail. Every device in `lit`
    /// comes out `lit` — under mutual control both ends hold a real
    /// cursor (ADR 0013); every dot carries its device's stable
    /// [`guest_color`] so the lit fill matches the guest sprites'
    /// identity colours.
    pub fn build(layout: &Layout, displays: &DisplayMap, lit: &[DeviceId]) -> Vec<StripDot> {
        let devices: BTreeSet<DeviceId> = layout
            .positions
            .keys()
            .copied()
            .chain(displays.iter().map(|(device, _)| *device))
            .collect();
        let mut dots: Vec<StripDot> = devices
            .iter()
            .map(|&device| StripDot {
                device,
                color: guest_color(&device),
                lit: lit.contains(&device),
            })
            .collect();
        dots.sort_by(|a, b| {
            let x_of = |dot: &StripDot| layout.positions.get(&dot.device).map(|p| p.x);
            match (x_of(a), x_of(b)) {
                (Some(x), Some(y)) => x.total_cmp(&y).then_with(|| a.device.cmp(&b.device)),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => a.device.cmp(&b.device),
            }
        });
        dots
    }
}

/// The middle of `end`'s span on its monitor edge, in world units.
/// `None` when the end names a device or monitor the map has no box for
/// — a broken link is simply not drawn.
fn edge_midpoint(
    end: &EdgeRef,
    geoms: &BTreeMap<DeviceId, NodeGeom>,
    displays: &DisplayMap,
) -> Option<(f32, f32)> {
    let node = geoms.get(&end.device)?;
    let monitor = displays
        .get(&end.device)?
        .iter()
        .find(|m| m.id == end.monitor && m.rect.is_valid())?;
    let edge_len = match end.side {
        Side::Left | Side::Right => monitor.rect.height(),
        Side::Top | Side::Bottom => monitor.rect.width(),
    };
    let (s0, s1) = end.span.to_px(edge_len);
    // i64: `rect.top + mid` could overflow i32 on a monitor placed at
    // the coordinate edge.
    let mid = (i64::from(s0) + i64::from(s1)) / 2;
    let (px, py) = match end.side {
        Side::Left => (
            i64::from(monitor.rect.left),
            i64::from(monitor.rect.top) + mid,
        ),
        Side::Right => (
            i64::from(monitor.rect.right),
            i64::from(monitor.rect.top) + mid,
        ),
        Side::Top => (
            i64::from(monitor.rect.left) + mid,
            i64::from(monitor.rect.top),
        ),
        Side::Bottom => (
            i64::from(monitor.rect.left) + mid,
            i64::from(monitor.rect.bottom),
        ),
    };
    Some((
        node.origin.x + (px - i64::from(node.bbox_left)) as f32 * NODE_SCALE,
        node.origin.y + (py - i64::from(node.bbox_top)) as f32 * NODE_SCALE,
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use yoink_layout::{Direction, Link, LinkId, MonitorId, PxRect, Span};

    /// A device id filled with one byte value.
    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    /// A monitor with a made-up stable id.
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

    fn edge(dev: u8, monitor: &str, side: Side) -> EdgeRef {
        EdgeRef {
            device: device(dev),
            monitor: MonitorId(monitor.to_string()),
            side,
            span: Span::FULL,
        }
    }

    /// A two-device room: `a` at the diagram origin with `a1`
    /// (0..1920), `b` placed to its right with `b1` (1920..3840 px).
    fn two_device_room() -> (Layout, DisplayMap) {
        let mut layout = Layout {
            revision: 3,
            links: Vec::new(),
            positions: BTreeMap::new(),
        };
        layout
            .positions
            .insert(device(1), DiagramPoint { x: 0.0, y: 0.0 });
        layout
            .positions
            .insert(device(2), DiagramPoint { x: 80.0, y: 0.0 });
        let mut displays = DisplayMap::new();
        displays.set(device(1), vec![monitor("a1", 0, 0, 1920, 1080)]);
        displays.set(device(2), vec![monitor("b1", 1920, 0, 3840, 1080)]);
        (layout, displays)
    }

    /// Whether every corner of `r` lies inside the unit square.
    fn in_unit(r: &MapRect) -> bool {
        r.x >= 0.0 && r.y >= 0.0 && r.x + r.w <= 1.0 && r.y + r.h <= 1.0
    }

    /// Whether `r` contains the scene point `(x, y)`.
    fn contains(r: &MapRect, x: f32, y: f32) -> bool {
        x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h
    }

    #[test]
    fn scene_from_layout_scales_devices_into_unit_space() {
        let (layout, displays) = two_device_room();
        let built = MinimapScene::build(&layout, &displays, &device(1)).unwrap();
        assert_eq!(built.scene.devices.len(), 2);
        // Device-id order is deterministic.
        assert_eq!(built.scene.devices[0].device, device(1));
        assert_eq!(built.scene.devices[1].device, device(2));
        for dev in &built.scene.devices {
            assert!(in_unit(&dev.rect), "{dev:?}");
            for m in &dev.monitors {
                assert!(in_unit(m) && contains(&dev.rect, m.x, m.y), "{m:?}");
            }
        }
        // The boxes sit side by side, `a` left of `b`, and the layout's
        // widest axis fills the scene edge to edge.
        let (a, b) = (&built.scene.devices[0], &built.scene.devices[1]);
        assert!(a.rect.x < b.rect.x);
        assert_eq!(a.rect.x, 0.0);
        assert!((b.rect.x + b.rect.w - 1.0).abs() < 1e-6);
        // Only `held` is marked.
        assert!(a.held && !b.held);
        // a1 is 1920x1080 px; at NODE_SCALE it is 76.8 x 43.2 world.
        assert!((a.rect.w - 76.8 * (1.0 / (80.0 + 76.8))).abs() < 1e-4);
    }

    #[test]
    fn scene_from_layout_normalises_negative_positions() {
        let (mut layout, displays) = two_device_room();
        layout.positions.insert(
            device(1),
            DiagramPoint {
                x: -300.0,
                y: -50.0,
            },
        );
        layout.positions.insert(
            device(2),
            DiagramPoint {
                x: -200.0,
                y: -50.0,
            },
        );
        let built = MinimapScene::build(&layout, &displays, &device(2)).unwrap();
        for dev in &built.scene.devices {
            assert!(in_unit(&dev.rect), "{dev:?}");
        }
        // Normalisation, not clamping: the relative positions survive.
        let (a, b) = (&built.scene.devices[0], &built.scene.devices[1]);
        assert!(a.rect.x < b.rect.x && !a.held && b.held);
    }

    #[test]
    fn scene_from_layout_mixed_size_monitors() {
        let mut layout = Layout::default();
        layout
            .positions
            .insert(device(1), DiagramPoint { x: 0.0, y: 0.0 });
        let mut displays = DisplayMap::new();
        // A landscape monitor with a portrait one to its right.
        displays.set(
            device(1),
            vec![
                monitor("wide", 0, 0, 3840, 1080),
                monitor("tall", 3840, 0, 4920, 2160),
            ],
        );
        let built = MinimapScene::build(&layout, &displays, &device(1)).unwrap();
        let dev = &built.scene.devices[0];
        assert_eq!(dev.monitors.len(), 2);
        let (wide, tall) = (&dev.monitors[0], &dev.monitors[1]);
        // Proportions survive the uniform scale: `tall` is a third of
        // the union's width but twice `wide`'s height.
        assert!((wide.w - dev.rect.w * (3840.0 / 4920.0)).abs() < 1e-5);
        assert!((tall.h - dev.rect.h).abs() < 1e-5);
        assert!(tall.x > wide.x && tall.y == dev.rect.y);
        assert!(contains(&dev.rect, tall.x + tall.w, tall.y + tall.h));
    }

    #[test]
    fn scene_from_layout_draws_links_between_monitor_edges() {
        let (mut layout, displays) = two_device_room();
        layout.links.push(Link {
            id: LinkId(1),
            a: edge(1, "a1", Side::Right),
            b: edge(2, "b1", Side::Left),
            direction: Direction::Both,
        });
        let built = MinimapScene::build(&layout, &displays, &device(2)).unwrap();
        let [link] = &built.scene.links[..] else {
            panic!("expected one link: {:?}", built.scene.links);
        };
        // a's right edge maps to a's box right edge; b's left edge to
        // b's left edge, both at the monitors' vertical middle.
        let (a, b) = (&built.scene.devices[0], &built.scene.devices[1]);
        assert!((link.x0 - (a.rect.x + a.rect.w)).abs() < 1e-6);
        assert!((link.x1 - b.rect.x).abs() < 1e-6);
        assert!((link.y0 - (a.rect.y + a.rect.h / 2.0)).abs() < 1e-6);
        assert!((link.y1 - (b.rect.y + b.rect.h / 2.0)).abs() < 1e-6);

        // A link naming a monitor that was never reported is skipped.
        layout.links.push(Link {
            id: LinkId(2),
            a: edge(1, "a1", Side::Right),
            b: edge(2, "ghost", Side::Left),
            direction: Direction::Both,
        });
        let built = MinimapScene::build(&layout, &displays, &device(2)).unwrap();
        assert_eq!(built.scene.links.len(), 1);
    }

    #[test]
    fn cursor_dot_maps_into_device_box() {
        let (layout, displays) = two_device_room();
        let built = MinimapScene::build(&layout, &displays, &device(1)).unwrap();
        // The middle of a1 (960, 540 px) lands inside a's box, roughly
        // centred on the monitor rect.
        let (x, y) = built.cursor_at(PxPoint { x: 960, y: 540 }).unwrap();
        let a = &built.scene.devices[0];
        assert!(contains(&a.rect, x, y), "({x},{y}) not in {:?}", a.rect);
        let m = &a.monitors[0];
        assert!((x - (m.x + m.w / 2.0)).abs() < 1e-6);
        assert!((y - (m.y + m.h / 2.0)).abs() < 1e-6);
        // A point at a1's top-left corner lands on the box corner.
        let (x0, y0) = built.cursor_at(PxPoint { x: 0, y: 0 }).unwrap();
        assert!((x0 - a.rect.x).abs() < 1e-6 && (y0 - a.rect.y).abs() < 1e-6);
        // Another device is never the cursor's frame: asking for the
        // cursor while the holder has no box gives nothing.
        let (layout, displays) = (Layout::default(), DisplayMap::new());
        assert!(MinimapScene::build(&layout, &displays, &device(1)).is_none());
    }

    #[test]
    fn strip_orders_dots_left_to_right_by_diagram_x() {
        let (mut layout, displays) = two_device_room();
        // `b` sits left of `a` in the diagram: id order loses to
        // position order.
        layout
            .positions
            .insert(device(1), DiagramPoint { x: 300.0, y: 0.0 });
        layout
            .positions
            .insert(device(2), DiagramPoint { x: 40.0, y: 0.0 });
        let dots = StripScene::build(&layout, &displays, &[device(2)]);
        assert_eq!(dots.len(), 2);
        assert_eq!(dots[0].device, device(2));
        assert_eq!(dots[1].device, device(1));
        // Equal x falls back to device-id order for stability.
        layout
            .positions
            .insert(device(1), DiagramPoint { x: 40.0, y: 0.0 });
        let dots = StripScene::build(&layout, &displays, &[device(2)]);
        assert_eq!(dots[0].device, device(1));
        assert_eq!(dots[1].device, device(2));
    }

    #[test]
    fn strip_trails_devices_without_a_diagram_position() {
        let (layout, mut displays) = two_device_room();
        // `3` reported monitors but holds no diagram position; it
        // trails, and a second positionless device orders by id.
        displays.set(device(3), vec![monitor("c1", 0, 0, 640, 480)]);
        displays.set(device(4), vec![monitor("d1", 0, 0, 640, 480)]);
        displays.remove(&device(2));
        let dots = StripScene::build(&layout, &displays, &[device(1)]);
        assert_eq!(
            dots.iter().map(|d| d.device).collect::<Vec<_>>(),
            [device(1), device(2), device(3), device(4)]
        );
    }

    #[test]
    fn strip_lights_only_the_cursor_device() {
        let (layout, displays) = two_device_room();
        let dots = StripScene::build(&layout, &displays, &[device(2)]);
        assert_eq!(dots.iter().filter(|d| d.lit).count(), 1);
        let lit = dots.iter().find(|d| d.lit).unwrap();
        assert_eq!(lit.device, device(2));
        // The lit fill is the device's stable identity colour.
        assert_eq!(lit.color, guest_color(&device(2)));
        // A cursor device the room does not know lights nothing.
        let dots = StripScene::build(&layout, &displays, &[device(9)]);
        assert!(dots.iter().all(|d| !d.lit));
        // An empty room draws an empty strip.
        assert!(StripScene::build(&Layout::default(), &DisplayMap::new(), &[device(1)]).is_empty());
    }
}
